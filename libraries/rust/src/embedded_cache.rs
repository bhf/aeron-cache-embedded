use std::error::Error;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tungstenite::Message;
use crate::backoff::FullJitterBackoff;
use crate::mirror::{self, Mirror};
use crate::ws_stream::StreamDecoder;
use crate::{AeronCacheClient, CacheUpdateEvent, PutItemResponse, GetItemResponse, DeleteItemResponse, DeleteCacheResponse};

pub struct EmbeddedAeronCache<'a> {
    client: &'a AeronCacheClient,
    cache_id: String,
    local_cache: Arc<RwLock<Mirror<String>>>,
}

/// A subscription driven by the caller: each [`Self::read_message`] applies one update to the local cache.
///
/// A dropped connection is re-established inside `read_message`, with the original hydration, key filters
/// and mode. Each connection starts with the server's `subscribed` message, so any after the first marks a
/// reconnect.
pub struct UpdatingWebSocket {
    socket: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>,
    url: url::Url,
    hydrate: bool,
    decoder: StreamDecoder,
    backoff: FullJitterBackoff,
    local_cache: Arc<RwLock<Mirror<String>>>,
}

impl UpdatingWebSocket {
    pub fn read_message(&mut self) -> Result<Message, Box<dyn Error>> {
        loop {
            match self.socket.read_message() {
                Ok(msg) => {
                    if let Message::Text(ref text) = msg {
                        self.backoff.reset();
                        if let Some(event) = self.decoder.decode::<CacheUpdateEvent>(text) {
                            if let Ok(mut cache) = self.local_cache.write() {
                                cache.before_update(event.snapshot);
                                match event.event_type.as_str() {
                                    "ADD_ITEM" => {
                                        if let (Some(k), Some(v)) = (event.item_key, event.item_value) {
                                            cache.insert(k, v);
                                        }
                                    }
                                    // PATCH_ITEM is intentionally ignored: a delta cannot be merged into
                                    // an opaque string without losing untouched fields. Use
                                    // `EmbeddedObjects` for patch-mode subscriptions.
                                    "PATCH_ITEM" => {}
                                    "REMOVE_ITEM" => {
                                        if let Some(ref k) = event.item_key {
                                            cache.remove(k);
                                        }
                                    }
                                    "CLEAR_CACHE" | "DELETE_CACHE" => {
                                        cache.clear();
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    return Ok(msg);
                }
                Err(tungstenite::Error::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(_) => {
                    self.socket = loop {
                        std::thread::sleep(self.backoff.next_delay());
                        if let Ok((socket, _)) = tungstenite::connect(self.url.clone()) {
                            break socket;
                        }
                    };
                    self.decoder = StreamDecoder::default();
                    if let Ok(mut cache) = self.local_cache.write() {
                        cache.on_reconnect(self.hydrate);
                    }
                }
            }
        }
    }

    pub fn write_message(&mut self, msg: Message) -> Result<(), Box<dyn Error>> {
        self.socket.write_message(msg).map_err(|e| e.into())
    }
}

impl<'a> EmbeddedAeronCache<'a> {
    pub fn new(client: &'a AeronCacheClient, cache_id: String) -> Self {
        EmbeddedAeronCache {
            client,
            cache_id,
            local_cache: Arc::new(RwLock::new(Mirror::new())),
        }
    }

    pub fn get(&self, key: &str) -> Option<String> {
        mirror::read(&self.local_cache, |cache| cache.get(key).cloned())
    }

    pub fn insert(&self, key: &str, value: &str) -> Result<PutItemResponse, Box<dyn Error>> {
        self.client.put_item(&self.cache_id, key, value)
    }

    pub fn insert_timed(&self, key: &str, value: &str, ttl: i64) -> Result<PutItemResponse, Box<dyn Error>> {
        self.client.put_timed_item(&self.cache_id, key, value, ttl)
    }

    pub fn get_remote(&self, key: &str) -> Result<GetItemResponse, Box<dyn Error>> {
        self.client.get_item(&self.cache_id, key)
    }

    pub fn remove(&self, key: &str) -> Result<DeleteItemResponse, Box<dyn Error>> {
        self.client.delete_item(&self.cache_id, key)
    }

    pub fn clear(&self) -> Result<DeleteCacheResponse, Box<dyn Error>> {
        self.client.delete_cache(&self.cache_id)
    }

    pub async fn insert_async(&self, key: &str, value: &str) -> Result<PutItemResponse, Box<dyn Error>> {
        self.client.put_item_async(&self.cache_id, key, value).await
    }

    pub async fn insert_timed_async(&self, key: &str, value: &str, ttl: i64) -> Result<PutItemResponse, Box<dyn Error>> {
        self.client.put_timed_item_async(&self.cache_id, key, value, ttl).await
    }

    pub async fn get_remote_async(&self, key: &str) -> Result<GetItemResponse, Box<dyn Error>> {
        self.client.get_item_async(&self.cache_id, key).await
    }

    pub async fn remove_async(&self, key: &str) -> Result<DeleteItemResponse, Box<dyn Error>> {
        self.client.delete_item_async(&self.cache_id, key).await
    }

    pub async fn clear_async(&self) -> Result<DeleteCacheResponse, Box<dyn Error>> {
        self.client.delete_cache_async(&self.cache_id).await
    }

    pub fn subscribe(&self) -> Result<UpdatingWebSocket, Box<dyn Error>> {
        self.subscribe_ext(false)
    }

    pub fn subscribe_ext(&self, hydrate: bool) -> Result<UpdatingWebSocket, Box<dyn Error>> {
        self.subscribe_filtered(hydrate, None, None)
    }

    /// Subscribe with optional key filters and subscription mode. Only `"full"` (or `None` for the
    /// server default) is supported; `"patch"` is rejected because a delta cannot be merged into an
    /// opaque string value without corrupting it — use [`crate::EmbeddedObjects`] for patch mode.
    pub fn subscribe_filtered(&self, hydrate: bool, keys: Option<&str>, mode: Option<&str>) -> Result<UpdatingWebSocket, Box<dyn Error>> {
        if matches!(mode, Some(m) if m.eq_ignore_ascii_case("patch")) {
            return Err("EmbeddedAeronCache does not support patch-mode subscriptions: PATCH_ITEM deltas \
                cannot be merged into opaque string values. Use EmbeddedObjects instead."
                .into());
        }
        let url = self.client.subscription_url(&self.cache_id, hydrate, keys, mode)?;
        let (socket, _) = tungstenite::connect(url.clone())?;
        Ok(UpdatingWebSocket {
            socket,
            url,
            hydrate,
            decoder: StreamDecoder::default(),
            backoff: FullJitterBackoff::new(Duration::from_millis(500), Duration::from_secs(30)),
            local_cache: self.local_cache.clone(),
        })
    }
}
