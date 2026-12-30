//! Recovery from dropped connections. The scripted-server tests need no backend; the `live_` ones put a
//! severable TCP proxy in front of the backend named by `AERON_CACHE_BASE_URL` / `AERON_CACHE_WS_URL`.

use aeron_cache_embedded_client::{
    AeronBidiClient, AeronCacheClient, CacheTransport, CacheUpdateEvent, ConnectionState, EmbeddedAeronCache,
};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tungstenite::handshake::server::{Request, Response};
use tungstenite::{Message, WebSocket};

const TIMEOUT: Duration = Duration::from_secs(15);

fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Accept one WebSocket connection, returning it with the path and query it asked for.
fn accept(listener: &TcpListener) -> (WebSocket<TcpStream>, String) {
    let (stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let mut uri = String::new();
    let ws = tungstenite::accept_hdr(stream, |req: &Request, resp: Response| {
        uri = req.uri().to_string();
        Ok(resp)
    })
    .unwrap();
    (ws, uri)
}

fn send(ws: &mut WebSocket<TcpStream>, frames: &[&str]) {
    for frame in frames {
        ws.write_message(Message::Text(frame.to_string())).unwrap();
    }
}

fn http_client(listener: &TcpListener) -> AeronCacheClient {
    AeronCacheClient::new("http://unused".into(), format!("ws://{}", listener.local_addr().unwrap()))
}

const ACK: &str = r#"{"type":"subscribed","cacheIds":["c"],"requestId":"sub"}"#;

fn add(key: &str, request_id: &str) -> String {
    format!(r#"{{"cacheId":"c","eventType":"ADD_ITEM","itemKey":"{key}","itemValue":"v","requestId":"{request_id}"}}"#)
}

#[test]
fn reconnect_repeats_the_original_request_and_reports_the_gap() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = http_client(&listener);
    let server = std::thread::spawn(move || {
        let (mut first, first_uri) = accept(&listener);
        send(&mut first, &[ACK, &add("a", "sub"), &add("b", "cmd")]);
        drop(first);
        let (mut second, second_uri) = accept(&listener);
        send(&mut second, &[ACK, &add("a", "sub")]);
        (first_uri, second_uri, second)
    });

    let log = Arc::new(Mutex::new(Vec::new()));
    let (events, states) = (log.clone(), log.clone());
    let _sub = client
        .subscribe_cache_updates_observed(
            "c", true, Some("a,b"), Some("patch"),
            Arc::new(move |e: CacheUpdateEvent| {
                events.lock().unwrap().push(format!("{} snapshot={}", e.item_key.unwrap(), e.snapshot))
            }),
            Arc::new(move |s| states.lock().unwrap().push(format!("{s:?}"))),
        )
        .unwrap();

    let (first_uri, second_uri, _second) = server.join().unwrap();
    assert_eq!(first_uri, "/api/ws/v1/cache/hydrate/c?keys=a%2Cb&mode=patch");
    assert_eq!(second_uri, first_uri);
    wait_until("updates from the second connection", || log.lock().unwrap().len() == 6);
    assert_eq!(
        *log.lock().unwrap(),
        ["Connected", "a snapshot=true", "b snapshot=false", "Disconnected", "Connected", "a snapshot=true"]
    );
}

#[test]
fn caller_driven_embedded_cache_reconnects_hydrated_and_drops_deleted_keys() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = http_client(&listener);
    let server = std::thread::spawn(move || {
        let (mut first, _) = accept(&listener);
        send(&mut first, &[ACK, &add("kept", "sub"), &add("deleted", "sub")]);
        drop(first);
        let (mut second, uri) = accept(&listener);
        send(&mut second, &[ACK, &add("kept", "sub"), &add("live", "cmd")]);
        (uri, second)
    });

    let cache = EmbeddedAeronCache::new(&client, "c".into());
    let mut socket = cache.subscribe_filtered(true, Some("k"), None).unwrap();
    while cache.get("live").is_none() {
        socket.read_message().unwrap();
    }
    let (uri, _second) = server.join().unwrap();
    assert_eq!(uri, "/api/ws/v1/cache/hydrate/c?keys=k");
    assert_eq!(cache.get("kept").as_deref(), Some("v"));
    assert_eq!(cache.get("deleted"), None);
}

#[test]
fn dropping_a_subscription_during_an_outage_does_not_wait_for_a_reconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = http_client(&listener);
    let server = std::thread::spawn(move || drop(accept(&listener)));
    let disconnected = Arc::new(AtomicBool::new(false));
    let seen = disconnected.clone();
    let sub = client
        .subscribe_cache_updates_observed("c", false, None, None, Arc::new(|_| {}), Arc::new(move |s| {
            if s == ConnectionState::Disconnected {
                seen.store(true, Ordering::Release);
            }
        }))
        .unwrap();
    server.join().unwrap();
    wait_until("the drop", || disconnected.load(Ordering::Acquire));
    let started = Instant::now();
    drop(sub);
    assert!(started.elapsed() < Duration::from_secs(2));
}

// ------------------------------------------------------------------ live backend

/// Forwards TCP connections to a backend until severed, when existing ones are cut and new ones refused.
struct Proxy {
    address: String,
    up: Arc<AtomicBool>,
    streams: Arc<Mutex<Vec<TcpStream>>>,
}

impl Proxy {
    fn new(target: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let up = Arc::new(AtomicBool::new(true));
        let streams = Arc::new(Mutex::new(Vec::new()));
        let (accept_up, accept_streams) = (up.clone(), streams.clone());
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                // Checked under the lock so that a connection cannot slip past `sever`.
                let mut streams = accept_streams.lock().unwrap();
                if !accept_up.load(Ordering::Acquire) {
                    continue;
                }
                let server = TcpStream::connect(&target).unwrap();
                pump(client.try_clone().unwrap(), server.try_clone().unwrap());
                pump(server.try_clone().unwrap(), client.try_clone().unwrap());
                streams.extend([client, server]);
            }
        });
        Proxy { address, up, streams }
    }

    fn sever(&self) {
        let mut streams = self.streams.lock().unwrap();
        self.up.store(false, Ordering::Release);
        for s in streams.drain(..) {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    fn restore(&self) {
        self.up.store(true, Ordering::Release);
    }
}

fn pump(mut from: TcpStream, mut to: TcpStream) {
    std::thread::spawn(move || {
        let mut buffer = [0; 8192];
        while let Ok(n) = from.read(&mut buffer) {
            if n == 0 || to.write_all(&buffer[..n]).is_err() {
                break;
            }
        }
        let _ = to.shutdown(Shutdown::Both);
    });
}

/// A direct client, a proxy in front of the same backend, and a unique cache id; `None` without a backend.
fn live(name: &str) -> Option<(AeronCacheClient, Proxy, String)> {
    let base_url = std::env::var("AERON_CACHE_BASE_URL").ok()?;
    let ws_url = std::env::var("AERON_CACHE_WS_URL").ok()?;
    let proxy = Proxy::new(ws_url.trim_start_matches("ws://").trim_end_matches('/').to_string());
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    Some((AeronCacheClient::new(base_url, ws_url), proxy, format!("{name}-{nanos}")))
}

#[test]
fn live_embedded_caches_recover_from_an_outage() {
    let Some((direct, proxy, cache_id)) = live("reconnect-embedded") else {
        eprintln!("skipping: no backend configured");
        return;
    };
    let counter_id = format!("{cache_id}-counters");
    direct.create_cache(&cache_id).unwrap();
    direct.create_counter_cache(&counter_id).unwrap();
    for key in ["kept", "deleted"] {
        direct.put_item(&cache_id, key, r#"{"v":1}"#).unwrap();
        direct.put_counter(&counter_id, key, 1).unwrap();
    }
    let client = AeronCacheClient::new("http://unused".into(), format!("ws://{}", proxy.address));
    let cache = client.embedded_cache(&cache_id);
    let objects = client.embedded_object_cache(&cache_id);
    let counters = client.embedded_counter_cache(&counter_id);
    let _subs = (cache.subscribe_ext(true).unwrap(), objects.subscribe_ext(true).unwrap(), counters.subscribe_ext(true).unwrap());
    let sizes = || (cache.snapshot().len(), objects.snapshot().len(), counters.snapshot().len());
    wait_until("the initial snapshot", || sizes() == (2, 2, 2));

    proxy.sever();
    direct.delete_item(&cache_id, "deleted").unwrap();
    direct.delete_counter(&counter_id, "deleted").unwrap();
    for key in ["added", "added2"] {
        direct.put_item(&cache_id, key, r#"{"v":2}"#).unwrap();
        direct.put_counter(&counter_id, key, 2).unwrap();
    }
    assert_eq!(sizes(), (2, 2, 2), "contents stay readable during the outage");
    proxy.restore();

    wait_until("the deleted key to go and the new ones to arrive", || {
        sizes() == (3, 3, 3)
            && cache.get("deleted").is_none()
            && objects.get("deleted").is_none()
            && counters.get("deleted").is_none()
    });
    direct.put_item(&cache_id, "live", r#"{"v":3}"#).unwrap();
    wait_until("live updates to resume", || cache.get("live").is_some() && objects.get("live").is_some());
}

#[test]
fn live_bidi_subscriber_that_sends_nothing_recovers_from_an_outage() {
    let Some((direct, proxy, cache_id)) = live("reconnect-bidi") else {
        eprintln!("skipping: no backend configured");
        return;
    };
    direct.create_cache(&cache_id).unwrap();
    direct.put_item(&cache_id, "before", "v").unwrap();
    let client = AeronBidiClient::connect(&format!("ws://{}", proxy.address)).unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let (events, states) = (log.clone(), log.clone());
    let _sub = client
        .subscribe_observed(
            &cache_id, true, None, None,
            move |e| events.lock().unwrap().push(format!("{} snapshot={}", e.item_key.unwrap(), e.snapshot)),
            Arc::new(move |s| states.lock().unwrap().push(format!("{s:?}"))),
        )
        .unwrap();
    let logged = |n: usize| wait_until("updates", || log.lock().unwrap().len() >= n);
    logged(2);

    proxy.sever();
    logged(3);
    direct.delete_item(&cache_id, "before").unwrap();
    direct.put_item(&cache_id, "during", "v").unwrap();
    proxy.restore();
    logged(5);
    direct.put_item(&cache_id, "after", "v").unwrap();
    logged(6);
    assert_eq!(
        *log.lock().unwrap(),
        ["Connected", "before snapshot=true", "Disconnected", "Connected", "during snapshot=true", "after snapshot=false"]
    );
}
