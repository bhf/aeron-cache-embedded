use std::error::Error;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tungstenite::Message;
use crate::backoff::FullJitterBackoff;
use crate::mirror::{self, Mirror};
use crate::ws_stream::StreamDecoder;
use crate::{AeronCacheClient, CounterUpdateEvent, CounterResponse, PutItemResponse, DeleteItemResponse, DeleteCacheResponse};

pub struct EmbeddedCounterCache<'a> {
    client: &'a AeronCacheClient,
    cache_id: String,
    local_cache: Arc<RwLock<Mirror<i64>>>,
}

/// A subscription driven by the caller: each [`Self::read_message`] applies one update to the local cache.
///
/// A dropped connection is re-established inside `read_message`, with the original hydration, key filters
/// and mode. Each connection starts with the server's `subscribed` message, so any after the first marks a
/// reconnect.
pub struct UpdatingCounterWebSocket {
    socket: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>,
    url: url::Url,
    hydrate: bool,
    decoder: StreamDecoder,
    backoff: FullJitterBackoff,
    local_cache: Arc<RwLock<Mirror<i64>>>,
}

impl UpdatingCounterWebSocket {
    pub fn read_message(&mut self) -> Result<Message, Box<dyn Error>> {
        loop {
            match self.socket.read_message() {
                Ok(msg) => {
                    if let Message::Text(ref text) = msg {
                        self.backoff.reset();
                        if let Some(event) = self.decoder.decode::<CounterUpdateEvent>(text) {
                            if let Ok(mut cache) = self.local_cache.write() {
                                cache.before_update(event.snapshot);
                                match event.event_type.as_str() {
                                    "ADD_ITEM" => {
                                        if let (Some(k), Some(v)) = (event.item_key, event.item_value) {
                                            cache.insert(k, v);
                                        }
                                    }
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

impl<'a> EmbeddedCounterCache<'a> {
    pub fn new(client: &'a AeronCacheClient, cache_id: String) -> Self {
        EmbeddedCounterCache {
            client,
            cache_id,
            local_cache: Arc::new(RwLock::new(Mirror::new())),
        }
    }

    pub fn get(&self, key: &str) -> Option<i64> {
        mirror::read(&self.local_cache, |cache| cache.get(key).copied())
    }

    pub fn insert(&self, key: &str, value: i64) -> Result<PutItemResponse, Box<dyn Error>> {
        self.client.put_counter(&self.cache_id, key, value)
    }

    pub fn insert_timed(&self, key: &str, value: i64, ttl: i64) -> Result<PutItemResponse, Box<dyn Error>> {
        self.client.put_timed_counter(&self.cache_id, key, value, ttl)
    }

    pub fn get_remote(&self, key: &str) -> Result<CounterResponse, Box<dyn Error>> {
        self.client.get_counter(&self.cache_id, key)
    }

    pub fn increment(&self, key: &str, amount: i64) -> Result<CounterResponse, Box<dyn Error>> {
        self.client.increment_counter(&self.cache_id, key, amount)
    }

    pub fn decrement(&self, key: &str, amount: i64) -> Result<CounterResponse, Box<dyn Error>> {
        self.client.decrement_counter(&self.cache_id, key, amount)
    }

    pub fn set(&self, key: &str, value: i64) -> Result<CounterResponse, Box<dyn Error>> {
        self.client.set_counter(&self.cache_id, key, value)
    }

    pub fn remove(&self, key: &str) -> Result<DeleteItemResponse, Box<dyn Error>> {
        self.client.delete_counter(&self.cache_id, key)
    }

    pub fn clear(&self) -> Result<DeleteCacheResponse, Box<dyn Error>> {
        self.client.delete_counter_cache(&self.cache_id)
    }

    pub async fn insert_async(&self, key: &str, value: i64) -> Result<PutItemResponse, Box<dyn Error>> {
        self.client.put_counter_async(&self.cache_id, key, value).await
    }

    pub async fn insert_timed_async(&self, key: &str, value: i64, ttl: i64) -> Result<PutItemResponse, Box<dyn Error>> {
        self.client.put_timed_counter_async(&self.cache_id, key, value, ttl).await
    }

    pub async fn get_remote_async(&self, key: &str) -> Result<CounterResponse, Box<dyn Error>> {
        self.client.get_counter_async(&self.cache_id, key).await
    }

    pub async fn increment_async(&self, key: &str, amount: i64) -> Result<CounterResponse, Box<dyn Error>> {
        self.client.increment_counter_async(&self.cache_id, key, amount).await
    }

    pub async fn decrement_async(&self, key: &str, amount: i64) -> Result<CounterResponse, Box<dyn Error>> {
        self.client.decrement_counter_async(&self.cache_id, key, amount).await
    }

    pub async fn set_async(&self, key: &str, value: i64) -> Result<CounterResponse, Box<dyn Error>> {
        self.client.set_counter_async(&self.cache_id, key, value).await
    }

    pub async fn remove_async(&self, key: &str) -> Result<DeleteItemResponse, Box<dyn Error>> {
        self.client.delete_counter_async(&self.cache_id, key).await
    }

    pub async fn clear_async(&self) -> Result<DeleteCacheResponse, Box<dyn Error>> {
        self.client.delete_counter_cache_async(&self.cache_id).await
    }

    pub fn subscribe(&self) -> Result<UpdatingCounterWebSocket, Box<dyn Error>> {
        self.subscribe_ext(false)
    }

    pub fn subscribe_ext(&self, hydrate: bool) -> Result<UpdatingCounterWebSocket, Box<dyn Error>> {
        self.subscribe_filtered(hydrate, None)
    }

    /// Subscribe with optional key filters. (Patch `mode` is cache-only, so counters take `keys` only.)
    pub fn subscribe_filtered(&self, hydrate: bool, keys: Option<&str>) -> Result<UpdatingCounterWebSocket, Box<dyn Error>> {
        let url = self.client.subscription_counter_url(&self.cache_id, hydrate, keys)?;
        let (socket, _) = tungstenite::connect(url.clone())?;
        Ok(UpdatingCounterWebSocket {
            socket,
            url,
            hydrate,
            decoder: StreamDecoder::default(),
            backoff: FullJitterBackoff::new(Duration::from_millis(500), Duration::from_secs(30)),
            local_cache: self.local_cache.clone(),
        })
    }
}
