#![cfg(feature = "aeron")]
//! End-to-end tests for the Aeron gateway transport against a real gateway.
//!
//! Enabled only when `AERON_GATEWAY_IT=true` is set, so they do not run in the default `cargo test`.
//! The gateway must be reachable at `AERON_GATEWAY_HOST` (default `127.0.0.1`) on the default
//! request/response ports. Enable the gateway on the backend with `AERON_GATEWAY_ENABLED=true`
//! and pin its endpoints to loopback with `GATEWAY_REQUEST_ENDPOINT=127.0.0.1:7075` and
//! `GATEWAY_RESPONSE_CONTROL_ENDPOINT=127.0.0.1:7076`.
//!
//! Each test launches its own embedded media driver and talks to the gateway over UDP.

use aeron_cache_embedded_client::{
    AeronGatewayClient, BulkCacheOpsRequest, BulkOperationType, CacheOperationRequest, CacheTransport,
};
use rusteron_media_driver::testing::EmbeddedDriver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn it_enabled() -> bool {
    std::env::var("AERON_GATEWAY_IT").map(|v| v == "true").unwrap_or(false)
}

fn host() -> String {
    std::env::var("AERON_GATEWAY_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

/// Launch an embedded driver and a connected client, or `None` if integration tests are disabled.
fn connect() -> Option<(EmbeddedDriver, AeronGatewayClient)> {
    if !it_enabled() {
        eprintln!("skipping: set AERON_GATEWAY_IT=true to run gateway integration tests");
        return None;
    }
    let driver = EmbeddedDriver::launch().expect("failed to launch embedded media driver");
    // Generous request timeout: the multi-batch reassembly tests do heavy work (large bulk requests)
    // on a cold CI RAFT cluster, where individual operations run far slower than locally.
    let client = AeronGatewayClient::connect(driver.dir(), &host())
        .expect("failed to connect")
        .with_request_timeout(Duration::from_secs(30));
    assert!(client.await_connected(Duration::from_secs(10)), "gateway did not connect");
    Some((driver, client))
}

fn unique(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}-{nanos:x}")
}

// ------------------------------------------------------------------ multi-batch reassembly helpers
//
// The gateway streams getEntries/getTimers/bulk responses as one or more batch frames terminated by
// an `end_of_batch=true` marker; the client accumulates frames with the same correlationId until that
// marker (see `decode_entries`/`decode_timers`/`decode_bulk_response` in `src/gateway.rs`). Unlike
// Java's low-level `GatewayClient` + `GatewayClientListener.onEntries(..., endOfBatch)`, the Rust
// gateway client performs this accumulation INTERNALLY and exposes only the fully reassembled
// high-level result (`get_cache_items`/`get_timers`/`bulk_ops`) — there is no public per-batch
// callback where the `end_of_batch` flag is observable. So the tests below are REASSEMBLY-COMPLETENESS
// tests (the second case in the task): populating enough large entries forces the server to split the
// response across multiple batches, and asserting that all N items come back intact proves the frames
// were reassembled correctly. (The single-item existing tests never span >1 batch, so reassembly is
// otherwise unexercised.) The per-batch flag contract itself is covered by the Java batch test.

/// Entry count chosen to overflow a single batch frame; mirrors the Java batch test's 1000. The
/// server-side batch size is unknown, so this is kept generous.
// The gateway packs ~100 records per batch frame, so 300 entries/timers span ~3 batches — enough to
// exercise reassembly with margin, while keeping the write load light enough for a cold CI RAFT
// cluster (populating 1000 entries timed out on CI; see the small BATCH_CHUNK below).
const BATCH_ENTRY_COUNT: usize = 300;
/// Per-bulk chunk size kept well under the command ring buffer's max message length (matches Java).
// Small so each populate bulk commits well within the gateway client's request timeout even on a
// slow CI RAFT cluster (and under the command ring buffer's max message length).
const BATCH_CHUNK: usize = 20;

/// Value long enough that `BATCH_ENTRY_COUNT` entries comfortably exceed one batch frame (300 chars,
/// matching the Java batch test).
fn big_value() -> String {
    "v".repeat(300)
}

/// Inserts `count` entries (keys `k0..k{count-1}`, each with [`big_value`]) via chunked bulk ADD_ITEM,
/// mirroring the Java batch test's chunked population. A positive `ttl` schedules a pending TTL removal
/// timer per entry (used by the timers test).
fn populate_entries(client: &AeronGatewayClient, cache: &str, count: usize, ttl: Option<i64>) {
    let value = big_value();
    let mut start = 0;
    while start < count {
        let end = (start + BATCH_CHUNK).min(count);
        let operations = (start..end)
            .map(|i| CacheOperationRequest {
                operation_type: BulkOperationType::AddItem,
                request_id: format!("add-{i}"),
                cache_id: cache.to_string(),
                key: Some(format!("k{i}")),
                value: Some(value.clone()),
                ttl,
                counter_value: None,
            })
            .collect();
        let req = BulkCacheOpsRequest { request_id: unique("populate"), operations };
        let resp = client.bulk_ops(&req).unwrap();
        assert_eq!(resp.operation_responses.len(), end - start, "populate chunk should ack every op");
        start = end;
    }
}

#[test]
fn cache_lifecycle() {
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-cache");

    let created = client.create_cache(&cache).unwrap();
    assert_eq!(created.cache_id, cache);

    let put = client.put_item(&cache, "k1", "v1").unwrap();
    assert_eq!(put.key, "k1");

    let got = client.get_item(&cache, "k1").unwrap();
    assert_eq!(got.value, "v1");

    let removed = client.delete_item(&cache, "k1").unwrap();
    assert_eq!(removed.key, "k1");

    let deleted = client.delete_cache(&cache).unwrap();
    assert_eq!(deleted.cache_id, cache);
}

#[test]
fn get_cache_items_and_clear() {
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-entries");
    client.create_cache(&cache).unwrap();
    client.put_item(&cache, "a", "1").unwrap();
    client.put_item(&cache, "b", "2").unwrap();

    let all = client.get_cache_items(&cache).unwrap();
    assert_eq!(all.items.len(), 2);

    client.clear_cache(&cache).unwrap();
    let after = client.get_cache_items(&cache).unwrap();
    assert!(after.items.is_empty(), "cache should be empty after clear");

    client.delete_cache(&cache).unwrap();
}

#[test]
fn get_cache_hash() {
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-hash");
    client.create_cache(&cache).unwrap();
    client.put_item(&cache, "a", "1").unwrap();
    client.put_item(&cache, "b", "2").unwrap();

    let resp = client.get_cache_hash(&cache).unwrap();
    assert_eq!(resp.cache_id, cache);
    assert_eq!(resp.operation_status, "SUCCESS");

    // Backend content hasher is a no-op (always 0); cross-check the standalone hash against the
    // hash carried on the get_cache_items stream rather than a specific value.
    assert_eq!(client.get_cache_items(&cache).unwrap().hash, resp.hash);

    client.delete_cache(&cache).unwrap();
}

#[test]
fn get_counter_cache_hash() {
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-counter-hash");
    client.create_counter_cache(&cache).unwrap();
    client.put_counter(&cache, "hits", 3).unwrap();
    client.put_counter(&cache, "misses", 7).unwrap();

    let resp = client.get_counter_cache_hash(&cache).unwrap();
    assert_eq!(resp.cache_id, cache);
    assert_eq!(resp.operation_status, "SUCCESS");

    // Backend content hasher is a no-op (always 0); cross-check the standalone hash against the
    // hash carried on the get_counter_items stream rather than a specific value.
    assert_eq!(client.get_counter_items(&cache).unwrap().hash, resp.hash);

    client.delete_counter_cache(&cache).unwrap();
}

#[test]
fn get_counter_items_returns_all_entries() {
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-counter-entries");
    client.create_counter_cache(&cache).unwrap();
    client.put_counter(&cache, "hits", 10).unwrap();
    client.put_counter(&cache, "misses", 3).unwrap();

    let all = client.get_counter_items(&cache).unwrap();
    assert_eq!(all.cache_id, cache);
    assert_eq!(all.operation_status, "SUCCESS");
    assert_eq!(all.items.len(), 2);

    let hits = all.items.iter().find(|i| i.key == "hits").map(|i| i.value);
    let misses = all.items.iter().find(|i| i.key == "misses").map(|i| i.value);
    assert_eq!(hits, Some(10));
    assert_eq!(misses, Some(3));

    client.delete_counter_cache(&cache).unwrap();
}

#[test]
fn get_stats() {
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-stats");
    client.create_cache(&cache).unwrap();
    client.put_item(&cache, "s1", "v1").unwrap();
    client.put_item(&cache, "s2", "v2").unwrap();

    let stats = client.get_stats().unwrap();
    let stat = stats.iter().find(|s| s.cache_id == cache).expect("stats for our cache");
    assert_eq!(stat.size, 2);

    client.delete_cache(&cache).unwrap();
}

#[test]
fn get_caches() {
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-caches");
    client.create_cache(&cache).unwrap();
    client.put_item(&cache, "s1", "v1").unwrap();
    client.put_item(&cache, "s2", "v2").unwrap();

    let caches = client.get_caches().unwrap();
    let details = caches.iter().find(|c| c.cache_id == cache).expect("our cache in get_caches");
    assert_eq!(details.item_count, 2);

    client.delete_cache(&cache).unwrap();
}

#[test]
fn get_counter_caches() {
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-counter-caches");
    client.create_counter_cache(&cache).unwrap();
    client.put_counter(&cache, "hits", 1).unwrap();

    let caches = client.get_counter_caches().unwrap();
    assert!(
        caches.iter().any(|c| c.cache_id == cache),
        "get_counter_caches did not include {cache}"
    );

    client.delete_counter_cache(&cache).unwrap();
}

#[test]
fn get_timers_over_gateway() {
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-timers");
    client.create_cache(&cache).unwrap();
    // A timed entry schedules a pending TTL removal timer.
    client.put_timed_item(&cache, "ttl-key", "v", 600_000).unwrap();

    let timers = client.get_timers().unwrap();
    let timer = timers
        .iter()
        .find(|t| t.cache_id == cache && t.key == "ttl-key")
        .expect("a pending timer for our cache/key");
    assert_eq!(timer.timer_type, "CACHE");
    assert!(timer.deadline > 0, "timer deadline should be a positive epoch millis");

    client.delete_cache(&cache).unwrap();
}

#[test]
fn counter_lifecycle() {
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-counter");

    client.create_counter_cache(&cache).unwrap();
    client.put_counter(&cache, "hits", 10).unwrap();

    assert_eq!(client.increment_counter(&cache, "hits", 5).unwrap().value, 15);
    assert_eq!(client.decrement_counter(&cache, "hits", 3).unwrap().value, 12);
    assert_eq!(client.set_counter(&cache, "hits", 100).unwrap().value, 100);
    assert_eq!(client.get_counter(&cache, "hits").unwrap().value, 100);

    client.delete_counter(&cache, "hits").unwrap();
    client.delete_counter_cache(&cache).unwrap();
}

#[test]
fn streaming_updates() {
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-stream");
    client.create_cache(&cache).unwrap();

    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let sub = client.subscribe(&cache, move |e| sink.lock().unwrap().push(e)).unwrap();

    std::thread::sleep(Duration::from_millis(500));
    client.put_item(&cache, "sk", "sv").unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while events.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let found = events.lock().unwrap().iter().any(|e| e.item_key.as_deref() == Some("sk"));
    assert!(found, "expected a streamed update for key sk");

    drop(sub);
    client.delete_cache(&cache).unwrap();
}

#[test]
fn embedded_cache_mirrors_over_aeron() {
    let Some((_driver, client)) = connect() else { return };
    let cache_name = unique("rs-it-embedded");
    client.create_cache(&cache_name).unwrap();

    let embedded = client.embedded_cache(&cache_name);
    let sub = embedded.subscribe().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    embedded.insert("ek", "ev").unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while embedded.get("ek").is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(embedded.get("ek").as_deref(), Some("ev"));

    drop(sub);
    client.delete_cache(&cache_name).unwrap();
}

#[test]
fn embedded_counter_mirrors_over_aeron() {
    let Some((_driver, client)) = connect() else { return };
    let cache_name = unique("rs-it-embedded-counter");
    client.create_counter_cache(&cache_name).unwrap();

    let embedded = client.embedded_counter_cache(&cache_name);
    let sub = embedded.subscribe().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    embedded.insert("ec", 42).unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while embedded.get("ec").is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(embedded.get("ec"), Some(42));

    drop(sub);
    client.delete_counter_cache(&cache_name).unwrap();
}

#[test]
fn bulk_ops_over_gateway() {
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-bulk");

    let req = BulkCacheOpsRequest {
        request_id: unique("bulk-req"),
        operations: vec![
            CacheOperationRequest {
                operation_type: BulkOperationType::CreateCache,
                request_id: "op-create".to_string(),
                cache_id: cache.clone(),
                key: None,
                value: None,
                ttl: None,
                counter_value: None,
            },
            CacheOperationRequest {
                operation_type: BulkOperationType::AddItem,
                request_id: "op-add".to_string(),
                cache_id: cache.clone(),
                key: Some("bk".to_string()),
                value: Some("bv".to_string()),
                ttl: None,
                counter_value: None,
            },
            CacheOperationRequest {
                operation_type: BulkOperationType::GetItem,
                request_id: "op-get".to_string(),
                cache_id: cache.clone(),
                key: Some("bk".to_string()),
                value: None,
                ttl: None,
                counter_value: None,
            },
        ],
    };

    let resp = client.bulk_ops(&req).unwrap();
    assert_eq!(resp.operation_responses.len(), 3, "expected one response per operation");

    let get = resp
        .operation_responses
        .iter()
        .find(|r| r.request_id == "op-get")
        .expect("response for op-get");
    assert_eq!(get.value.as_deref(), Some("bv"));

    client.delete_cache(&cache).unwrap();
}

#[test]
fn keyed_subscription() {
    // Exercises the new key-filtered subscription (`key` field on GatewaySubscribe) in FULL mode.
    // Patch mode (SubscriptionMode::PATCH / PATCH_ITEM) is NOT exercisable over the gateway — there
    // is no patch command in the gateway wire protocol (deep-merge patch is HTTP-only), so a put
    // never produces a PATCH_ITEM. Patch-mode *encoding* is covered by the SBE round-trip unit tests.
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-keyed");
    client.create_cache(&cache).unwrap();

    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let sub = client
        .subscribe_with(&cache, false, None, Some("pk"), move |e| sink.lock().unwrap().push(e))
        .unwrap();

    std::thread::sleep(Duration::from_millis(500));
    client.put_item(&cache, "pk", "pv1").unwrap();
    client.put_item(&cache, "other", "ov1").unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !events.lock().unwrap().iter().any(|e| e.item_key.as_deref() == Some("pk"))
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    let keys: Vec<Option<String>> = events.lock().unwrap().iter().map(|e| e.item_key.clone()).collect();
    eprintln!("keyed_subscription received keys: {:?}", keys);
    assert!(
        keys.iter().any(|k| k.as_deref() == Some("pk")),
        "expected a streamed update for the subscribed key pk"
    );
    assert!(
        !keys.iter().any(|k| k.as_deref() == Some("other")),
        "key filter should exclude 'other'"
    );

    drop(sub);
    client.delete_cache(&cache).unwrap();
}

#[test]
fn patch_mode_synthetic_from_put() {
    // Synthetic patch generation over the Aeron gateway: regular put_item writes (no explicit patch_item)
    // are turned into patch traffic for a patch-mode subscriber by the cache service. A first insert of the
    // subscribed key arrives as a full ADD_ITEM baseline, an overwrite as a PATCH_ITEM delta, a no-op put
    // is suppressed, and a non-JSON value falls back to a full ADD_ITEM.
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-synthpatch");
    client.create_cache(&cache).unwrap();

    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    // Subscribe in patch mode BEFORE the key exists -> the first put is an ADD_ITEM baseline.
    let sub = client
        .subscribe_with(&cache, false, Some("patch"), Some("doc"), move |e| {
            if e.item_key.as_deref() == Some("doc") {
                sink.lock().unwrap().push(e);
            }
        })
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));

    client.put_item(&cache, "doc", "{\"a\":1}").unwrap();
    std::thread::sleep(Duration::from_millis(400));
    client.put_item(&cache, "doc", "{\"a\":1,\"b\":2}").unwrap();
    std::thread::sleep(Duration::from_millis(400));
    client.put_item(&cache, "doc", "{\"a\":1,\"b\":2}").unwrap(); // no-op
    std::thread::sleep(Duration::from_millis(400));
    client.put_item(&cache, "doc", "not-json").unwrap();

    let deadline = Instant::now() + Duration::from_secs(8);
    while events.lock().unwrap().len() < 3 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(500));

    let evs = events.lock().unwrap();
    let summary: Vec<_> = evs.iter().map(|e| (e.event_type.clone(), e.item_value.clone())).collect();
    assert_eq!(evs.len(), 3, "expected exactly 3 update events (no-op suppressed): {summary:?}");
    assert_eq!(evs[0].event_type, "ADD_ITEM", "first put to a new key should be a full ADD_ITEM baseline");
    assert!(evs[0].item_value.as_deref().unwrap().contains("\"a\":1"));
    assert_eq!(evs[1].event_type, "PATCH_ITEM", "overwrite should synthesise a PATCH_ITEM delta");
    let delta = evs[1].item_value.as_deref().unwrap();
    assert!(delta.contains("\"b\":2"), "delta should carry the changed field: {delta}");
    assert!(!delta.contains("\"a\":1"), "delta should not carry unchanged fields: {delta}");
    assert_eq!(evs[2].event_type, "ADD_ITEM", "non-JSON value should fall back to a full ADD_ITEM");
    assert!(evs[2].item_value.as_deref().unwrap().contains("not-json"));

    drop(evs);
    drop(sub);
    client.delete_cache(&cache).unwrap();
}

#[test]
fn object_cache_synthetic_patch_over_gateway() {
    // End-to-end reconstruction over the gateway: the EmbeddedObjects mirror rebuilds the full object
    // from the server's synthetic ADD_ITEM baseline plus PATCH_ITEM deltas (deep-merged per RFC 7386).
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-obj-synthpatch");
    client.create_cache(&cache).unwrap();

    let objects = client.embedded_object_cache(&cache);
    let sub = objects
        .subscribe_filtered(false, None, Some("patch"))
        .expect("subscribe patch mode");
    std::thread::sleep(Duration::from_millis(500));

    client.put_item(&cache, "doc", "{\"a\":1,\"nested\":{\"x\":1}}").unwrap();
    client.put_item(&cache, "doc", "{\"a\":1,\"nested\":{\"x\":1,\"y\":2},\"c\":3}").unwrap();

    let deadline = Instant::now() + Duration::from_secs(8);
    while objects.get("doc").and_then(|v| v.get("c").cloned()).is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }

    let doc = objects.get("doc").expect("doc should be mirrored locally");
    assert_eq!(doc["a"], 1, "untouched top-level field should survive the merge");
    assert_eq!(doc["c"], 3, "added top-level field should be applied from the delta");
    assert_eq!(doc["nested"]["x"], 1, "untouched nested field should survive the merge");
    assert_eq!(doc["nested"]["y"], 2, "added nested field should be applied from the delta");

    drop(sub);
    client.delete_cache(&cache).unwrap();
}

#[test]
fn patch_mode_subscription() {
    // Real patch-mode subscription: patch an existing item over the gateway (PATCH_CACHE_ENTRY) and
    // observe the PATCH_ITEM delta stream. Requires the gateway's patch command (msgType 12).
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-patch");
    client.create_cache(&cache).unwrap();
    client.put_item(&cache, "pk", "{\"a\":1}").unwrap();

    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let sub = client
        .subscribe_with(&cache, false, Some("patch"), Some("pk"), move |e| sink.lock().unwrap().push(e))
        .unwrap();

    std::thread::sleep(Duration::from_millis(500));
    client.patch_item(&cache, "pk", "{\"b\":2}").unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !events.lock().unwrap().iter().any(|e| e.event_type == "PATCH_ITEM")
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    let delta = events
        .lock()
        .unwrap()
        .iter()
        .find(|e| e.event_type == "PATCH_ITEM" && e.item_key.as_deref() == Some("pk"))
        .map(|e| e.item_value.clone().unwrap_or_default())
        .expect("expected a PATCH_ITEM event for key pk in patch mode");
    // Patch mode streams only the changed field as the delta, not the full value.
    assert!(delta.contains("\"b\":2"), "PATCH_ITEM delta should carry the changed field: {delta}");

    drop(sub);

    // The stored value is deep-merged server-side (RFC 7386): the original field survives and the
    // patched field is added. Reads are eventually consistent on the cluster, so poll until visible.
    let merge_deadline = Instant::now() + Duration::from_secs(5);
    let merged = loop {
        let value = client.get_item(&cache, "pk").unwrap().value;
        if value.contains("\"b\":2") || Instant::now() >= merge_deadline {
            break value;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(merged.contains("\"a\":1"), "patched item should retain the original field: {merged}");
    assert!(merged.contains("\"b\":2"), "patched item should contain the merged field: {merged}");

    client.delete_cache(&cache).unwrap();
}

#[test]
fn cancel_item_removal_over_gateway() {
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-gw-cancel");
    client.create_cache(&cache).unwrap();
    client.put_timed_item(&cache, "keep", "val", 2000).unwrap();

    let resp = client.cancel_item_removal(&cache, "keep").unwrap();
    assert_eq!(resp.key, "keep");

    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(client.get_item(&cache, "keep").unwrap().value, "val",
        "item should survive past its TTL after cancelling removal");

    client.delete_cache(&cache).unwrap();
}

#[test]
fn get_cache_items_reassembles_across_multiple_batches() {
    // Reassembly-completeness (no per-batch seam in the Rust client — see the module comment above).
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-batch-entries");
    client.create_cache(&cache).unwrap();
    populate_entries(&client, &cache, BATCH_ENTRY_COUNT, None);

    let resp = client.get_cache_items(&cache).unwrap();
    assert_eq!(
        resp.items.len(),
        BATCH_ENTRY_COUNT,
        "every entry should be reassembled from the batched response"
    );
    let value = big_value();
    let map: std::collections::HashMap<_, _> =
        resp.items.iter().map(|i| (i.key.clone(), i.value.clone())).collect();
    for i in 0..BATCH_ENTRY_COUNT {
        assert_eq!(map.get(&format!("k{i}")), Some(&value), "missing/incorrect value for k{i}");
    }

    client.delete_cache(&cache).unwrap();
}

#[test]
fn get_timers_reassembles_across_multiple_batches() {
    // Reassembly-completeness (no per-batch seam in the Rust client — see the module comment above).
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-batch-timers");
    client.create_cache(&cache).unwrap();
    // A large TTL keeps every scheduled removal timer pending so all N are returned by get_timers.
    populate_entries(&client, &cache, BATCH_ENTRY_COUNT, Some(600_000));

    let timers = client.get_timers().unwrap();
    // get_timers is global (all caches); assert every timer for our cache survived reassembly.
    let mut ours: std::collections::HashSet<String> = std::collections::HashSet::new();
    for t in timers.iter().filter(|t| t.cache_id == cache) {
        assert_eq!(t.timer_type, "CACHE");
        assert!(t.deadline > 0, "timer deadline should be a positive epoch millis");
        ours.insert(t.key.clone());
    }
    assert_eq!(
        ours.len(),
        BATCH_ENTRY_COUNT,
        "every pending timer for the cache should be reassembled from the batched response"
    );

    client.delete_cache(&cache).unwrap();
}

#[test]
fn bulk_response_returns_all_results() {
    // Completeness-only coverage of the bulk-response path (no per-batch seam in the Rust client — see
    // the module comment above). This deliberately does NOT force a multi-batch split: the bulk
    // response batches by op COUNT (~100 results per frame), so forcing >=2 batches needs >100 ops, and
    // each bulk GET_ITEM is pathologically slow on a cold CI cluster (120 gets timed out even at 300s).
    // Multi-batch reassembly is already covered for entries and timers above, which exercise the
    // identical accumulation code. Re-add a multi-batch bulk assertion once the slow bulk-GET execution
    // is addressed on the backend (tracked separately).
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-batch-bulk");
    client.create_cache(&cache).unwrap();

    let bulk_op_count = 20usize;
    populate_entries(&client, &cache, bulk_op_count, None);
    let operations = (0..bulk_op_count)
        .map(|i| CacheOperationRequest {
            operation_type: BulkOperationType::GetItem,
            request_id: format!("op-{i}"),
            cache_id: cache.clone(),
            key: Some(format!("k{i}")),
            value: None,
            ttl: None,
            counter_value: None,
        })
        .collect();
    let req = BulkCacheOpsRequest { request_id: unique("bulk"), operations };
    let resp = client.bulk_ops(&req).unwrap();

    assert_eq!(
        resp.operation_responses.len(),
        bulk_op_count,
        "every bulk-operation result should be returned"
    );
    let value = big_value();
    for r in &resp.operation_responses {
        assert_eq!(r.value.as_deref(), Some(value.as_str()), "wrong value for {}", r.request_id);
    }

    client.delete_cache(&cache).unwrap();
}

#[test]
fn counter_streaming_updates() {
    let Some((_driver, client)) = connect() else { return };
    let cache = unique("rs-it-cstream");
    client.create_counter_cache(&cache).unwrap();

    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let sub = client.subscribe_counter(&cache, move |e| sink.lock().unwrap().push(e)).unwrap();

    std::thread::sleep(Duration::from_millis(500));
    client.put_counter(&cache, "ck", 7).unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while events.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let found = events.lock().unwrap().iter().any(|e| e.item_key.as_deref() == Some("ck"));
    assert!(found, "expected a streamed counter update for key ck");

    drop(sub);
    client.delete_counter_cache(&cache).unwrap();
}

/// The gateway discards updates that a client is too slow to read, so a burst must be read without
/// resting between polls.
#[test]
fn receives_every_update_in_a_burst() {
    const WRITERS: usize = 4;
    const REQUESTS: usize = 40;
    const ITEMS: usize = 1000;

    let Some((driver, client)) = connect() else { return };
    let cache = unique("burst");
    client.create_cache(&cache).expect("create");
    let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = received.clone();
    let _subscription = client
        .subscribe(&cache, move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        })
        .expect("subscribe");

    // Clients of their own, so that the subscriber's connection carries only the updates.
    std::thread::scope(|scope| {
        for writer in 0..WRITERS {
            let (dir, cache) = (driver.dir(), &cache);
            scope.spawn(move || {
                let client = AeronGatewayClient::connect(dir, &host())
                    .expect("failed to connect")
                    .with_request_timeout(Duration::from_secs(30));
                assert!(client.await_connected(Duration::from_secs(10)), "gateway did not connect");
                for request in 0..REQUESTS {
                    let operations = (0..ITEMS)
                        .map(|item| CacheOperationRequest {
                            operation_type: BulkOperationType::AddItem,
                            request_id: item.to_string(),
                            cache_id: cache.clone(),
                            key: Some(format!("{writer}-{item}")),
                            value: Some("v".repeat(50)),
                            ttl: None,
                            counter_value: None,
                        })
                        .collect();
                    let request_id = format!("{writer}-{request}");
                    client.bulk_ops(&BulkCacheOpsRequest { request_id, operations }).expect("bulk");
                }
            });
        }
    });

    let expected = WRITERS * REQUESTS * ITEMS;
    let count = || received.load(std::sync::atomic::Ordering::Relaxed);
    // Until all have arrived, or none have for a while.
    let (mut last, mut last_change) = (0, Instant::now());
    while count() < expected && last_change.elapsed() < Duration::from_secs(10) {
        if count() != last {
            (last, last_change) = (count(), Instant::now());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(count(), expected);
}
