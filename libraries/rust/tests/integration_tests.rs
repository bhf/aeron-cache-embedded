use aeron_cache_embedded_client::{AeronCacheClient, CacheTransport};
use std::env;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn generate_id(prefix: &str) -> String {
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros();
    format!("{}-{}", prefix, ts)
}

// Run integration tests only when AERON_CACHE_BASE_URL is present
fn get_urls() -> Option<(String, String)> {
    let base_url = env::var("AERON_CACHE_BASE_URL").ok()?;
    let ws_url = env::var("AERON_CACHE_WS_URL")
        .unwrap_or_else(|_| base_url.replace("http://", "ws://").replace("https://", "wss://"));
    Some((base_url, ws_url))
}

#[test]
fn test_unified_embedded_cache_mirrors_over_http() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_unified_embedded_cache_mirrors_over_http: AERON_CACHE_BASE_URL not set");
        return;
    };

    // The transport-neutral embedded cache (CacheTransport::embedded_cache) drives a background
    // WebSocket reader over the HTTP transport, keeping the local mirror in sync.
    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-unified");
    client.create_cache(&cache_id).expect("create cache");

    let embedded = client.embedded_cache(&cache_id);
    let sub = embedded.subscribe().expect("subscribe");
    thread::sleep(Duration::from_millis(500));
    embedded.insert("uk", "uv").expect("insert");

    let deadline = Instant::now() + Duration::from_secs(5);
    while embedded.get("uk").is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(embedded.get("uk").as_deref(), Some("uv"));

    drop(sub);
    client.delete_cache(&cache_id).ok();
}

#[test]
fn test_integration_cache_operations() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_cache_operations: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-cache");

    let create_resp = client.create_cache(&cache_id).expect("Failed to create cache");
    assert_eq!(create_resp.cache_id, cache_id);

    let cache = client.get_cache(&cache_id);

    // Put an item
    let put_resp = cache.insert("key1", "val1").unwrap();
    assert_eq!(put_resp.key, "key1");

    // Get the item
    let get_resp = cache.get_remote("key1").unwrap();
    assert_eq!(get_resp.value, "val1");

    // Remove the item
    cache.remove("key1").unwrap();

    // Get the item again, should handle 404 cleanly
    let get_resp2 = cache.get_remote("key1").unwrap();
    assert!(get_resp2.operation_status == "UNKNOWN_KEY" || get_resp2.value.is_empty());
}

#[test]
fn test_integration_websocket_subscription() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_websocket_subscription: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-ws");
    
    client.create_cache(&cache_id).expect("Failed to create cache");
    let cache = client.get_cache(&cache_id);

    // Give websocket a moment to connect if it happens internally, but we must explicitly poll in Rust!
    // We subscribe first to set up the connection.
    let mut ws = cache.subscribe().expect("Failed to subscribe");

    // Put standard delay
    thread::sleep(Duration::from_secs(1));

    cache.insert("ws-key", "ws-val").unwrap();

    // Rust websocket implementation might be blocking during read.
    // Read one message from websocket stream.
    // We might need to skip some initial messages if there are any, 
    // or wait for the ADD_ITEM specifically.
    let mut found = false;
    for _ in 0..5 {
        if let Ok(msg) = ws.read_message() {
            if let tungstenite::Message::Text(text) = msg {
                if text.contains("ws-key") && text.contains("ADD_ITEM") {
                    found = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(500));
    }
    assert!(found, "Should have received ADD_ITEM for ws-key through websocket");
    
    // Attempt local cache assertion directly, since read_message should process and store it.
    let local_val = cache.get("ws-key");
    assert_eq!(local_val, Some("ws-val".to_string()));

    cache.clear().unwrap();
}

#[test]
fn test_integration_websocket_hydration() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_websocket_hydration: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-hydrate");
    
    client.create_cache(&cache_id).expect("Failed to create cache");
    let pre_fill = client.get_cache(&cache_id);
    pre_fill.insert("hydrate-key", "hydrate-val").unwrap();

    let cache = client.get_cache(&cache_id);
    let mut ws = cache.subscribe_ext(true).expect("Failed to subscribe with hydration");

    // Rust needs manual polling. Hydration sends existing items.
    // Usually one message per item or a batch. 
    // We poll and look for our key.
    let mut found = false;
    for _ in 0..10 {
        if let Ok(msg) = ws.read_message() {
            if let tungstenite::Message::Text(text) = msg {
                if text.contains("hydrate-key") && text.contains("ADD_ITEM") {
                    found = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(500));
    }
    assert!(found, "Should have received hydrated ADD_ITEM for hydrate-key");

    let local_val = cache.get("hydrate-key");
    assert_eq!(local_val, Some("hydrate-val".to_string()));

    cache.clear().unwrap();
}

#[test]
fn test_get_and_clear_cache() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_get_and_clear_cache: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-cache2");

    client.create_cache(&cache_id).unwrap();
    client.put_item(&cache_id, "key1", "val1").unwrap();
    client.put_item(&cache_id, "key2", "val2").unwrap();

    let get_resp = client.get_cache_items(&cache_id).unwrap();
    assert_eq!(get_resp.items.len(), 2);

    let clear_resp = client.clear_cache(&cache_id).unwrap();
    assert_eq!(clear_resp.operation_status, "SUCCESS");

    let get_resp2 = client.get_cache_items(&cache_id).unwrap();
    assert_eq!(get_resp2.items.len(), 0);
}

#[test]
fn test_integration_bulk_operations() {
    use aeron_cache_embedded_client::{BulkCacheOpsRequest, CacheOperationRequest, BulkOperationType};

    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_bulk_operations: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-bulk");
    let req_id = generate_id("req");

    let request = BulkCacheOpsRequest {
        request_id: req_id.clone(),
        operations: vec![
            CacheOperationRequest {
                operation_type: BulkOperationType::CreateCache,
                request_id: "op-1".to_string(),
                cache_id: cache_id.clone(),
                key: None,
                value: None,
                ttl: None,
                counter_value: None,
            },
            CacheOperationRequest {
                operation_type: BulkOperationType::AddItem,
                request_id: "op-2".to_string(),
                cache_id: cache_id.clone(),
                key: Some("bulk-key".to_string()),
                value: Some("bulk-val".to_string()),
                ttl: None,
                counter_value: None,
            },
            CacheOperationRequest {
                operation_type: BulkOperationType::GetItem,
                request_id: "op-3".to_string(),
                cache_id: cache_id.clone(),
                key: Some("bulk-key".to_string()),
                value: None,
                ttl: None,
                counter_value: None,
            },
        ],
    };

    let response = client.bulk_ops(&request).expect("Failed bulk operations");
    assert_eq!(response.request_id, req_id);
    assert_eq!(response.operation_responses.len(), 3);

    // Verify GET_ITEM result
    assert_eq!(response.operation_responses[2].request_id, "op-3");
    assert_eq!(response.operation_responses[2].value, Some("bulk-val".to_string()));
}


#[test]
fn test_integration_counter_operations() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_counter_operations: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-counter");

    let create_resp = client.create_counter_cache(&cache_id).expect("Failed to create counter cache");
    assert_eq!(create_resp.cache_id, cache_id);

    let counters = client.get_counter_cache(&cache_id);

    let put_resp = counters.insert("hits", 10).unwrap();
    assert_eq!(put_resp.key, "hits");

    assert_eq!(counters.increment("hits", 5).unwrap().value, 15);
    assert_eq!(counters.decrement("hits", 3).unwrap().value, 12);
    assert_eq!(counters.set("hits", 100).unwrap().value, 100);
    assert_eq!(counters.get_remote("hits").unwrap().value, 100);

    counters.remove("hits").unwrap();
    counters.clear().unwrap();
}

#[test]
fn test_integration_counter_websocket_subscription() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_counter_websocket_subscription: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-counter-ws");

    client.create_counter_cache(&cache_id).expect("Failed to create counter cache");
    let counters = client.get_counter_cache(&cache_id);

    let mut ws = counters.subscribe().expect("Failed to subscribe");
    thread::sleep(Duration::from_secs(1));

    counters.insert("ws-counter", 7).unwrap();

    // Poll for the specific ADD_ITEM frame rather than assuming it is the first message
    // (mirrors the cache websocket test's robust polling loop).
    let mut found = false;
    for _ in 0..5 {
        if let Ok(msg) = ws.read_message() {
            if let tungstenite::Message::Text(text) = msg {
                if text.contains("ws-counter") && text.contains("ADD_ITEM") {
                    found = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(500));
    }
    assert!(found, "Should have received ADD_ITEM for ws-counter through websocket");

    assert_eq!(counters.get("ws-counter"), Some(7));
    counters.clear().unwrap();
}

#[test]
fn test_integration_put_timed_counter() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_put_timed_counter: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-counter-timed");

    client.create_counter_cache(&cache_id).expect("Failed to create counter cache");
    let counters = client.get_counter_cache(&cache_id);

    let put_resp = counters.insert_timed("timed-counter", 5, 2000).expect("Failed to put timed counter");
    assert_eq!(put_resp.key, "timed-counter");

    assert_eq!(counters.get_remote("timed-counter").unwrap().value, 5);

    thread::sleep(Duration::from_secs(3));

    let get_resp2 = counters.get_remote("timed-counter").expect("Failed to get counter after expiry");
    assert!(get_resp2.operation_status == "UNKNOWN_KEY" || get_resp2.value == 0);
}

#[test]
fn test_integration_patch_item() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_patch_item: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-patch");

    client.create_cache(&cache_id).expect("Failed to create cache");
    client.put_item(&cache_id, "doc", r#"{"a":1}"#).unwrap();

    let patch_resp = client.patch_item(&cache_id, "doc", r#"{"b":2}"#).expect("Failed to patch item");
    assert_eq!(patch_resp.cache_id, cache_id);
    assert_eq!(patch_resp.key, "doc");

    // deep-merge should retain both fields
    let get_resp = client.get_item(&cache_id, "doc").unwrap();
    assert!(get_resp.value.contains("\"a\"") && get_resp.value.contains("\"b\""));

    client.delete_cache(&cache_id).ok();
}

#[test]
fn test_integration_cancel_item_removal() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_cancel_item_removal: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-cancel");

    client.create_cache(&cache_id).expect("Failed to create cache");
    client.put_timed_item(&cache_id, "keep", "val", 2000).unwrap();

    let cancel_resp = client.cancel_item_removal(&cache_id, "keep").expect("Failed to cancel removal");
    assert_eq!(cancel_resp.cache_id, cache_id);
    assert_eq!(cancel_resp.key, "keep");

    thread::sleep(Duration::from_secs(3));
    let get_resp = client.get_item(&cache_id, "keep").unwrap();
    assert_eq!(get_resp.value, "val");

    client.delete_cache(&cache_id).ok();
}

#[test]
fn test_integration_get_caches_and_stats() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_get_caches_and_stats: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-caches");
    client.create_cache(&cache_id).unwrap();
    client.put_item(&cache_id, "k", "v").unwrap();

    let caches = client.get_caches().expect("Failed to get caches");
    assert!(caches.iter().any(|c| c.cache_id == cache_id));

    let stats = client.get_stats().expect("Failed to get stats");
    assert!(stats.total_caches_count >= 1);
    assert!(stats.total_items_count >= 1);

    client.delete_cache(&cache_id).ok();
}

#[test]
fn test_integration_get_timers() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_get_timers: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-timers");
    client.create_cache(&cache_id).unwrap();
    // A timed entry schedules a pending TTL removal timer.
    client.put_timed_item(&cache_id, "ttl-key", "v", 600_000).unwrap();

    let resp = client.get_timers().expect("Failed to get timers");
    let timer = resp
        .timers
        .iter()
        .find(|t| t.cache_id == cache_id && t.key == "ttl-key")
        .expect("a pending timer for our cache/key");
    assert_eq!(timer.timer_type, "CACHE");
    assert!(timer.deadline > 0, "timer deadline should be a positive epoch millis");

    client.delete_cache(&cache_id).ok();
}

#[test]
fn test_integration_get_counter_items_and_clear() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_get_counter_items_and_clear: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-citems");
    client.create_counter_cache(&cache_id).unwrap();
    client.put_counter(&cache_id, "a", 1).unwrap();
    client.put_counter(&cache_id, "b", 2).unwrap();

    let resp = client.get_counter_items(&cache_id).expect("Failed to get counter items");
    assert_eq!(resp.cache_id, cache_id);
    assert_eq!(resp.items.len(), 2);

    let clear_resp = client.clear_counter_cache(&cache_id).expect("Failed to clear counter cache");
    assert_eq!(clear_resp.operation_status, "SUCCESS");

    client.delete_counter_cache(&cache_id).ok();
}

#[test]
fn test_integration_cancel_counter_item_removal() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_cancel_counter_item_removal: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-ccancel");
    client.create_counter_cache(&cache_id).unwrap();

    client.put_timed_counter(&cache_id, "keep", 9, 2000).unwrap();
    let cancel_resp = client.cancel_counter_item_removal(&cache_id, "keep").expect("Failed to cancel counter removal");
    assert_eq!(cancel_resp.cache_id, cache_id);
    assert_eq!(cancel_resp.key, "keep");

    thread::sleep(Duration::from_secs(3));
    assert_eq!(client.get_counter(&cache_id, "keep").unwrap().value, 9);

    client.delete_counter_cache(&cache_id).ok();
}

#[test]
fn test_integration_get_counter_caches_and_stats() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_get_counter_caches_and_stats: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-ccaches");
    client.create_counter_cache(&cache_id).unwrap();
    client.put_counter(&cache_id, "k", 1).unwrap();

    let caches = client.get_counter_caches().expect("Failed to get counter caches");
    assert!(caches.iter().any(|c| c.cache_id == cache_id));

    let stats = client.get_counter_stats().expect("Failed to get counter stats");
    assert!(stats.total_caches_count >= 1);

    client.delete_counter_cache(&cache_id).ok();
}

#[test]
fn test_integration_websocket_key_filter() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_websocket_key_filter: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-ws-keys");

    client.create_cache(&cache_id).expect("Failed to create cache");

    // Subscribe filtered to only "key1" (no hydration, full mode). Use the raw client socket with a
    // bounded read timeout rather than the EmbeddedAeronCache wrapper: the negative assertion below
    // must give up after a fixed window, but the wrapper reads a timeout-less blocking socket and
    // reconnects forever on error, so once key1 is delivered its next read_message would block
    // indefinitely waiting for a key2 frame that (correctly) never comes.
    let mut ws = client
        .subscribe_filtered(&cache_id, false, Some("key1"), None)
        .expect("Failed to subscribe with key filter");
    if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
        let _ = s.set_read_timeout(Some(Duration::from_millis(1000)));
    }
    thread::sleep(Duration::from_secs(1));

    client.put_item(&cache_id, "key1", "v1").unwrap();
    client.put_item(&cache_id, "key2", "v2").unwrap();

    // Poll a bounded window: expect an ADD_ITEM frame for key1 and NO frame for key2. Keep polling to
    // the deadline even after key1 arrives, so a late key2 frame would still be caught.
    let mut found_key1 = false;
    let mut found_key2 = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match ws.read_message() {
            Ok(tungstenite::Message::Text(text)) => {
                if text.contains("key1") && text.contains("ADD_ITEM") {
                    found_key1 = true;
                }
                if text.contains("key2") {
                    found_key2 = true;
                }
            }
            Ok(_) => {}
            Err(_) => {} // read timeout / non-fatal; keep polling until the deadline
        }
    }

    assert!(found_key1, "Should have received ADD_ITEM for key1 through filtered websocket");
    assert!(!found_key2, "Should NOT have received any frame for key2 (filtered out)");

    client.delete_cache(&cache_id).ok();
}

#[test]
fn test_integration_object_cache_patch_merge() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_object_cache_patch_merge: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-obj-patch");

    client.create_cache(&cache_id).expect("Failed to create cache");
    // Seed the initial object before subscribing so hydration delivers it to the mirror.
    client.put_item(&cache_id, "doc", r#"{"a":1}"#).unwrap();

    // Subscribe in patch mode with hydration: the current contents arrive as a snapshot, then changed
    // fields arrive as PATCH_ITEM deltas that are deep-merged into the mirrored object.
    let objects = client.embedded_object_cache(&cache_id);
    let sub = objects
        .subscribe_filtered(true, None, Some("patch"))
        .expect("Failed to subscribe in patch mode");

    // Wait for hydration to mirror the initial field before patching, so the patch cannot race ahead of
    // the snapshot.
    let deadline = Instant::now() + Duration::from_secs(5);
    while objects.get("doc").and_then(|v| v.get("a").cloned()).is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(objects.get("doc").is_some(), "hydration should mirror the initial object");

    client.patch_item(&cache_id, "doc", r#"{"b":2}"#).unwrap();

    // Wait for the patched field to be deep-merged in.
    let deadline = Instant::now() + Duration::from_secs(5);
    while objects.get("doc").and_then(|v| v.get("b").cloned()).is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }

    let doc = objects.get("doc").expect("doc should be mirrored locally");
    assert_eq!(
        doc.to_string(),
        r#"{"a":1,"b":2}"#,
        "patch delta should deep-merge into the mirrored object without dropping untouched fields"
    );

    drop(sub);
    client.delete_cache(&cache_id).ok();
}

#[test]
fn test_integration_websocket_synthetic_patch_from_put() {
    // Synthetic patch generation driven by regular put_item writes (no explicit patch_item): the cache
    // service turns ordinary puts into patch traffic for a patch-mode subscriber. A first insert arrives
    // as a full ADD_ITEM baseline, an overwrite as a PATCH_ITEM delta of the changed field, an identical
    // (no-op) put is suppressed, and a non-JSON value falls back to a full ADD_ITEM.
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_websocket_synthetic_patch_from_put: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-ws-synthpatch");
    client.create_cache(&cache_id).expect("create cache");

    // Subscribe in patch mode BEFORE the key exists, so the first put has no prior value to diff against
    // and the server sends it as a full ADD_ITEM baseline.
    let mut ws = client
        .subscribe_filtered(&cache_id, false, None, Some("patch"))
        .expect("subscribe patch mode");
    if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
        // Bounded reads so draining can't block past the deadline (the no-op put sends no frame).
        let _ = s.set_read_timeout(Some(Duration::from_millis(1000)));
    }
    thread::sleep(Duration::from_millis(700));

    // Regular puts (not patch_item): the cache service synthesises the patch traffic.
    client.put_item(&cache_id, "doc", r#"{"a":1}"#).unwrap(); // -> ADD_ITEM baseline
    thread::sleep(Duration::from_millis(300));
    client.put_item(&cache_id, "doc", r#"{"a":1,"b":2}"#).unwrap(); // -> PATCH_ITEM delta {"b":2}
    thread::sleep(Duration::from_millis(300));
    client.put_item(&cache_id, "doc", r#"{"a":1,"b":2}"#).unwrap(); // no-op -> suppressed
    thread::sleep(Duration::from_millis(300));
    client.put_item(&cache_id, "doc", "not-json").unwrap(); // -> ADD_ITEM full fallback
    thread::sleep(Duration::from_millis(300));

    // Drain update frames for key "doc" (ignoring the control/"subscribed" frame). A suppressed no-op
    // means exactly three frames are ever sent, so asserting the exact sequence also proves suppression.
    let mut events: Vec<serde_json::Value> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && events.len() < 3 {
        match ws.read_message() {
            Ok(tungstenite::Message::Text(text)) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    let is_doc_event = v.get("eventType").and_then(|e| e.as_str()).is_some()
                        && v.get("itemKey").and_then(|k| k.as_str()) == Some("doc");
                    if is_doc_event {
                        events.push(v);
                    }
                }
            }
            Ok(_) => {}
            Err(_) => {} // read timeout / non-fatal; keep polling until the deadline
        }
    }

    assert_eq!(
        events.len(),
        3,
        "expected exactly 3 update frames (no-op put suppressed): {:?}",
        events
    );

    assert_eq!(
        events[0]["eventType"].as_str().unwrap(),
        "ADD_ITEM",
        "first put to a new key should be a full ADD_ITEM baseline"
    );
    assert!(events[0]["itemValue"].as_str().unwrap().contains("\"a\":1"));

    assert_eq!(
        events[1]["eventType"].as_str().unwrap(),
        "PATCH_ITEM",
        "overwrite should synthesise a PATCH_ITEM delta"
    );
    let delta = events[1]["itemValue"].as_str().unwrap();
    assert!(delta.contains("\"b\":2"), "delta should carry the changed field: {delta}");
    assert!(!delta.contains("\"a\":1"), "delta should not carry unchanged fields: {delta}");

    assert_eq!(
        events[2]["eventType"].as_str().unwrap(),
        "ADD_ITEM",
        "non-JSON value should fall back to a full ADD_ITEM"
    );
    assert!(events[2]["itemValue"].as_str().unwrap().contains("not-json"));

    client.delete_cache(&cache_id).ok();
}

#[test]
fn test_integration_object_cache_synthetic_patch_from_put() {
    // End-to-end reconstruction: an EmbeddedObjects mirror subscribed in patch mode rebuilds the full
    // object from the server's synthetic ADD_ITEM baseline plus PATCH_ITEM deltas (deep-merged per
    // RFC 7386), with untouched (incl. nested) fields preserved. Driven by regular put_item writes.
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_object_cache_synthetic_patch_from_put: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-obj-synthpatch");
    client.create_cache(&cache_id).expect("create cache");

    // Subscribe-before-key so the first put is a full ADD_ITEM baseline the mirror stores whole; the
    // overwrite then arrives as a synthetic PATCH_ITEM delta the mirror deep-merges.
    let objects = client.embedded_object_cache(&cache_id);
    let sub = objects
        .subscribe_filtered(false, None, Some("patch"))
        .expect("subscribe patch mode");
    thread::sleep(Duration::from_millis(700));

    client.put_item(&cache_id, "doc", r#"{"a":1,"nested":{"x":1}}"#).unwrap();
    client.put_item(&cache_id, "doc", r#"{"a":1,"nested":{"x":1,"y":2},"c":3}"#).unwrap();

    let deadline = Instant::now() + Duration::from_secs(8);
    while objects.get("doc").and_then(|v| v.get("c").cloned()).is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }

    let doc = objects.get("doc").expect("doc should be mirrored locally");
    assert_eq!(doc["a"], 1, "untouched top-level field should survive the merge");
    assert_eq!(doc["c"], 3, "added top-level field should be applied from the delta");
    assert_eq!(doc["nested"]["x"], 1, "untouched nested field should survive the merge");
    assert_eq!(doc["nested"]["y"], 2, "added nested field should be applied from the delta");

    drop(sub);
    client.delete_cache(&cache_id).ok();
}

#[test]
fn test_integration_put_timed_item() {
    let Some((base_url, ws_url)) = get_urls() else {
        println!("Skipping test_integration_put_timed_item: AERON_CACHE_BASE_URL not set");
        return;
    };

    let client = AeronCacheClient::new(base_url, ws_url);
    let cache_id = generate_id("it-timed");

    client.create_cache(&cache_id).expect("Failed to create cache");
    let cache = client.get_cache(&cache_id);

    // Put a timed item with 2 second TTL (2000 ms)
    let put_resp = cache.insert_timed("timed-key", "timed-val", 2000).expect("Failed to put timed item");
    assert_eq!(put_resp.key, "timed-key");

    // Get immediately - should exist
    let get_resp = cache.get_remote("timed-key").expect("Failed to get item");
    assert_eq!(get_resp.value, "timed-val");

    // Wait for TTL to expire (3 seconds)
    thread::sleep(Duration::from_secs(3));

    // Get again - should be gone
    let get_resp2 = cache.get_remote("timed-key").expect("Failed to get item after expiry");
    assert!(get_resp2.operation_status == "UNKNOWN_KEY" || get_resp2.value.is_empty());
}

