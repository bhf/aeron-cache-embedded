//! Transport-neutral abstraction so the embedded caches ([`crate::EmbeddedCache`],
//! [`crate::EmbeddedCounters`]) work over either transport: the HTTP+WS [`crate::AeronCacheClient`]
//! or the Aeron [`crate::AeronGatewayClient`].
//!
//! [`CacheTransport`] exposes the common synchronous cache and counter operations plus
//! `subscribe_*_updates`, which delivers decoded update events to a callback in the background and
//! returns a [`CacheSubscription`] handle that unsubscribes when dropped — independent of whether the
//! underlying transport is a WebSocket or an Aeron subscription.

use crate::ws_stream::{StreamDecoder, StreamEvent};
use crate::{
    AeronCacheClient, CacheUpdateEvent, CounterResponse, CounterUpdateEvent, CreateResponse,
    DeleteCacheResponse, DeleteItemResponse, GetItemResponse, PatchItemResponse, PutItemResponse,
};
use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

/// Callback types for streaming updates.
pub type CacheHandler = Arc<dyn Fn(CacheUpdateEvent) + Send + Sync>;
pub type CounterHandler = Arc<dyn Fn(CounterUpdateEvent) + Send + Sync>;
/// Callback type for connection changes under a subscription. See [`ConnectionState`].
pub type StateHandler = Arc<dyn Fn(ConnectionState) + Send + Sync>;

/// The state of the connection carrying a subscription.
///
/// `Connected` is reported when the subscription is first made and after every reconnect, always before
/// any update from that connection. A `Connected` that follows a `Disconnected` therefore marks a gap:
/// changes made in between are not streamed, and if the subscription hydrates, the entries that follow
/// with `snapshot` set are the complete current contents. A key missing from them was deleted.
///
/// State callbacks run on the thread that delivers updates (the first `Connected` on the subscribing
/// thread), so like update callbacks they must not block or issue commands on the same client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Connected,
    Disconnected,
}

/// A state handler that runs `action` on each reconnect, i.e. on every `Connected` but the first.
pub(crate) fn on_reconnect(action: impl Fn() + Send + Sync + 'static) -> StateHandler {
    let dropped = AtomicBool::new(false);
    Arc::new(move |state| match state {
        ConnectionState::Disconnected => dropped.store(true, Ordering::Release),
        ConnectionState::Connected => {
            if dropped.swap(false, Ordering::AcqRel) {
                action();
            }
        }
    })
}

/// A handle to an active subscription. Dropping it unsubscribes / stops the background reader.
pub trait CacheSubscription: Send {}

/// Transport-neutral view of the Aeron Cache operations used by the embedded caches.
pub trait CacheTransport {
    // ---- cache ops ----
    fn put_item(&self, cache_id: &str, key: &str, value: &str) -> Result<PutItemResponse, Box<dyn Error>>;
    fn put_timed_item(&self, cache_id: &str, key: &str, value: &str, ttl: i64) -> Result<PutItemResponse, Box<dyn Error>>;
    fn get_item(&self, cache_id: &str, key: &str) -> Result<GetItemResponse, Box<dyn Error>>;
    fn delete_item(&self, cache_id: &str, key: &str) -> Result<DeleteItemResponse, Box<dyn Error>>;
    fn delete_cache(&self, cache_id: &str) -> Result<DeleteCacheResponse, Box<dyn Error>>;
    /// Deep-merge a JSON fragment into a stored value instead of replacing it (RFC 7386 JSON Merge
    /// Patch: a `null` field in the fragment deletes that field). Underpins [`crate::EmbeddedObjects`].
    fn patch_item(&self, cache_id: &str, key: &str, value: &str) -> Result<PatchItemResponse, Box<dyn Error>>;

    // ---- counter ops ----
    fn create_counter_cache(&self, cache_id: &str) -> Result<CreateResponse, Box<dyn Error>>;
    fn put_counter(&self, cache_id: &str, key: &str, value: i64) -> Result<PutItemResponse, Box<dyn Error>>;
    fn put_timed_counter(&self, cache_id: &str, key: &str, value: i64, ttl: i64) -> Result<PutItemResponse, Box<dyn Error>>;
    fn get_counter(&self, cache_id: &str, key: &str) -> Result<CounterResponse, Box<dyn Error>>;
    fn increment_counter(&self, cache_id: &str, key: &str, amount: i64) -> Result<CounterResponse, Box<dyn Error>>;
    fn decrement_counter(&self, cache_id: &str, key: &str, amount: i64) -> Result<CounterResponse, Box<dyn Error>>;
    fn set_counter(&self, cache_id: &str, key: &str, value: i64) -> Result<CounterResponse, Box<dyn Error>>;
    fn delete_counter(&self, cache_id: &str, key: &str) -> Result<DeleteItemResponse, Box<dyn Error>>;
    fn delete_counter_cache(&self, cache_id: &str) -> Result<DeleteCacheResponse, Box<dyn Error>>;

    // ---- subscriptions ----
    /// Subscribe to streaming updates for a cache; `handler` is invoked in the background per event.
    fn subscribe_cache_updates(&self, cache_id: &str, hydrate: bool, handler: CacheHandler) -> Result<Box<dyn CacheSubscription>, Box<dyn Error>> {
        self.subscribe_cache_updates_filtered(cache_id, hydrate, None, None, handler)
    }
    /// Subscribe to streaming updates for a cache with an optional key filter and subscription mode
    /// (`"full"` — streams full values as `ADD_ITEM` — or `"patch"` — streams only changed fields as
    /// `PATCH_ITEM`). Underpins [`crate::EmbeddedObjects`]'s patch-mode subscriptions.
    fn subscribe_cache_updates_filtered(&self, cache_id: &str, hydrate: bool, keys: Option<&str>, mode: Option<&str>, handler: CacheHandler) -> Result<Box<dyn CacheSubscription>, Box<dyn Error>>;
    /// As [`Self::subscribe_cache_updates_filtered`], also reporting connection changes to `on_state` so
    /// the caller can tell when updates may have been missed (see [`ConnectionState`]).
    ///
    /// The default implementation is for transports that cannot observe their connection, and never
    /// calls `on_state`. Every transport in this crate overrides it.
    fn subscribe_cache_updates_observed(&self, cache_id: &str, hydrate: bool, keys: Option<&str>, mode: Option<&str>, handler: CacheHandler, on_state: StateHandler) -> Result<Box<dyn CacheSubscription>, Box<dyn Error>> {
        let _ = on_state;
        self.subscribe_cache_updates_filtered(cache_id, hydrate, keys, mode, handler)
    }
    /// Subscribe to streaming updates for a counter cache.
    fn subscribe_counter_updates(&self, cache_id: &str, hydrate: bool, handler: CounterHandler) -> Result<Box<dyn CacheSubscription>, Box<dyn Error>>;
    /// The counter-cache equivalent of [`Self::subscribe_cache_updates_observed`].
    fn subscribe_counter_updates_observed(&self, cache_id: &str, hydrate: bool, handler: CounterHandler, on_state: StateHandler) -> Result<Box<dyn CacheSubscription>, Box<dyn Error>> {
        let _ = on_state;
        self.subscribe_counter_updates(cache_id, hydrate, handler)
    }

    // ---- embedded caches ----
    /// A transport-neutral local-mirroring cache backed by this transport.
    fn embedded_cache(&self, cache_id: &str) -> crate::EmbeddedCache<'_>
    where
        Self: Sized,
    {
        crate::EmbeddedCache::new(self, cache_id.to_string())
    }

    /// A transport-neutral local-mirroring counter cache backed by this transport.
    fn embedded_counter_cache(&self, cache_id: &str) -> crate::EmbeddedCounters<'_>
    where
        Self: Sized,
    {
        crate::EmbeddedCounters::new(self, cache_id.to_string())
    }

    /// A transport-neutral local-mirroring cache whose values are JSON objects. Unlike
    /// [`Self::embedded_cache`], it deep-merges `PATCH_ITEM` deltas into the stored object.
    fn embedded_object_cache(&self, cache_id: &str) -> crate::EmbeddedObjects<'_>
    where
        Self: Sized,
    {
        crate::EmbeddedObjects::new(self, cache_id.to_string())
    }
}

// ------------------------------------------------------------------ HTTP+WS transport

/// How often a waiting reader re-checks whether it has been stopped.
const STOP_CHECK_INTERVAL: Duration = Duration::from_millis(50);

/// A background WebSocket reader that drives update callbacks. Stops on drop.
pub struct WsSubscription {
    stop: Arc<AtomicBool>,
    /// Set while the reader may be blocked dialling, when dropping must not wait for it.
    reconnecting: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl CacheSubscription for WsSubscription {}

impl Drop for WsSubscription {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            // A reconnecting reader delivers nothing more once stopped, so it is left to exit alone.
            if !self.reconnecting.load(Ordering::SeqCst) {
                let _ = h.join();
            }
        }
    }
}

/// Set a read timeout on the underlying TCP stream so a reader blocked waiting for data periodically
/// regains control, to observe a stop flag or let writers take the socket.
pub(crate) fn set_ws_read_timeout(socket: &mut WebSocket<MaybeTlsStream<std::net::TcpStream>>, timeout: Duration) {
    let stream = match socket.get_mut() {
        MaybeTlsStream::Plain(s) => s,
        MaybeTlsStream::Rustls(s) => s.get_mut(),
        _ => return,
    };
    let _ = stream.set_read_timeout(Some(timeout));
}

/// Sleep for `duration`, returning early once `stop` is set.
pub(crate) fn sleep_unless_stopped(duration: Duration, stopped: impl Fn() -> bool) {
    let deadline = Instant::now() + duration;
    while !stopped() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        std::thread::sleep(remaining.min(STOP_CHECK_INTERVAL));
    }
}

/// Connect to `url` and spawn a background thread that decodes its updates, reconnecting to the same
/// `url` when the connection drops, until the returned subscription is dropped.
fn spawn_ws_reader<E: StreamEvent>(
    url: url::Url,
    on_event: impl Fn(E) + Send + 'static,
    on_state: StateHandler,
) -> Result<WsSubscription, Box<dyn Error>> {
    let (mut socket, _) = tungstenite::connect(url.clone())?;
    set_ws_read_timeout(&mut socket, Duration::from_millis(300));
    let stop = Arc::new(AtomicBool::new(false));
    let reconnecting = Arc::new(AtomicBool::new(false));
    let subscription_stop = stop.clone();
    let subscription_reconnecting = reconnecting.clone();
    on_state(ConnectionState::Connected);
    let handle = std::thread::spawn(move || {
        let stopped = || stop.load(Ordering::SeqCst);
        let mut decoder = StreamDecoder::default();
        // Full-jitter backoff between reconnect attempts, so many readers that lost the same
        // backend at once do not all redial on the same tick (a reconnect storm).
        let mut backoff = crate::backoff::FullJitterBackoff::new(
            Duration::from_millis(500),
            Duration::from_secs(30),
        );
        while !stopped() {
            match socket.read_message() {
                Ok(Message::Text(text)) => {
                    // Reset on data rather than on connecting, so a server that accepts and then
                    // drops connections is still backed off from.
                    backoff.reset();
                    if let Some(event) = decoder.decode(&text) {
                        on_event(event);
                    }
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    // idle read timeout — loop to re-check the stop flag
                }
                Err(_) => {
                    if stopped() {
                        return;
                    }
                    on_state(ConnectionState::Disconnected);
                    reconnecting.store(true, Ordering::SeqCst);
                    socket = loop {
                        sleep_unless_stopped(backoff.next_delay(), stopped);
                        if stopped() {
                            return;
                        }
                        if let Ok((s, _)) = tungstenite::connect(url.clone()) {
                            break s;
                        }
                    };
                    reconnecting.store(false, Ordering::SeqCst);
                    if stopped() {
                        return;
                    }
                    set_ws_read_timeout(&mut socket, Duration::from_millis(300));
                    decoder = StreamDecoder::default();
                    on_state(ConnectionState::Connected);
                }
            }
        }
    });
    Ok(WsSubscription { stop: subscription_stop, reconnecting: subscription_reconnecting, handle: Some(handle) })
}

impl CacheTransport for AeronCacheClient {
    fn put_item(&self, cache_id: &str, key: &str, value: &str) -> Result<PutItemResponse, Box<dyn Error>> {
        self.put_item(cache_id, key, value)
    }
    fn put_timed_item(&self, cache_id: &str, key: &str, value: &str, ttl: i64) -> Result<PutItemResponse, Box<dyn Error>> {
        self.put_timed_item(cache_id, key, value, ttl)
    }
    fn get_item(&self, cache_id: &str, key: &str) -> Result<GetItemResponse, Box<dyn Error>> {
        self.get_item(cache_id, key)
    }
    fn delete_item(&self, cache_id: &str, key: &str) -> Result<DeleteItemResponse, Box<dyn Error>> {
        self.delete_item(cache_id, key)
    }
    fn delete_cache(&self, cache_id: &str) -> Result<DeleteCacheResponse, Box<dyn Error>> {
        self.delete_cache(cache_id)
    }
    fn patch_item(&self, cache_id: &str, key: &str, value: &str) -> Result<PatchItemResponse, Box<dyn Error>> {
        self.patch_item(cache_id, key, value)
    }

    fn create_counter_cache(&self, cache_id: &str) -> Result<CreateResponse, Box<dyn Error>> {
        self.create_counter_cache(cache_id)
    }
    fn put_counter(&self, cache_id: &str, key: &str, value: i64) -> Result<PutItemResponse, Box<dyn Error>> {
        self.put_counter(cache_id, key, value)
    }
    fn put_timed_counter(&self, cache_id: &str, key: &str, value: i64, ttl: i64) -> Result<PutItemResponse, Box<dyn Error>> {
        self.put_timed_counter(cache_id, key, value, ttl)
    }
    fn get_counter(&self, cache_id: &str, key: &str) -> Result<CounterResponse, Box<dyn Error>> {
        self.get_counter(cache_id, key)
    }
    fn increment_counter(&self, cache_id: &str, key: &str, amount: i64) -> Result<CounterResponse, Box<dyn Error>> {
        self.increment_counter(cache_id, key, amount)
    }
    fn decrement_counter(&self, cache_id: &str, key: &str, amount: i64) -> Result<CounterResponse, Box<dyn Error>> {
        self.decrement_counter(cache_id, key, amount)
    }
    fn set_counter(&self, cache_id: &str, key: &str, value: i64) -> Result<CounterResponse, Box<dyn Error>> {
        self.set_counter(cache_id, key, value)
    }
    fn delete_counter(&self, cache_id: &str, key: &str) -> Result<DeleteItemResponse, Box<dyn Error>> {
        self.delete_counter(cache_id, key)
    }
    fn delete_counter_cache(&self, cache_id: &str) -> Result<DeleteCacheResponse, Box<dyn Error>> {
        self.delete_counter_cache(cache_id)
    }

    fn subscribe_cache_updates_filtered(&self, cache_id: &str, hydrate: bool, keys: Option<&str>, mode: Option<&str>, handler: CacheHandler) -> Result<Box<dyn CacheSubscription>, Box<dyn Error>> {
        self.subscribe_cache_updates_observed(cache_id, hydrate, keys, mode, handler, Arc::new(|_| {}))
    }

    fn subscribe_cache_updates_observed(&self, cache_id: &str, hydrate: bool, keys: Option<&str>, mode: Option<&str>, handler: CacheHandler, on_state: StateHandler) -> Result<Box<dyn CacheSubscription>, Box<dyn Error>> {
        let url = self.subscription_url(cache_id, hydrate, keys, mode)?;
        Ok(Box::new(spawn_ws_reader(url, move |event: CacheUpdateEvent| handler(event), on_state)?))
    }

    fn subscribe_counter_updates(&self, cache_id: &str, hydrate: bool, handler: CounterHandler) -> Result<Box<dyn CacheSubscription>, Box<dyn Error>> {
        self.subscribe_counter_updates_observed(cache_id, hydrate, handler, Arc::new(|_| {}))
    }

    fn subscribe_counter_updates_observed(&self, cache_id: &str, hydrate: bool, handler: CounterHandler, on_state: StateHandler) -> Result<Box<dyn CacheSubscription>, Box<dyn Error>> {
        let url = self.subscription_counter_url(cache_id, hydrate, None)?;
        Ok(Box::new(spawn_ws_reader(url, move |event: CounterUpdateEvent| handler(event), on_state)?))
    }
}

// ------------------------------------------------------------------ Aeron gateway transport

#[cfg(feature = "aeron")]
use crate::gateway::{AeronGatewayClient, GatewaySubscription};

#[cfg(feature = "aeron")]
impl CacheSubscription for GatewaySubscription {}

#[cfg(feature = "aeron")]
impl CacheTransport for AeronGatewayClient {
    fn put_item(&self, cache_id: &str, key: &str, value: &str) -> Result<PutItemResponse, Box<dyn Error>> {
        self.put_item(cache_id, key, value)
    }
    fn put_timed_item(&self, cache_id: &str, key: &str, value: &str, ttl: i64) -> Result<PutItemResponse, Box<dyn Error>> {
        self.put_timed_item(cache_id, key, value, ttl)
    }
    fn get_item(&self, cache_id: &str, key: &str) -> Result<GetItemResponse, Box<dyn Error>> {
        self.get_item(cache_id, key)
    }
    fn delete_item(&self, cache_id: &str, key: &str) -> Result<DeleteItemResponse, Box<dyn Error>> {
        self.delete_item(cache_id, key)
    }
    fn delete_cache(&self, cache_id: &str) -> Result<DeleteCacheResponse, Box<dyn Error>> {
        self.delete_cache(cache_id)
    }
    fn patch_item(&self, cache_id: &str, key: &str, value: &str) -> Result<PatchItemResponse, Box<dyn Error>> {
        self.patch_item(cache_id, key, value)
    }

    fn create_counter_cache(&self, cache_id: &str) -> Result<CreateResponse, Box<dyn Error>> {
        self.create_counter_cache(cache_id)
    }
    fn put_counter(&self, cache_id: &str, key: &str, value: i64) -> Result<PutItemResponse, Box<dyn Error>> {
        self.put_counter(cache_id, key, value)
    }
    fn put_timed_counter(&self, cache_id: &str, key: &str, value: i64, ttl: i64) -> Result<PutItemResponse, Box<dyn Error>> {
        self.put_timed_counter(cache_id, key, value, ttl)
    }
    fn get_counter(&self, cache_id: &str, key: &str) -> Result<CounterResponse, Box<dyn Error>> {
        self.get_counter(cache_id, key)
    }
    fn increment_counter(&self, cache_id: &str, key: &str, amount: i64) -> Result<CounterResponse, Box<dyn Error>> {
        self.increment_counter(cache_id, key, amount)
    }
    fn decrement_counter(&self, cache_id: &str, key: &str, amount: i64) -> Result<CounterResponse, Box<dyn Error>> {
        self.decrement_counter(cache_id, key, amount)
    }
    fn set_counter(&self, cache_id: &str, key: &str, value: i64) -> Result<CounterResponse, Box<dyn Error>> {
        self.set_counter(cache_id, key, value)
    }
    fn delete_counter(&self, cache_id: &str, key: &str) -> Result<DeleteItemResponse, Box<dyn Error>> {
        self.delete_counter(cache_id, key)
    }
    fn delete_counter_cache(&self, cache_id: &str) -> Result<DeleteCacheResponse, Box<dyn Error>> {
        self.delete_counter_cache(cache_id)
    }

    fn subscribe_cache_updates_filtered(&self, cache_id: &str, hydrate: bool, keys: Option<&str>, mode: Option<&str>, handler: CacheHandler) -> Result<Box<dyn CacheSubscription>, Box<dyn Error>> {
        self.subscribe_cache_updates_observed(cache_id, hydrate, keys, mode, handler, Arc::new(|_| {}))
    }

    fn subscribe_cache_updates_observed(&self, cache_id: &str, hydrate: bool, keys: Option<&str>, mode: Option<&str>, handler: CacheHandler, on_state: StateHandler) -> Result<Box<dyn CacheSubscription>, Box<dyn Error>> {
        let sub = self.subscribe_observed(cache_id, hydrate, mode, keys, move |event| handler(event), on_state)?;
        Ok(Box::new(sub))
    }

    fn subscribe_counter_updates(&self, cache_id: &str, hydrate: bool, handler: CounterHandler) -> Result<Box<dyn CacheSubscription>, Box<dyn Error>> {
        self.subscribe_counter_updates_observed(cache_id, hydrate, handler, Arc::new(|_| {}))
    }

    fn subscribe_counter_updates_observed(&self, cache_id: &str, hydrate: bool, handler: CounterHandler, on_state: StateHandler) -> Result<Box<dyn CacheSubscription>, Box<dyn Error>> {
        let sub = self.subscribe_counter_observed(cache_id, hydrate, move |event| handler(event), on_state)?;
        Ok(Box::new(sub))
    }
}
