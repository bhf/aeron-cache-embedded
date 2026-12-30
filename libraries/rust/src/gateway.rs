//! Aeron gateway transport for Aeron Cache — the low-latency, bidirectional alternative to the
//! HTTP+WS [`crate::AeronCacheClient`].
//!
//! It speaks the shared SBE wire protocol (`sbe/gateway-schema.xml`) over Aeron response channels
//! (`control-mode=response`): the client opens a response subscription and stamps its registration id
//! onto the request publication (`response-correlation-id`), so the gateway routes responses back
//! without an application-level handshake. A background thread polls the response subscription and
//! dispatches decoded frames to the pending request that is waiting on them (correlated by a
//! client-minted correlation id) and to streaming-subscription listeners.

use crate::gateway_messages::message_header_codec;
use crate::gateway_messages::{
    boolean_type, bulk_operation_type, gateway_bulk_request_codec, gateway_bulk_response_codec,
    gateway_command_codec, gateway_command_response_codec, gateway_entries_codec,
    gateway_error_codec, gateway_hash_codec, gateway_stats_codec, gateway_stream_update_codec,
    gateway_subscribe_ack_codec, gateway_subscribe_codec, gateway_timers_codec,
    gateway_unsubscribe_codec, operation_status, subscription_mode, update_event_type, ReadBuf, WriteBuf,
};
use crate::{
    BulkCacheOpsRequest, BulkCacheOpsResponse, CacheDetails, CacheItem, CacheOperationResponse,
    CacheUpdateEvent, CounterItem, CounterResponse, CounterUpdateEvent, CreateResponse,
    DeleteCacheResponse, DeleteItemResponse, GetCacheHashResponse, GetCacheResponse,
    GetCountersResponse, GetItemResponse, PutItemResponse,
};
use rusteron_client::*;
use std::collections::HashMap;
use crate::transport::{ConnectionState, StateHandler};
use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

// ------------------------------------------------------------------ constants

/// Default gateway request endpoint port.
pub const DEFAULT_REQUEST_PORT: u16 = 7075;
/// Default gateway response control endpoint port.
pub const DEFAULT_RESPONSE_CONTROL_PORT: u16 = 7076;
/// Default gateway request stream id.
pub const DEFAULT_REQUEST_STREAM_ID: i32 = 100;
/// Default gateway response stream id.
pub const DEFAULT_RESPONSE_STREAM_ID: i32 = 101;

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const FRAGMENT_LIMIT: usize = 16;
/// How often the poll thread checks connection health and, while reconnecting, warms up the gateway.
const CONNECTION_HEALTH_INTERVAL: Duration = Duration::from_millis(250);
/// Smallest gap between reconnect actions (warmup probe / rebuild attempt); doubles each attempt.
const RECONNECT_BACKOFF_BASE: Duration = Duration::from_millis(250);
/// Upper bound on that gap, so backoff plateaus instead of growing without limit.
const RECONNECT_BACKOFF_CAP: Duration = Duration::from_secs(5);

// ------------------------------------------------------------------ transport media

/// The Aeron media used for the gateway connection, either UDP (the default) or IPC.
///
/// Response channels (`control-mode=response`) work over both media in Aeron: the driver keys each
/// client's response publication on the request publication's `response-correlation-id` regardless of
/// media, so no endpoints are required for the correlation itself. The only difference is that UDP
/// channels carry endpoint addresses, whereas IPC channels have none — those params are simply ignored
/// for [`TransportMedia::Ipc`].
///
/// IPC requires this client and the gateway server to share a single media driver (same host, same
/// `aeron_dir`/`AERON_DIR`); it is intended for co-located deployments. UDP remains the default for
/// everything else. Mirrors the server's `TransportMedia` and the Java client's equivalent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransportMedia {
    #[default]
    Udp,
    Ipc,
}

impl TransportMedia {
    /// Parse a media selection (e.g. from a CLI flag or environment variable), defaulting to
    /// [`TransportMedia::Udp`] when `value` is empty or unrecognised.
    pub fn parse(value: &str) -> Self {
        match value.trim().to_lowercase().as_str() {
            "ipc" => TransportMedia::Ipc,
            _ => TransportMedia::Udp,
        }
    }

    /// Builder for the client's request publication. `endpoint` is required (and used) for UDP, ignored
    /// for IPC.
    fn request_publication(&self, endpoint: Option<&str>) -> Result<AeronUriStringBuilder, Box<dyn Error>> {
        match self {
            TransportMedia::Udp => {
                let endpoint = endpoint.ok_or("UDP transport requires a request endpoint")?;
                Ok(AeronUriStringBuilder::udp(endpoint)?)
            }
            TransportMedia::Ipc => Ok(AeronUriStringBuilder::ipc()?),
        }
    }

    /// Builder for a response channel (`control-mode=response`) — the client's response subscription.
    /// `control` is required (and used) for UDP, ignored for IPC.
    fn response_channel(&self, control: Option<&str>) -> Result<AeronUriStringBuilder, Box<dyn Error>> {
        match self {
            TransportMedia::Udp => {
                let control = control.ok_or("UDP transport requires a response control endpoint")?;
                Ok(AeronUriStringBuilder::udp_control(control, ControlMode::Response)?)
            }
            TransportMedia::Ipc => {
                let builder = AeronUriStringBuilder::ipc()?;
                builder.control_mode(ControlMode::Response)?;
                Ok(builder)
            }
        }
    }
}

/// Message type ids carried in `GatewayCommand.msgType` (mirror the server's `CacheRequestMessageTypes`).
mod msg {
    pub const CREATE_CACHE: u16 = 1;
    pub const ADD_CACHE_ENTRY: u16 = 2;
    pub const GET_CACHE_ENTRY: u16 = 3;
    pub const CLEAR_CACHE: u16 = 4;
    pub const DELETE_CACHE: u16 = 5;
    pub const GET_CACHE_ENTRIES: u16 = 6;
    pub const GET_CACHE_STATS: u16 = 9;
    pub const REMOVE_CACHE_ENTRY: u16 = 10;
    pub const PATCH_CACHE_ENTRY: u16 = 12;
    pub const CANCEL_CACHE_ITEM_REMOVAL: u16 = 13;
    pub const GET_TIMERS: u16 = 14;
    pub const GET_CACHE_HASH: u16 = 15;

    pub const CREATE_COUNTER_CACHE: u16 = 101;
    pub const ADD_COUNTER_ENTRY: u16 = 102;
    pub const GET_COUNTER_ENTRY: u16 = 103;
    pub const DELETE_COUNTER_CACHE: u16 = 105;
    pub const GET_COUNTER_ENTRIES: u16 = 106;
    pub const GET_COUNTER_STATS: u16 = 109;
    pub const REMOVE_COUNTER_ENTRY: u16 = 110;
    pub const INCREMENT_COUNTER_ENTRY: u16 = 111;
    pub const DECREMENT_COUNTER_ENTRY: u16 = 112;
    pub const SET_COUNTER_ENTRY: u16 = 113;
    pub const CANCEL_COUNTER_ITEM_REMOVAL: u16 = 114;
    pub const GET_COUNTER_HASH: u16 = 115;
}

// ------------------------------------------------------------------ public types

/// A single cache's stats, as streamed in a `GatewayStats` frame.
#[derive(Debug, Clone)]
pub struct GatewayStat {
    pub cache_id: String,
    pub added_count: i64,
    pub removed_count: i64,
    pub cleared_count: i64,
    pub size: i64,
}

/// A single pending TTL removal timer, as streamed in a `GatewayTimers` frame. `timer_type` is
/// `"CACHE"` or `"COUNTER"`; `deadline` is the epoch time (millis) at which removal is scheduled.
#[derive(Debug, Clone)]
pub struct GatewayTimer {
    pub timer_type: String,
    pub cache_id: String,
    pub key: String,
    pub deadline: i64,
}

type CacheListener = Arc<dyn Fn(CacheUpdateEvent) + Send + Sync>;
type CounterListener = Arc<dyn Fn(CounterUpdateEvent) + Send + Sync>;

/// A decoded command response (status + optional entry fields).
#[derive(Debug, Clone)]
struct CommandResponse {
    status: String,
    cache_id: String,
    key: String,
    value: String,
}

/// Outcome delivered to a waiting single-response command.
type CmdOutcome = Result<CommandResponse, String>;

struct EntriesReq {
    sender: Sender<Result<GetCacheResponse, String>>,
    items: Vec<CacheItem>,
    cache_id: String,
    status: String,
    /// Content hash of the cache: the running hash on earlier batches, the full hash on the final batch.
    hash: i64,
}

struct CounterEntriesReq {
    sender: Sender<Result<GetCountersResponse, String>>,
    items: Vec<CounterItem>,
    cache_id: String,
    status: String,
    /// Content hash of the counter cache: the running hash on earlier batches, the full hash on the
    /// final batch.
    hash: i64,
}

struct StatsReq {
    sender: Sender<Result<Vec<GatewayStat>, String>>,
    stats: Vec<GatewayStat>,
}

struct TimersReq {
    sender: Sender<Result<Vec<GatewayTimer>, String>>,
    timers: Vec<GatewayTimer>,
}

/// Accumulates per-operation results across the `GatewayBulkResponse` batches for one bulk request.
struct BulkReq {
    sender: Sender<Result<BulkCacheOpsResponse, String>>,
    responses: Vec<CacheOperationResponse>,
}

/// State shared between the polling thread and the client's command methods.
struct Shared {
    pending_cmd: Mutex<HashMap<String, Sender<CmdOutcome>>>,
    pending_entries: Mutex<HashMap<String, EntriesReq>>,
    /// Pending getCounterItems requests, accumulating across `GatewayEntries` batches (counter caches
    /// stream their entries through the same frame as regular caches).
    pending_counter_entries: Mutex<HashMap<String, CounterEntriesReq>>,
    /// Pending getCacheHash requests, completed by a single `GatewayHash` frame.
    pending_hash: Mutex<HashMap<String, Sender<Result<GetCacheHashResponse, String>>>>,
    pending_stats: Mutex<HashMap<String, StatsReq>>,
    /// Pending getTimers requests, accumulating across `GatewayTimers` batches.
    pending_timers: Mutex<HashMap<String, TimersReq>>,
    /// Pending bulk requests, accumulating across `GatewayBulkResponse` batches.
    pending_bulk: Mutex<HashMap<String, BulkReq>>,
    /// Pending subscribe barriers, completed by a `GatewaySubscribeAck`.
    pending_sub_ack: Mutex<HashMap<String, Sender<()>>>,
    cache_listeners: Mutex<HashMap<String, Vec<CacheListener>>>,
    counter_listeners: Mutex<HashMap<String, Vec<CounterListener>>>,
    /// Active subscriptions with their parameters, retained so they can be replayed after a reconnect.
    subscriptions: Mutex<Vec<GatewaySubRegistration>>,
    /// Set true once the response subscription has delivered any frame.
    received_any: AtomicBool,
}

impl Shared {
    fn new() -> Self {
        Shared {
            pending_cmd: Mutex::new(HashMap::new()),
            pending_entries: Mutex::new(HashMap::new()),
            pending_counter_entries: Mutex::new(HashMap::new()),
            pending_hash: Mutex::new(HashMap::new()),
            pending_stats: Mutex::new(HashMap::new()),
            pending_timers: Mutex::new(HashMap::new()),
            pending_bulk: Mutex::new(HashMap::new()),
            pending_sub_ack: Mutex::new(HashMap::new()),
            cache_listeners: Mutex::new(HashMap::new()),
            counter_listeners: Mutex::new(HashMap::new()),
            subscriptions: Mutex::new(Vec::new()),
            received_any: AtomicBool::new(false),
        }
    }

    /// Fail every in-flight request with `msg`. Called when the connection drops so callers get a
    /// prompt error instead of waiting out their per-request timeout.
    fn fail_all(&self, msg: &str) {
        for (_, tx) in self.pending_cmd.lock().unwrap().drain() {
            let _ = tx.send(Err(msg.to_string()));
        }
        for (_, req) in self.pending_entries.lock().unwrap().drain() {
            let _ = req.sender.send(Err(msg.to_string()));
        }
        for (_, req) in self.pending_counter_entries.lock().unwrap().drain() {
            let _ = req.sender.send(Err(msg.to_string()));
        }
        for (_, tx) in self.pending_hash.lock().unwrap().drain() {
            let _ = tx.send(Err(msg.to_string()));
        }
        for (_, req) in self.pending_stats.lock().unwrap().drain() {
            let _ = req.sender.send(Err(msg.to_string()));
        }
        for (_, req) in self.pending_timers.lock().unwrap().drain() {
            let _ = req.sender.send(Err(msg.to_string()));
        }
        for (_, req) in self.pending_bulk.lock().unwrap().drain() {
            let _ = req.sender.send(Err(msg.to_string()));
        }
        self.pending_sub_ack.lock().unwrap().clear();
    }

    /// Report a connection change to every active subscription.
    fn notify_state(&self, state: ConnectionState) {
        // Collected first so that no lock is held while calling out.
        let handlers: Vec<StateHandler> =
            self.subscriptions.lock().unwrap().iter().map(|reg| reg.on_state.clone()).collect();
        for handler in handlers {
            handler(state);
        }
    }

    /// Whether an update is part of a hydration snapshot. Those are stamped with the id of the
    /// subscription that asked for them, and live updates with the id of the command that caused them.
    fn is_snapshot(&self, counters: bool, cache_id: &str, correlation_id: &str) -> bool {
        self.subscriptions.lock().unwrap().iter().any(|reg| {
            reg.counters == counters && reg.correlation_id == correlation_id && reg.cache_id == cache_id
        })
    }
}

/// An active subscription's parameters, retained so it can be replayed after a reconnect.
struct GatewaySubRegistration {
    correlation_id: String,
    cache_id: String,
    counters: bool,
    hydrate: bool,
    mode: subscription_mode::SubscriptionMode,
    key: String,
    on_state: StateHandler,
}

/// The poll thread's view of the connection, driving reconnection.
enum ConnState {
    /// Before the first full connection (startup).
    AwaitingInitial,
    /// Request publication and response subscription both connected.
    Connected,
    /// Connection lost; rebuilding the publication/subscription, even if the old ones recover. A gateway
    /// that did not notice the loss still has the old session's subscriptions, so subscribing again on it
    /// would deliver every update twice.
    Lost,
    /// Publication/subscription rebuilt; awaiting the response channel to re-form.
    Rebuilt,
}

/// A handle to an active gateway subscription. Dropping it unsubscribes.
pub struct GatewaySubscription {
    cache_id: String,
    counters: bool,
    publication: Arc<Mutex<AeronPublication>>,
    shared: Arc<Shared>,
}

impl Drop for GatewaySubscription {
    fn drop(&mut self) {
        // Remove local listeners.
        if self.counters {
            self.shared.counter_listeners.lock().unwrap().remove(&self.cache_id);
        } else {
            self.shared.cache_listeners.lock().unwrap().remove(&self.cache_id);
        }
        // Drop the replay registration so it is not re-sent on a future reconnect.
        self.shared.subscriptions.lock().unwrap()
            .retain(|r| !(r.cache_id == self.cache_id && r.counters == self.counters));
        // Best-effort unsubscribe to the gateway.
        let frame = encode_unsubscribe(&new_correlation_id(), &self.cache_id, self.counters);
        let _ = offer_frame(&self.publication, &frame, DEFAULT_REQUEST_TIMEOUT);
    }
}

/// High-level client for the Aeron Cache gateway over the Aeron transport.
pub struct AeronGatewayClient {
    publication: Arc<Mutex<AeronPublication>>,
    shared: Arc<Shared>,
    request_timeout: Duration,
    running: Arc<AtomicBool>,
    // The supervisor thread owns the Aeron client, the response subscription, and all Aeron I/O
    // (`Aeron` is !Send, so it is created on and never leaves this thread). It polls responses, checks
    // connection health, and rebuilds/replays on a drop.
    supervisor_thread: Option<JoinHandle<()>>,
}

impl AeronGatewayClient {
    /// Connect to a gateway on `host` over UDP (the default media) using the default ports and stream
    /// ids, using the Aeron media driver at `aeron_dir`.
    pub fn connect(aeron_dir: &str, host: &str) -> Result<Self, Box<dyn Error>> {
        Self::connect_with(
            aeron_dir,
            &format!("{host}:{DEFAULT_REQUEST_PORT}"),
            DEFAULT_REQUEST_STREAM_ID,
            &format!("{host}:{DEFAULT_RESPONSE_CONTROL_PORT}"),
            DEFAULT_RESPONSE_STREAM_ID,
        )
    }

    /// Connect over UDP with fully explicit endpoints and stream ids.
    pub fn connect_with(
        aeron_dir: &str,
        request_endpoint: &str,
        request_stream_id: i32,
        response_control: &str,
        response_stream_id: i32,
    ) -> Result<Self, Box<dyn Error>> {
        Self::connect_with_media(
            aeron_dir,
            TransportMedia::Udp,
            Some(request_endpoint),
            request_stream_id,
            Some(response_control),
            response_stream_id,
        )
    }

    /// Connect over IPC using the default stream ids. `aeron_dir` must be the *same* media driver
    /// directory the gateway server is using (same host, same `aeron.dir`/`AERON_DIR`) — IPC requires
    /// client and server to be co-located on one driver and does not cross hosts.
    pub fn connect_ipc(aeron_dir: &str) -> Result<Self, Box<dyn Error>> {
        Self::connect_ipc_with(aeron_dir, DEFAULT_REQUEST_STREAM_ID, DEFAULT_RESPONSE_STREAM_ID)
    }

    /// Connect over IPC with explicit stream ids. See [`Self::connect_ipc`] for the co-location
    /// requirement.
    pub fn connect_ipc_with(
        aeron_dir: &str,
        request_stream_id: i32,
        response_stream_id: i32,
    ) -> Result<Self, Box<dyn Error>> {
        Self::connect_with_media(aeron_dir, TransportMedia::Ipc, None, request_stream_id, None, response_stream_id)
    }

    /// Connect with an explicit transport `media` and fully explicit stream ids. For
    /// [`TransportMedia::Ipc`], `request_endpoint`/`response_control` are ignored (pass `None`).
    pub fn connect_with_media(
        aeron_dir: &str,
        media: TransportMedia,
        request_endpoint: Option<&str>,
        request_stream_id: i32,
        response_control: Option<&str>,
        response_stream_id: i32,
    ) -> Result<Self, Box<dyn Error>> {
        let shared = Arc::new(Shared::new());
        let running = Arc::new(AtomicBool::new(true));

        // `Aeron` is !Send, so the Aeron client, the response subscription, and every Aeron operation
        // (including rebuilds) live entirely on a single supervisor thread. It creates the connection,
        // hands the shared request publication back here, then polls responses and supervises the link.
        let aeron_dir = aeron_dir.to_string();
        let request_endpoint = request_endpoint.map(str::to_string);
        let response_control = response_control.map(str::to_string);
        let (init_tx, init_rx) = channel::<Result<Arc<Mutex<AeronPublication>>, String>>();

        let supervisor_thread = {
            let shared = shared.clone();
            let running = running.clone();
            std::thread::spawn(move || {
                let setup = (|| -> Result<(AeronContext, Aeron, AeronSubscription, AeronPublication), Box<dyn Error>> {
                    let ctx = AeronContext::new()?;
                    ctx.set_dir(&cformat!("{aeron_dir}"))?;
                    let aeron = Aeron::new(&ctx)?;
                    aeron.start()?;
                    let (subscription, publication) = build_connection(
                        &aeron, media, request_endpoint.as_deref(), request_stream_id,
                        response_control.as_deref(), response_stream_id)?;
                    Ok((ctx, aeron, subscription, publication))
                })();

                let (_ctx, aeron, subscription, publication) = match setup {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = init_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                let publication = Arc::new(Mutex::new(publication));
                if init_tx.send(Ok(publication.clone())).is_err() {
                    return; // caller gave up waiting
                }

                supervise(&aeron, media, request_endpoint.as_deref(), request_stream_id,
                    response_control.as_deref(), response_stream_id, subscription, publication, shared, running);
            })
        };

        let publication = match init_rx.recv() {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => return Err("gateway supervisor thread exited before connecting".into()),
        };

        Ok(AeronGatewayClient {
            publication,
            shared,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            running,
            supervisor_thread: Some(supervisor_thread),
        })
    }

    /// Override the per-request timeout (default [`DEFAULT_REQUEST_TIMEOUT`], 5s). Useful for
    /// operations that do heavy work on a slow/cold cluster — e.g. large bulk requests in integration
    /// tests. Mirrors the configurable timeout on the bidi client.
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// Block until both the request publication and response subscription are connected, or the timeout
    /// elapses. The gateway creates each client's response publication lazily on the first request it
    /// receives, so this sends harmless `getStats` warmup probes until a response has been observed.
    pub fn await_connected(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            {
                let pub_connected = self.publication.lock().unwrap().is_connected();
                if pub_connected && self.shared.received_any.load(Ordering::Acquire) {
                    return true;
                }
            }
            let frame = encode_command(msg::GET_CACHE_STATS, 0, 0, "connection-warmup", "", "", "");
            let _ = offer_frame(&self.publication, &frame, Duration::from_millis(250));
            std::thread::sleep(Duration::from_millis(250));
        }
        self.publication.lock().unwrap().is_connected() && self.shared.received_any.load(Ordering::Acquire)
    }

    // ------------------------------------------------------------------ cache ops

    pub fn create_cache(&self, cache_id: &str) -> Result<CreateResponse, Box<dyn Error>> {
        let r = self.command(msg::CREATE_CACHE, 0, 0, cache_id, "", "")?;
        Ok(create_response(&r))
    }

    pub fn put_item(&self, cache_id: &str, key: &str, value: &str) -> Result<PutItemResponse, Box<dyn Error>> {
        self.put_timed_item(cache_id, key, value, 0)
    }

    pub fn put_timed_item(&self, cache_id: &str, key: &str, value: &str, ttl: i64) -> Result<PutItemResponse, Box<dyn Error>> {
        let r = self.command(msg::ADD_CACHE_ENTRY, ttl, 0, cache_id, key, value)?;
        Ok(put_item_response(&r))
    }

    pub fn get_item(&self, cache_id: &str, key: &str) -> Result<GetItemResponse, Box<dyn Error>> {
        let r = self.command(msg::GET_CACHE_ENTRY, 0, 0, cache_id, key, "")?;
        Ok(get_item_response(&r))
    }

    pub fn delete_item(&self, cache_id: &str, key: &str) -> Result<DeleteItemResponse, Box<dyn Error>> {
        let r = self.command(msg::REMOVE_CACHE_ENTRY, 0, 0, cache_id, key, "")?;
        Ok(delete_item_response(&r))
    }

    /// Deep-merge `value` into an existing item (PATCH).
    pub fn patch_item(&self, cache_id: &str, key: &str, value: &str) -> Result<crate::PatchItemResponse, Box<dyn Error>> {
        let r = self.command(msg::PATCH_CACHE_ENTRY, 0, 0, cache_id, key, value)?;
        Ok(crate::PatchItemResponse { cache_id: r.cache_id, key: r.key, operation_status: r.status })
    }

    /// Cancel a scheduled TTL removal of an item.
    pub fn cancel_item_removal(&self, cache_id: &str, key: &str) -> Result<crate::CancelItemRemovalResponse, Box<dyn Error>> {
        let r = self.command(msg::CANCEL_CACHE_ITEM_REMOVAL, 0, 0, cache_id, key, "")?;
        Ok(crate::CancelItemRemovalResponse { cache_id: r.cache_id, key: r.key, operation_status: r.status })
    }

    pub fn delete_cache(&self, cache_id: &str) -> Result<DeleteCacheResponse, Box<dyn Error>> {
        let r = self.command(msg::DELETE_CACHE, 0, 0, cache_id, "", "")?;
        Ok(delete_cache_response(&r))
    }

    pub fn clear_cache(&self, cache_id: &str) -> Result<crate::ClearCacheResponse, Box<dyn Error>> {
        let r = self.command(msg::CLEAR_CACHE, 0, 0, cache_id, "", "")?;
        Ok(crate::ClearCacheResponse { cache_id: r.cache_id, operation_status: r.status })
    }

    /// Full snapshot of a cache's entries (streamed as one or more batches).
    pub fn get_cache_items(&self, cache_id: &str) -> Result<GetCacheResponse, Box<dyn Error>> {
        let cid = new_correlation_id();
        let (tx, rx) = channel();
        self.shared.pending_entries.lock().unwrap().insert(
            cid.clone(),
            EntriesReq { sender: tx, items: Vec::new(), cache_id: String::new(), status: String::new(), hash: 0 },
        );
        let frame = encode_command(msg::GET_CACHE_ENTRIES, 0, 0, &cid, cache_id, "", "");
        offer_frame(&self.publication, &frame, self.request_timeout)?;
        match rx.recv_timeout(self.request_timeout) {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(e)) => { self.shared.pending_entries.lock().unwrap().remove(&cid); Err(e.into()) }
            Err(_) => { self.shared.pending_entries.lock().unwrap().remove(&cid); Err("gateway request timed out".into()) }
        }
    }

    /// Full snapshot of a counter cache's entries (streamed as one or more batches, mirroring the HTTP
    /// `get_counter_items` endpoint and the bidi counter-entries frame).
    pub fn get_counter_items(&self, cache_id: &str) -> Result<GetCountersResponse, Box<dyn Error>> {
        let cid = new_correlation_id();
        let (tx, rx) = channel();
        self.shared.pending_counter_entries.lock().unwrap().insert(
            cid.clone(),
            CounterEntriesReq { sender: tx, items: Vec::new(), cache_id: String::new(), status: String::new(), hash: 0 },
        );
        let frame = encode_command(msg::GET_COUNTER_ENTRIES, 0, 0, &cid, cache_id, "", "");
        offer_frame(&self.publication, &frame, self.request_timeout)?;
        match rx.recv_timeout(self.request_timeout) {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(e)) => { self.shared.pending_counter_entries.lock().unwrap().remove(&cid); Err(e.into()) }
            Err(_) => { self.shared.pending_counter_entries.lock().unwrap().remove(&cid); Err("gateway request timed out".into()) }
        }
    }

    /// Content hash of a cache. The gateway replies with a single `GatewayHash` frame carrying the
    /// cache's content hash, recomputed only when stale (mirrors the HTTP `get_cache_hash` endpoint
    /// and the bidi hash frame).
    pub fn get_cache_hash(&self, cache_id: &str) -> Result<GetCacheHashResponse, Box<dyn Error>> {
        self.cache_hash(msg::GET_CACHE_HASH, cache_id)
    }

    /// Content hash of a counter cache (mirrors the HTTP `get_counter_cache_hash` endpoint and the
    /// bidi hash frame).
    pub fn get_counter_cache_hash(&self, cache_id: &str) -> Result<GetCacheHashResponse, Box<dyn Error>> {
        self.cache_hash(msg::GET_COUNTER_HASH, cache_id)
    }

    fn cache_hash(&self, op: u16, cache_id: &str) -> Result<GetCacheHashResponse, Box<dyn Error>> {
        let cid = new_correlation_id();
        let (tx, rx) = channel();
        self.shared.pending_hash.lock().unwrap().insert(cid.clone(), tx);
        let frame = encode_command(op, 0, 0, &cid, cache_id, "", "");
        offer_frame(&self.publication, &frame, self.request_timeout)?;
        match rx.recv_timeout(self.request_timeout) {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(e)) => { self.shared.pending_hash.lock().unwrap().remove(&cid); Err(e.into()) }
            Err(_) => { self.shared.pending_hash.lock().unwrap().remove(&cid); Err("gateway request timed out".into()) }
        }
    }

    /// Stats for all caches.
    pub fn get_stats(&self) -> Result<Vec<GatewayStat>, Box<dyn Error>> {
        self.stats(msg::GET_CACHE_STATS)
    }

    /// Stats for all counter caches.
    pub fn get_counter_stats(&self) -> Result<Vec<GatewayStat>, Box<dyn Error>> {
        self.stats(msg::GET_COUNTER_STATS)
    }

    fn stats(&self, op: u16) -> Result<Vec<GatewayStat>, Box<dyn Error>> {
        let cid = new_correlation_id();
        let (tx, rx) = channel();
        self.shared.pending_stats.lock().unwrap().insert(cid.clone(), StatsReq { sender: tx, stats: Vec::new() });
        let frame = encode_command(op, 0, 0, &cid, "", "", "");
        offer_frame(&self.publication, &frame, self.request_timeout)?;
        match rx.recv_timeout(self.request_timeout) {
            Ok(Ok(stats)) => Ok(stats),
            Ok(Err(e)) => { self.shared.pending_stats.lock().unwrap().remove(&cid); Err(e.into()) }
            Err(_) => { self.shared.pending_stats.lock().unwrap().remove(&cid); Err("gateway request timed out".into()) }
        }
    }

    /// List all caches. The gateway transport has no dedicated list op; the cache set is derived
    /// from the `GET_CACHE_STATS` response, exactly as the HTTP `get_caches` endpoint keeps its list
    /// current. Each [`CacheDetails`] carries the cache id and its current item count (size).
    pub fn get_caches(&self) -> Result<Vec<CacheDetails>, Box<dyn Error>> {
        Ok(self
            .get_stats()?
            .into_iter()
            .map(|s| CacheDetails { cache_id: s.cache_id, item_count: s.size })
            .collect())
    }

    /// List all counter caches, derived from the `GET_COUNTER_STATS` response (the gateway
    /// counterpart of the HTTP `get_counter_caches` endpoint). Each [`CacheDetails`] carries the
    /// counter cache id and its current size.
    pub fn get_counter_caches(&self) -> Result<Vec<CacheDetails>, Box<dyn Error>> {
        Ok(self
            .get_counter_stats()?
            .into_iter()
            .map(|s| CacheDetails { cache_id: s.cache_id, item_count: s.size })
            .collect())
    }

    /// All pending TTL removal timers across both caches and counter caches. Results are streamed as
    /// one or more `GatewayTimers` batches, accumulated until the end-of-batch frame; each timer is
    /// tagged `CACHE` or `COUNTER`.
    pub fn get_timers(&self) -> Result<Vec<GatewayTimer>, Box<dyn Error>> {
        let cid = new_correlation_id();
        let (tx, rx) = channel();
        self.shared.pending_timers.lock().unwrap().insert(cid.clone(), TimersReq { sender: tx, timers: Vec::new() });
        let frame = encode_command(msg::GET_TIMERS, 0, 0, &cid, "", "", "");
        offer_frame(&self.publication, &frame, self.request_timeout)?;
        match rx.recv_timeout(self.request_timeout) {
            Ok(Ok(timers)) => Ok(timers),
            Ok(Err(e)) => { self.shared.pending_timers.lock().unwrap().remove(&cid); Err(e.into()) }
            Err(_) => { self.shared.pending_timers.lock().unwrap().remove(&cid); Err("gateway request timed out".into()) }
        }
    }

    /// Execute a batch of cache operations in a single round-trip, mirroring the HTTP client's
    /// [`crate::AeronCacheClient::bulk_ops`]. The whole batch is correlated by the request's
    /// `request_id` (a fresh id is minted if it is empty); the gateway replies with one reassembled
    /// `GatewayBulkResponse` carrying every per-operation result.
    pub fn bulk_ops(&self, req: &BulkCacheOpsRequest) -> Result<BulkCacheOpsResponse, Box<dyn Error>> {
        let cid = if req.request_id.is_empty() { new_correlation_id() } else { req.request_id.clone() };
        let (tx, rx) = channel();
        self.shared.pending_bulk.lock().unwrap().insert(cid.clone(), BulkReq { sender: tx, responses: Vec::new() });
        let frame = encode_bulk_request(&cid, req);
        if let Err(e) = offer_frame(&self.publication, &frame, self.request_timeout) {
            self.shared.pending_bulk.lock().unwrap().remove(&cid);
            return Err(e);
        }
        match rx.recv_timeout(self.request_timeout) {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(msg)) => { self.shared.pending_bulk.lock().unwrap().remove(&cid); Err(msg.into()) }
            Err(_) => { self.shared.pending_bulk.lock().unwrap().remove(&cid); Err("gateway request timed out".into()) }
        }
    }

    // ------------------------------------------------------------------ counter ops

    pub fn create_counter_cache(&self, cache_id: &str) -> Result<CreateResponse, Box<dyn Error>> {
        let r = self.command(msg::CREATE_COUNTER_CACHE, 0, 0, cache_id, "", "")?;
        Ok(create_response(&r))
    }

    pub fn put_counter(&self, cache_id: &str, key: &str, value: i64) -> Result<PutItemResponse, Box<dyn Error>> {
        let r = self.command(msg::ADD_COUNTER_ENTRY, 0, value, cache_id, key, "")?;
        Ok(put_item_response(&r))
    }

    pub fn put_timed_counter(&self, cache_id: &str, key: &str, value: i64, ttl: i64) -> Result<PutItemResponse, Box<dyn Error>> {
        let r = self.command(msg::ADD_COUNTER_ENTRY, ttl, value, cache_id, key, "")?;
        Ok(put_item_response(&r))
    }

    pub fn get_counter(&self, cache_id: &str, key: &str) -> Result<CounterResponse, Box<dyn Error>> {
        let r = self.command(msg::GET_COUNTER_ENTRY, 0, 0, cache_id, key, "")?;
        Ok(counter_response(&r))
    }

    pub fn delete_counter(&self, cache_id: &str, key: &str) -> Result<DeleteItemResponse, Box<dyn Error>> {
        let r = self.command(msg::REMOVE_COUNTER_ENTRY, 0, 0, cache_id, key, "")?;
        Ok(delete_item_response(&r))
    }

    /// Cancel a scheduled TTL removal of a counter.
    pub fn cancel_counter_item_removal(&self, cache_id: &str, key: &str) -> Result<crate::CancelItemRemovalResponse, Box<dyn Error>> {
        let r = self.command(msg::CANCEL_COUNTER_ITEM_REMOVAL, 0, 0, cache_id, key, "")?;
        Ok(crate::CancelItemRemovalResponse { cache_id: r.cache_id, key: r.key, operation_status: r.status })
    }

    pub fn delete_counter_cache(&self, cache_id: &str) -> Result<DeleteCacheResponse, Box<dyn Error>> {
        let r = self.command(msg::DELETE_COUNTER_CACHE, 0, 0, cache_id, "", "")?;
        Ok(delete_cache_response(&r))
    }

    pub fn increment_counter(&self, cache_id: &str, key: &str, amount: i64) -> Result<CounterResponse, Box<dyn Error>> {
        let r = self.command(msg::INCREMENT_COUNTER_ENTRY, 0, amount, cache_id, key, "")?;
        Ok(counter_response(&r))
    }

    pub fn decrement_counter(&self, cache_id: &str, key: &str, amount: i64) -> Result<CounterResponse, Box<dyn Error>> {
        let r = self.command(msg::DECREMENT_COUNTER_ENTRY, 0, amount, cache_id, key, "")?;
        Ok(counter_response(&r))
    }

    pub fn set_counter(&self, cache_id: &str, key: &str, value: i64) -> Result<CounterResponse, Box<dyn Error>> {
        let r = self.command(msg::SET_COUNTER_ENTRY, 0, value, cache_id, key, "")?;
        Ok(counter_response(&r))
    }

    // ------------------------------------------------------------------ subscriptions

    /// Subscribe to streaming updates for a cache. `listener` is invoked on the polling thread.
    pub fn subscribe<F>(&self, cache_id: &str, listener: F) -> Result<GatewaySubscription, Box<dyn Error>>
    where
        F: Fn(CacheUpdateEvent) + Send + Sync + 'static,
    {
        self.subscribe_ext(cache_id, false, listener)
    }

    pub fn subscribe_ext<F>(&self, cache_id: &str, hydrate: bool, listener: F) -> Result<GatewaySubscription, Box<dyn Error>>
    where
        F: Fn(CacheUpdateEvent) + Send + Sync + 'static,
    {
        self.subscribe_with(cache_id, hydrate, None, None, listener)
    }

    /// Subscribe to streaming updates for a cache with an optional subscription `mode` and key filter.
    ///
    /// `mode` is `"full"` (default; streams full values as `ADD_ITEM`) or `"patch"` (streams only
    /// changed fields as `PATCH_ITEM`); any other/`None` value maps to `FULL`. `key`, when set,
    /// restricts the subscription to that key. After sending the subscribe frame, this waits
    /// best-effort up to the request timeout for the gateway's `GatewaySubscribeAck`, then proceeds
    /// regardless (older gateways that do not ack still work).
    pub fn subscribe_with<F>(&self, cache_id: &str, hydrate: bool, mode: Option<&str>, key: Option<&str>, listener: F) -> Result<GatewaySubscription, Box<dyn Error>>
    where
        F: Fn(CacheUpdateEvent) + Send + Sync + 'static,
    {
        self.subscribe_observed(cache_id, hydrate, mode, key, listener, Arc::new(|_| {}))
    }

    /// As [`Self::subscribe_with`], also reporting connection changes to `on_state` so the caller can tell when
    /// updates may have been missed (see [`ConnectionState`]).
    pub fn subscribe_observed<F>(&self, cache_id: &str, hydrate: bool, mode: Option<&str>, key: Option<&str>, listener: F, on_state: StateHandler) -> Result<GatewaySubscription, Box<dyn Error>>
    where
        F: Fn(CacheUpdateEvent) + Send + Sync + 'static,
    {
        on_state(ConnectionState::Connected);
        self.shared.cache_listeners.lock().unwrap()
            .entry(cache_id.to_string()).or_default().push(Arc::new(listener));
        let cid = new_correlation_id();
        let resolved_mode = map_mode(mode);
        self.shared.subscriptions.lock().unwrap().push(GatewaySubRegistration {
            correlation_id: cid.clone(),
            cache_id: cache_id.to_string(),
            counters: false,
            hydrate,
            mode: resolved_mode,
            key: key.unwrap_or("").to_string(),
            on_state,
        });
        self.send_subscribe(&cid, cache_id, hydrate, false, resolved_mode, key.unwrap_or(""))?;
        Ok(GatewaySubscription {
            cache_id: cache_id.to_string(),
            counters: false,
            publication: self.publication.clone(),
            shared: self.shared.clone(),
        })
    }

    /// Subscribe to streaming updates for a counter cache.
    pub fn subscribe_counter<F>(&self, cache_id: &str, listener: F) -> Result<GatewaySubscription, Box<dyn Error>>
    where
        F: Fn(CounterUpdateEvent) + Send + Sync + 'static,
    {
        self.subscribe_counter_ext(cache_id, false, listener)
    }

    pub fn subscribe_counter_ext<F>(&self, cache_id: &str, hydrate: bool, listener: F) -> Result<GatewaySubscription, Box<dyn Error>>
    where
        F: Fn(CounterUpdateEvent) + Send + Sync + 'static,
    {
        self.subscribe_counter_observed(cache_id, hydrate, listener, Arc::new(|_| {}))
    }

    /// As [`Self::subscribe_counter_ext`], also reporting connection changes to `on_state` so the caller can tell when
    /// updates may have been missed (see [`ConnectionState`]).
    pub fn subscribe_counter_observed<F>(&self, cache_id: &str, hydrate: bool, listener: F, on_state: StateHandler) -> Result<GatewaySubscription, Box<dyn Error>>
    where
        F: Fn(CounterUpdateEvent) + Send + Sync + 'static,
    {
        on_state(ConnectionState::Connected);
        self.shared.counter_listeners.lock().unwrap()
            .entry(cache_id.to_string()).or_default().push(Arc::new(listener));
        // Patch mode is cache-only; counter caches always subscribe in FULL mode with no key filter.
        let cid = new_correlation_id();
        self.shared.subscriptions.lock().unwrap().push(GatewaySubRegistration {
            correlation_id: cid.clone(),
            cache_id: cache_id.to_string(),
            counters: true,
            hydrate,
            mode: subscription_mode::SubscriptionMode::FULL,
            key: String::new(),
            on_state,
        });
        self.send_subscribe(&cid, cache_id, hydrate, true, subscription_mode::SubscriptionMode::FULL, "")?;
        Ok(GatewaySubscription {
            cache_id: cache_id.to_string(),
            counters: true,
            publication: self.publication.clone(),
            shared: self.shared.clone(),
        })
    }

    // ------------------------------------------------------------------ internals

    /// Send a subscribe frame and wait best-effort for its ack (see [`Self::subscribe_with`]).
    fn send_subscribe(&self, cid: &str, cache_id: &str, hydrate: bool, counters: bool,
                      mode: subscription_mode::SubscriptionMode, key: &str) -> Result<(), Box<dyn Error>> {
        let (tx, rx) = channel();
        self.shared.pending_sub_ack.lock().unwrap().insert(cid.to_string(), tx);
        let frame = encode_subscribe(cid, cache_id, hydrate, counters, mode, key);
        if let Err(e) = offer_frame(&self.publication, &frame, self.request_timeout) {
            self.shared.pending_sub_ack.lock().unwrap().remove(cid);
            return Err(e);
        }
        // Best-effort barrier: proceed regardless of whether the ack arrives in time.
        let _ = rx.recv_timeout(self.request_timeout);
        self.shared.pending_sub_ack.lock().unwrap().remove(cid);
        Ok(())
    }

    fn command(&self, msg_type: u16, ttl: i64, counter_value: i64, cache_id: &str, key: &str, value: &str)
        -> Result<CommandResponse, Box<dyn Error>>
    {
        let cid = new_correlation_id();
        let (tx, rx) = channel();
        self.shared.pending_cmd.lock().unwrap().insert(cid.clone(), tx);
        let frame = encode_command(msg_type, ttl, counter_value, &cid, cache_id, key, value);
        if let Err(e) = offer_frame(&self.publication, &frame, self.request_timeout) {
            self.shared.pending_cmd.lock().unwrap().remove(&cid);
            return Err(e);
        }
        match rx.recv_timeout(self.request_timeout) {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(msg)) => Err(msg.into()),
            Err(_) => {
                self.shared.pending_cmd.lock().unwrap().remove(&cid);
                Err("gateway request timed out".into())
            }
        }
    }
}

impl Drop for AeronGatewayClient {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(handle) = self.supervisor_thread.take() {
            let _ = handle.join();
        }
    }
}

// ------------------------------------------------------------------ encoding

fn new_correlation_id() -> String {
    // A lightweight unique id (no uuid dependency): time + counter.
    use std::sync::atomic::AtomicU64;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}-{n:x}")
}

fn encode_command(msg_type: u16, ttl: i64, counter_value: i64, correlation_id: &str, cache_id: &str, key: &str, value: &str) -> Vec<u8> {
    let cap = message_header_codec::ENCODED_LENGTH + 32 + correlation_id.len() + cache_id.len() + key.len() + value.len() + 16;
    let mut buf = vec![0u8; cap];
    let len;
    {
        let mut enc = gateway_command_codec::encoder::GatewayCommandEncoder::default()
            .wrap(WriteBuf::new(&mut buf), message_header_codec::ENCODED_LENGTH);
        enc = enc.header(0).parent().unwrap();
        enc.msg_type(msg_type);
        enc.ttl(ttl);
        enc.counter_value(counter_value);
        enc.correlation_id(correlation_id);
        enc.cache_id(cache_id);
        enc.key(key);
        enc.value(value);
        len = message_header_codec::ENCODED_LENGTH + enc.encoded_length();
    }
    buf.truncate(len);
    buf
}

fn encode_subscribe(correlation_id: &str, cache_id: &str, send_snapshot: bool, counters: bool,
                    mode: subscription_mode::SubscriptionMode, key: &str) -> Vec<u8> {
    let cap = message_header_codec::ENCODED_LENGTH + 64 + correlation_id.len() + cache_id.len() + key.len();
    let mut buf = vec![0u8; cap];
    let len;
    {
        use gateway_subscribe_codec::encoder::{CacheIdsEncoder, GatewaySubscribeEncoder};
        let mut enc = GatewaySubscribeEncoder::default()
            .wrap(WriteBuf::new(&mut buf), message_header_codec::ENCODED_LENGTH);
        enc = enc.header(0).parent().unwrap();
        enc.send_snapshot(map_bool(send_snapshot));
        enc.counters(map_bool(counters));
        let mut group = enc.cache_ids_encoder(1, CacheIdsEncoder::default());
        group.advance().unwrap();
        group.mode(mode);
        group.cache_id(cache_id);
        group.key(key);
        let mut enc = group.parent().unwrap();
        enc.correlation_id(correlation_id);
        len = message_header_codec::ENCODED_LENGTH + enc.encoded_length();
    }
    buf.truncate(len);
    buf
}

/// Encode a `GatewayBulkRequest` frame from an HTTP-model bulk request.
fn encode_bulk_request(correlation_id: &str, req: &BulkCacheOpsRequest) -> Vec<u8> {
    let mut cap = message_header_codec::ENCODED_LENGTH + 8 + correlation_id.len() + 16;
    for op in &req.operations {
        cap += 17 + 16
            + op.request_id.len() + op.cache_id.len()
            + op.key.as_deref().unwrap_or("").len()
            + op.value.as_deref().unwrap_or("").len();
    }
    let mut buf = vec![0u8; cap];
    let len;
    {
        use gateway_bulk_request_codec::encoder::{GatewayBulkRequestEncoder, OperationsEncoder};
        let mut enc = GatewayBulkRequestEncoder::default()
            .wrap(WriteBuf::new(&mut buf), message_header_codec::ENCODED_LENGTH);
        enc = enc.header(0).parent().unwrap();
        let mut group = enc.operations_encoder(req.operations.len() as u16, OperationsEncoder::default());
        for op in &req.operations {
            group.advance().unwrap();
            group.operation_type(map_bulk_op(&op.operation_type));
            group.ttl(op.ttl.unwrap_or(0));
            group.counter_value(op.counter_value.unwrap_or(0));
            group.request_id(&op.request_id);
            group.cache_id(&op.cache_id);
            group.key(op.key.as_deref().unwrap_or(""));
            group.value(op.value.as_deref().unwrap_or(""));
        }
        let mut enc = group.parent().unwrap();
        enc.correlation_id(correlation_id);
        len = message_header_codec::ENCODED_LENGTH + enc.encoded_length();
    }
    buf.truncate(len);
    buf
}

/// Map the HTTP `BulkOperationType` model onto the SBE `bulk_operation_type` enum (by name; the
/// SBE enum has extra variants such as `PATCH_ITEM` that shift the ordinals).
fn map_bulk_op(t: &crate::BulkOperationType) -> bulk_operation_type::BulkOperationType {
    use bulk_operation_type::BulkOperationType as S;
    use crate::BulkOperationType as H;
    match t {
        H::None => S::NONE,
        H::CreateCache => S::CREATE_CACHE,
        H::AddItem => S::ADD_ITEM,
        H::RemoveItem => S::REMOVE_ITEM,
        H::ClearCache => S::CLEAR_CACHE,
        H::GetItem => S::GET_ITEM,
        H::DeleteCache => S::DELETE_CACHE,
        H::PatchItem => S::PATCH_ITEM,
        H::CreateCounterCache => S::CREATE_COUNTER_CACHE,
        H::AddCounter => S::ADD_COUNTER,
        H::RemoveCounter => S::REMOVE_COUNTER,
        H::ClearCounterCache => S::CLEAR_COUNTER_CACHE,
        H::GetCounter => S::GET_COUNTER,
        H::DeleteCounterCache => S::DELETE_COUNTER_CACHE,
        H::IncrementCounter => S::INCREMENT_COUNTER,
        H::DecrementCounter => S::DECREMENT_COUNTER,
        H::SetCounter => S::SET_COUNTER,
        H::CancelItem => S::CANCEL_ITEM,
        H::CancelCounter => S::CANCEL_COUNTER,
    }
}

/// Map an optional subscription mode string onto the SBE enum (`"patch"` → PATCH, else FULL).
fn map_mode(mode: Option<&str>) -> subscription_mode::SubscriptionMode {
    match mode {
        Some(m) if m.eq_ignore_ascii_case("patch") => subscription_mode::SubscriptionMode::PATCH,
        _ => subscription_mode::SubscriptionMode::FULL,
    }
}

fn encode_unsubscribe(correlation_id: &str, cache_id: &str, counters: bool) -> Vec<u8> {
    let cap = message_header_codec::ENCODED_LENGTH + 32 + correlation_id.len() + cache_id.len();
    let mut buf = vec![0u8; cap];
    let len;
    {
        let mut enc = gateway_unsubscribe_codec::encoder::GatewayUnsubscribeEncoder::default()
            .wrap(WriteBuf::new(&mut buf), message_header_codec::ENCODED_LENGTH);
        enc = enc.header(0).parent().unwrap();
        enc.counters(map_bool(counters));
        enc.correlation_id(correlation_id);
        enc.cache_id(cache_id);
        len = message_header_codec::ENCODED_LENGTH + enc.encoded_length();
    }
    buf.truncate(len);
    buf
}

fn map_bool(v: bool) -> boolean_type::BooleanType {
    if v { boolean_type::BooleanType::T } else { boolean_type::BooleanType::F }
}

fn offer_frame(publication: &Arc<Mutex<AeronPublication>>, frame: &[u8], timeout: Duration) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    let pubn = publication.lock().unwrap();
    loop {
        match pubn.offer(frame) {
            Ok(_) => return Ok(()),
            Err(e) if e.is_retryable() && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => return Err(format!("gateway offer failed: {e}").into()),
        }
    }
}

/// Build the response subscription (`control-mode=response`) and the request publication that carries
/// its registration id as the `response-correlation-id`, so the gateway routes responses back without
/// an application-level handshake. Used for both the initial connect and a reconnect rebuild. Must run
/// on the supervisor thread (`Aeron` is !Send).
fn build_connection(
    aeron: &Aeron,
    media: TransportMedia,
    request_endpoint: Option<&str>,
    request_stream_id: i32,
    response_control: Option<&str>,
    response_stream_id: i32,
) -> Result<(AeronSubscription, AeronPublication), Box<dyn Error>> {
    let response_channel = media.response_channel(response_control)?.build(256)?.into_c_string();
    let subscription = aeron
        .async_add_subscription(&response_channel, response_stream_id, Handlers::NONE, Handlers::NONE)?
        .poll_blocking(Duration::from_secs(5))?;
    let registration_id = subscription.get_constants()?.registration_id();
    let request_channel = media
        .request_publication(request_endpoint)?
        .response_correlation_id(registration_id)?
        .build(256)?
        .into_c_string();
    let publication = aeron
        .async_add_publication(&request_channel, request_stream_id)?
        .poll_blocking(Duration::from_secs(5))?;
    Ok((subscription, publication))
}

/// The supervisor loop: polls the response subscription, dispatches decoded frames, and supervises the
/// connection — on a sustained drop it fails in-flight requests, rebuilds the publication/subscription,
/// warms up the response channel, and replays active subscriptions. Runs on the supervisor thread.
#[allow(clippy::too_many_arguments)]
fn supervise(
    aeron: &Aeron,
    media: TransportMedia,
    request_endpoint: Option<&str>,
    request_stream_id: i32,
    response_control: Option<&str>,
    response_stream_id: i32,
    mut subscription: AeronSubscription,
    publication: Arc<Mutex<AeronPublication>>,
    shared: Arc<Shared>,
    running: Arc<AtomicBool>,
) {
    let mut assembler = AeronFragmentClosureAssembler::new().expect("failed to create fragment assembler");
    let mut shared_ctx = shared.clone();
    let mut state = ConnState::AwaitingInitial;
    let mut last_health = Instant::now();
    // Full-jitter backoff gating the outbound reconnect actions (rebuild attempt + warmup probe), so
    // many clients that lost the same gateway at once do not all probe/rebuild on the same tick and
    // re-storm it. The health check itself keeps running every tick, so recovery is still observed
    // promptly once the gateway returns. `next_action_at` is the earliest time the next action may fire.
    let mut backoff = crate::backoff::FullJitterBackoff::new(RECONNECT_BACKOFF_BASE, RECONNECT_BACKOFF_CAP);
    let mut next_action_at = Instant::now();
    while running.load(Ordering::Acquire) {
        let polled = assembler.poll(
            &subscription,
            &mut shared_ctx,
            |shared: &mut Arc<Shared>, buf: &[u8], _hdr| {
                shared.received_any.store(true, Ordering::Release);
                dispatch(buf, shared);
            },
            FRAGMENT_LIMIT,
        );

        if last_health.elapsed() >= CONNECTION_HEALTH_INTERVAL {
            last_health = Instant::now();
            let pub_connected = publication.lock().unwrap().is_connected();
            let fully = pub_connected && subscription.is_connected();
            state = match state {
                ConnState::AwaitingInitial if fully => {
                    backoff.reset();
                    ConnState::Connected
                }
                ConnState::AwaitingInitial => ConnState::AwaitingInitial,
                ConnState::Connected if fully => ConnState::Connected,
                ConnState::Connected => {
                    shared.fail_all("gateway connection lost; reconnecting");
                    shared.notify_state(ConnectionState::Disconnected);
                    ConnState::Lost
                }
                // Rebuild only once the backoff gate opens, so repeated rebuilds stay spread out under
                // sustained failure.
                ConnState::Lost if Instant::now() >= next_action_at => {
                    next_action_at = Instant::now() + backoff.next_delay();
                    shared.received_any.store(false, Ordering::Release);
                    match build_connection(aeron, media, request_endpoint, request_stream_id,
                        response_control, response_stream_id)
                    {
                        Ok((new_sub, new_pub)) => {
                            *publication.lock().unwrap() = new_pub;
                            subscription = new_sub;
                            // Discard any half-assembled fragments from the old image.
                            assembler = AeronFragmentClosureAssembler::new()
                                .expect("failed to create fragment assembler");
                            ConnState::Rebuilt
                        }
                        Err(_) => ConnState::Lost, // retry once the backoff gate reopens
                    }
                }
                ConnState::Lost => ConnState::Lost,
                ConnState::Rebuilt if fully => {
                    shared.notify_state(ConnectionState::Connected);
                    resubscribe_all(&publication, &shared);
                    backoff.reset();
                    ConnState::Connected
                }
                ConnState::Rebuilt => ConnState::Rebuilt,
            };
            // While not fully connected, prompt the gateway so it (re)creates our response publication
            // and the response subscription can form — gated by the same backoff so the probes from
            // many clients do not align into a storm.
            if !matches!(state, ConnState::Connected) && pub_connected && Instant::now() >= next_action_at {
                next_action_at = Instant::now() + backoff.next_delay();
                let frame = encode_command(msg::GET_CACHE_STATS, 0, 0, "connection-warmup", "", "", "");
                let _ = offer_frame(&publication, &frame, Duration::from_millis(50));
            }
        }

        // Rest only when there was nothing to read (or the poll failed), so that a backlog is read as
        // fast as possible.
        if !matches!(polled, Ok(fragments) if fragments > 0) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Re-send a subscribe frame for every active subscription, reusing each subscription's original
/// correlation id and parameters, so streaming resumes after a reconnect. Fire-and-forget: the
/// gateway's ack (if any) has no pending barrier and is ignored.
fn resubscribe_all(publication: &Arc<Mutex<AeronPublication>>, shared: &Shared) {
    let regs = shared.subscriptions.lock().unwrap();
    for reg in regs.iter() {
        let frame = encode_subscribe(&reg.correlation_id, &reg.cache_id, reg.hydrate, reg.counters, reg.mode, &reg.key);
        let _ = offer_frame(publication, &frame, Duration::from_millis(250));
    }
}

// ------------------------------------------------------------------ decoding / dispatch

fn dispatch(data: &[u8], shared: &Shared) {
    let header = message_header_codec::decoder::MessageHeaderDecoder::default()
        .wrap(ReadBuf::new(data), 0);
    let template_id = header.template_id();

    match template_id {
        gateway_command_response_codec::SBE_TEMPLATE_ID => {
            let mut dec = gateway_command_response_codec::decoder::GatewayCommandResponseDecoder::default().header(header);
            let status = status_name(dec.status());
            let correlation_id = read_str(dec.correlation_id_decoder(), |c| dec.correlation_id_slice(c));
            let cache_id = read_str(dec.cache_id_decoder(), |c| dec.cache_id_slice(c));
            let key = read_str(dec.key_decoder(), |c| dec.key_slice(c));
            let value = read_str(dec.value_decoder(), |c| dec.value_slice(c));
            if let Some(tx) = shared.pending_cmd.lock().unwrap().remove(&correlation_id) {
                let _ = tx.send(Ok(CommandResponse { status, cache_id, key, value }));
            }
        }
        gateway_error_codec::SBE_TEMPLATE_ID => {
            let mut dec = gateway_error_codec::decoder::GatewayErrorDecoder::default().header(header);
            let status = status_name(dec.status());
            let correlation_id = read_str(dec.correlation_id_decoder(), |c| dec.correlation_id_slice(c));
            let message = read_str(dec.message_decoder(), |c| dec.message_slice(c));
            let err = format!("gateway error [{status}]: {message}");
            if let Some(tx) = shared.pending_cmd.lock().unwrap().remove(&correlation_id) {
                let _ = tx.send(Err(err.clone()));
            } else if let Some(req) = shared.pending_entries.lock().unwrap().remove(&correlation_id) {
                let _ = req.sender.send(Err(err.clone()));
            } else if let Some(req) = shared.pending_counter_entries.lock().unwrap().remove(&correlation_id) {
                let _ = req.sender.send(Err(err.clone()));
            } else if let Some(tx) = shared.pending_hash.lock().unwrap().remove(&correlation_id) {
                let _ = tx.send(Err(err.clone()));
            } else if let Some(req) = shared.pending_stats.lock().unwrap().remove(&correlation_id) {
                let _ = req.sender.send(Err(err.clone()));
            } else if let Some(req) = shared.pending_timers.lock().unwrap().remove(&correlation_id) {
                let _ = req.sender.send(Err(err.clone()));
            } else if let Some(req) = shared.pending_bulk.lock().unwrap().remove(&correlation_id) {
                let _ = req.sender.send(Err(err));
            }
        }
        gateway_stream_update_codec::SBE_TEMPLATE_ID => {
            let mut dec = gateway_stream_update_codec::decoder::GatewayStreamUpdateDecoder::default().header(header);
            let event_type = event_type_name(dec.event_type());
            let cache_id = read_str(dec.cache_id_decoder(), |c| dec.cache_id_slice(c));
            let key = read_str(dec.key_decoder(), |c| dec.key_slice(c));
            let value = read_str(dec.value_decoder(), |c| dec.value_slice(c));
            let correlation_id = read_str(dec.correlation_id_decoder(), |c| dec.correlation_id_slice(c));
            dispatch_stream_update(shared, &event_type, &cache_id, &key, &value, &correlation_id);
        }
        gateway_entries_codec::SBE_TEMPLATE_ID => {
            decode_entries(header, shared);
        }
        gateway_hash_codec::SBE_TEMPLATE_ID => {
            decode_hash(header, shared);
        }
        gateway_stats_codec::SBE_TEMPLATE_ID => {
            decode_stats(header, shared);
        }
        gateway_timers_codec::SBE_TEMPLATE_ID => {
            decode_timers(header, shared);
        }
        gateway_subscribe_ack_codec::SBE_TEMPLATE_ID => {
            decode_subscribe_ack(header, shared);
        }
        gateway_bulk_response_codec::SBE_TEMPLATE_ID => {
            decode_bulk_response(header, shared);
        }
        _ => {}
    }
}

fn decode_subscribe_ack(header: message_header_codec::decoder::MessageHeaderDecoder<ReadBuf>, shared: &Shared) {
    let dec = gateway_subscribe_ack_codec::decoder::GatewaySubscribeAckDecoder::default().header(header);
    let _status = status_name(dec.status());
    // Consume the cacheIds group to reach the trailing correlation id.
    let mut group = dec.cache_ids_decoder();
    while let Ok(Some(_)) = group.advance() {
        let _ = read_str(group.cache_id_decoder(), |c| group.cache_id_slice(c));
    }
    let mut dec = group.parent().unwrap();
    let correlation_id = read_str(dec.correlation_id_decoder(), |c| dec.correlation_id_slice(c));
    if let Some(tx) = shared.pending_sub_ack.lock().unwrap().remove(&correlation_id) {
        let _ = tx.send(());
    }
}

fn decode_bulk_response(header: message_header_codec::decoder::MessageHeaderDecoder<ReadBuf>, shared: &Shared) {
    let dec = gateway_bulk_response_codec::decoder::GatewayBulkResponseDecoder::default().header(header);
    let end_of_batch = matches!(dec.end_of_batch(), boolean_type::BooleanType::T);

    let mut batch: Vec<CacheOperationResponse> = Vec::new();
    let mut ops = dec.operations_decoder();
    while let Ok(Some(_)) = ops.advance() {
        let status = status_name(ops.status());
        let request_id = read_str(ops.request_id_decoder(), |c| ops.request_id_slice(c));
        let cache_id = read_str(ops.cache_id_decoder(), |c| ops.cache_id_slice(c));
        let key = read_str(ops.key_decoder(), |c| ops.key_slice(c));
        let value = read_str(ops.value_decoder(), |c| ops.value_slice(c));
        batch.push(CacheOperationResponse {
            request_id,
            status,
            cache_id,
            key: if key.is_empty() { None } else { Some(key) },
            value: if value.is_empty() { None } else { Some(value) },
        });
    }
    let mut dec = ops.parent().unwrap();
    let correlation_id = read_str(dec.correlation_id_decoder(), |c| dec.correlation_id_slice(c));

    let mut map = shared.pending_bulk.lock().unwrap();
    if let Some(req) = map.get_mut(&correlation_id) {
        req.responses.extend(batch);
        if end_of_batch {
            let req = map.remove(&correlation_id).unwrap();
            let _ = req.sender.send(Ok(BulkCacheOpsResponse {
                request_id: correlation_id,
                operation_responses: req.responses,
            }));
        }
    }
}

fn dispatch_stream_update(shared: &Shared, event_type: &str, cache_id: &str, key: &str, value: &str, correlation_id: &str) {
    let opt_key = if key.is_empty() { None } else { Some(key.to_string()) };
    {
        let snapshot = shared.is_snapshot(false, cache_id, correlation_id);
        let listeners = shared.cache_listeners.lock().unwrap();
        if let Some(list) = listeners.get(cache_id) {
            let event = CacheUpdateEvent {
                cache_id: cache_id.to_string(),
                event_type: event_type.to_string(),
                item_key: opt_key.clone(),
                item_value: if value.is_empty() { None } else { Some(value.to_string()) },
                request_id: correlation_id.to_string(),
                snapshot,
            };
            for l in list.iter() { l(event.clone()); }
        }
    }
    {
        let snapshot = shared.is_snapshot(true, cache_id, correlation_id);
        let listeners = shared.counter_listeners.lock().unwrap();
        if let Some(list) = listeners.get(cache_id) {
            let event = CounterUpdateEvent {
                cache_id: cache_id.to_string(),
                event_type: event_type.to_string(),
                item_key: opt_key,
                item_value: value.parse::<i64>().ok(),
                request_id: correlation_id.to_string(),
                snapshot,
            };
            for l in list.iter() { l(event.clone()); }
        }
    }
}

fn decode_entries(header: message_header_codec::decoder::MessageHeaderDecoder<ReadBuf>, shared: &Shared) {
    let dec = gateway_entries_codec::decoder::GatewayEntriesDecoder::default().header(header);
    let status = status_name(dec.status());
    let end_of_batch = matches!(dec.end_of_batch(), boolean_type::BooleanType::T);
    // Read the fixed-length hash before consuming the decoder for the var-length items group.
    let hash = dec.hash();

    let mut batch: Vec<CacheItem> = Vec::new();
    let mut items = dec.items_decoder();
    while let Ok(Some(_)) = items.advance() {
        let key = read_str(items.key_decoder(), |c| items.key_slice(c));
        let value = read_str(items.value_decoder(), |c| items.value_slice(c));
        batch.push(CacheItem { key, value });
    }
    let mut dec = items.parent().unwrap();
    let correlation_id = read_str(dec.correlation_id_decoder(), |c| dec.correlation_id_slice(c));
    let cache_id = read_str(dec.cache_id_decoder(), |c| dec.cache_id_slice(c));

    {
        let mut map = shared.pending_entries.lock().unwrap();
        if let Some(req) = map.get_mut(&correlation_id) {
            req.items.extend(batch);
            req.cache_id = cache_id;
            req.status = status;
            req.hash = hash;
            if end_of_batch {
                let req = map.remove(&correlation_id).unwrap();
                let _ = req.sender.send(Ok(GetCacheResponse {
                    cache_id: req.cache_id,
                    operation_status: req.status,
                    items: req.items,
                    hash: req.hash,
                }));
            }
            return;
        }
    }

    // Counter caches stream their entries through the same GatewayEntries frame; route them to the
    // pending getCounterItems request, parsing each value as the counter's i64.
    let mut map = shared.pending_counter_entries.lock().unwrap();
    if let Some(req) = map.get_mut(&correlation_id) {
        req.items.extend(batch.into_iter().map(|item| CounterItem {
            key: item.key,
            value: parse_counter_value(&item.value),
        }));
        req.cache_id = cache_id;
        req.status = status;
        req.hash = hash;
        if end_of_batch {
            let req = map.remove(&correlation_id).unwrap();
            let _ = req.sender.send(Ok(GetCountersResponse {
                cache_id: req.cache_id,
                operation_status: req.status,
                items: req.items,
                hash: req.hash,
            }));
        }
    }
}

/// Parse a gateway counter-entry value (the i64 rendered as a string) back to its numeric value.
fn parse_counter_value(value: &str) -> i64 {
    value.trim().parse::<i64>().unwrap_or(0)
}

fn decode_hash(header: message_header_codec::decoder::MessageHeaderDecoder<ReadBuf>, shared: &Shared) {
    let mut dec = gateway_hash_codec::decoder::GatewayHashDecoder::default().header(header);
    let status = status_name(dec.status());
    // Read the fixed-length hash before the var-length correlationId/cacheId (SBE field order).
    let hash = dec.hash();
    let correlation_id = read_str(dec.correlation_id_decoder(), |c| dec.correlation_id_slice(c));
    let cache_id = read_str(dec.cache_id_decoder(), |c| dec.cache_id_slice(c));

    if let Some(tx) = shared.pending_hash.lock().unwrap().remove(&correlation_id) {
        let _ = tx.send(Ok(GetCacheHashResponse {
            cache_id,
            operation_status: status,
            hash,
        }));
    }
}

fn decode_stats(header: message_header_codec::decoder::MessageHeaderDecoder<ReadBuf>, shared: &Shared) {
    let dec = gateway_stats_codec::decoder::GatewayStatsDecoder::default().header(header);
    let _status = status_name(dec.status());
    let end_of_batch = matches!(dec.end_of_batch(), boolean_type::BooleanType::T);

    let mut batch: Vec<GatewayStat> = Vec::new();
    let mut stats = dec.stats_decoder();
    while let Ok(Some(_)) = stats.advance() {
        let added = stats.added_count();
        let removed = stats.removed_count();
        let cleared = stats.cleared_count();
        let size = stats.size();
        let cache_id = read_str(stats.cache_id_decoder(), |c| stats.cache_id_slice(c));
        batch.push(GatewayStat { cache_id, added_count: added, removed_count: removed, cleared_count: cleared, size });
    }
    let mut dec = stats.parent().unwrap();
    let correlation_id = read_str(dec.correlation_id_decoder(), |c| dec.correlation_id_slice(c));

    let mut map = shared.pending_stats.lock().unwrap();
    if let Some(req) = map.get_mut(&correlation_id) {
        req.stats.extend(batch);
        if end_of_batch {
            let req = map.remove(&correlation_id).unwrap();
            let _ = req.sender.send(Ok(req.stats));
        }
    }
}

fn decode_timers(header: message_header_codec::decoder::MessageHeaderDecoder<ReadBuf>, shared: &Shared) {
    let dec = gateway_timers_codec::decoder::GatewayTimersDecoder::default().header(header);
    let _status = status_name(dec.status());
    let end_of_batch = matches!(dec.end_of_batch(), boolean_type::BooleanType::T);

    let mut batch: Vec<GatewayTimer> = Vec::new();
    let mut timers = dec.timers_decoder();
    while let Ok(Some(_)) = timers.advance() {
        let timer_type = format!("{:?}", timers.timer_type());
        let deadline = timers.deadline();
        let cache_id = read_str(timers.cache_id_decoder(), |c| timers.cache_id_slice(c));
        let key = read_str(timers.key_decoder(), |c| timers.key_slice(c));
        batch.push(GatewayTimer { timer_type, cache_id, key, deadline });
    }
    let mut dec = timers.parent().unwrap();
    let correlation_id = read_str(dec.correlation_id_decoder(), |c| dec.correlation_id_slice(c));

    let mut map = shared.pending_timers.lock().unwrap();
    if let Some(req) = map.get_mut(&correlation_id) {
        req.timers.extend(batch);
        if end_of_batch {
            let req = map.remove(&correlation_id).unwrap();
            let _ = req.sender.send(Ok(req.timers));
        }
    }
}

/// Read a var-string given its `(offset, length)` coordinates and a slice accessor.
fn read_str<'a, F>(coords: (usize, usize), slice: F) -> String
where
    F: FnOnce((usize, usize)) -> &'a [u8],
{
    String::from_utf8_lossy(slice(coords)).into_owned()
}

fn status_name(s: operation_status::OperationStatus) -> String {
    format!("{s:?}")
}

fn event_type_name(e: update_event_type::UpdateEventType) -> String {
    format!("{e:?}")
}

// ------------------------------------------------------------------ response model mapping

fn create_response(r: &CommandResponse) -> CreateResponse {
    CreateResponse { cache_id: r.cache_id.clone(), operation_status: r.status.clone() }
}

fn put_item_response(r: &CommandResponse) -> PutItemResponse {
    PutItemResponse { cache_id: r.cache_id.clone(), key: r.key.clone(), status: r.status.clone(), operation_status: r.status.clone() }
}

fn get_item_response(r: &CommandResponse) -> GetItemResponse {
    GetItemResponse { cache_id: r.cache_id.clone(), key: r.key.clone(), value: r.value.clone(), operation_status: r.status.clone() }
}

fn delete_item_response(r: &CommandResponse) -> DeleteItemResponse {
    DeleteItemResponse { cache_id: r.cache_id.clone(), key: r.key.clone(), operation_status: r.status.clone() }
}

fn delete_cache_response(r: &CommandResponse) -> DeleteCacheResponse {
    DeleteCacheResponse { cache_id: r.cache_id.clone(), operation_status: r.status.clone() }
}

fn counter_response(r: &CommandResponse) -> CounterResponse {
    CounterResponse {
        cache_id: r.cache_id.clone(),
        key: r.key.clone(),
        value: r.value.parse::<i64>().unwrap_or(0),
        operation_status: r.status.clone(),
    }
}

// ------------------------------------------------------------------ unit tests (SBE round-trip)

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BulkCacheOpsRequest, CacheOperationRequest};

    fn decode_header(frame: &[u8]) -> message_header_codec::decoder::MessageHeaderDecoder<ReadBuf<'_>> {
        message_header_codec::decoder::MessageHeaderDecoder::default().wrap(ReadBuf::new(frame), 0)
    }

    #[test]
    fn transport_media_defaults_to_udp() {
        assert_eq!(TransportMedia::default(), TransportMedia::Udp);
    }

    #[test]
    fn udp_media_builds_channels_with_endpoints() {
        let request = TransportMedia::Udp
            .request_publication(Some("127.0.0.1:7075"))
            .unwrap()
            .build(256)
            .unwrap();
        assert!(request.contains("aeron:udp"));
        assert!(request.contains("endpoint=127.0.0.1:7075"));

        let response = TransportMedia::Udp
            .response_channel(Some("127.0.0.1:7076"))
            .unwrap()
            .build(256)
            .unwrap();
        assert!(response.contains("aeron:udp"));
        assert!(response.contains("control-mode=response"));
        assert!(response.contains("control=127.0.0.1:7076"));
    }

    #[test]
    fn ipc_media_builds_channels_without_endpoints() {
        let request = TransportMedia::Ipc.request_publication(None).unwrap().build(256).unwrap();
        assert!(request.contains("aeron:ipc"));
        assert!(!request.contains("endpoint"));

        let response = TransportMedia::Ipc.response_channel(None).unwrap().build(256).unwrap();
        assert!(response.contains("aeron:ipc"));
        assert!(response.contains("control-mode=response"));
        assert!(!response.contains("control="));
    }

    #[test]
    fn udp_media_without_endpoint_is_an_error() {
        assert!(TransportMedia::Udp.request_publication(None).is_err());
        assert!(TransportMedia::Udp.response_channel(None).is_err());
    }

    #[test]
    fn bulk_request_round_trips_operations_and_correlation_id() {
        let req = BulkCacheOpsRequest {
            request_id: "batch-1".to_string(),
            operations: vec![
                CacheOperationRequest {
                    operation_type: crate::BulkOperationType::AddItem,
                    request_id: "r1".to_string(),
                    cache_id: "c1".to_string(),
                    key: Some("k1".to_string()),
                    value: Some("v1".to_string()),
                    ttl: Some(1234),
                    counter_value: None,
                },
                CacheOperationRequest {
                    operation_type: crate::BulkOperationType::IncrementCounter,
                    request_id: "r2".to_string(),
                    cache_id: "c2".to_string(),
                    key: Some("k2".to_string()),
                    value: None,
                    ttl: None,
                    counter_value: Some(7),
                },
            ],
        };
        let frame = encode_bulk_request("batch-1", &req);

        let header = decode_header(&frame);
        assert_eq!(header.template_id(), gateway_bulk_request_codec::SBE_TEMPLATE_ID);
        let dec = gateway_bulk_request_codec::decoder::GatewayBulkRequestDecoder::default().header(header);
        let mut ops = dec.operations_decoder();
        assert_eq!(ops.count(), 2);

        assert!(ops.advance().unwrap().is_some());
        // IncrementCounter is ordinal 13 in the HTTP model but 14 in SBE (PATCH_ITEM shifts it):
        // the by-name mapping must survive that.
        assert_eq!(ops.operation_type(), bulk_operation_type::BulkOperationType::ADD_ITEM);
        assert_eq!(ops.ttl(), 1234);
        assert_eq!(ops.counter_value(), 0);
        assert_eq!(read_str(ops.request_id_decoder(), |c| ops.request_id_slice(c)), "r1");
        assert_eq!(read_str(ops.cache_id_decoder(), |c| ops.cache_id_slice(c)), "c1");
        assert_eq!(read_str(ops.key_decoder(), |c| ops.key_slice(c)), "k1");
        assert_eq!(read_str(ops.value_decoder(), |c| ops.value_slice(c)), "v1");

        assert!(ops.advance().unwrap().is_some());
        assert_eq!(ops.operation_type(), bulk_operation_type::BulkOperationType::INCREMENT_COUNTER);
        assert_eq!(ops.counter_value(), 7);
        assert_eq!(read_str(ops.request_id_decoder(), |c| ops.request_id_slice(c)), "r2");
        assert_eq!(read_str(ops.cache_id_decoder(), |c| ops.cache_id_slice(c)), "c2");
        assert_eq!(read_str(ops.key_decoder(), |c| ops.key_slice(c)), "k2");
        assert_eq!(read_str(ops.value_decoder(), |c| ops.value_slice(c)), "");

        assert!(ops.advance().unwrap().is_none());
        let mut dec = ops.parent().unwrap();
        assert_eq!(read_str(dec.correlation_id_decoder(), |c| dec.correlation_id_slice(c)), "batch-1");
    }

    #[test]
    fn subscribe_encodes_patch_mode_and_key() {
        let frame = encode_subscribe(
            "sub-1", "cacheA", true, false,
            subscription_mode::SubscriptionMode::PATCH, "mykey",
        );
        let header = decode_header(&frame);
        assert_eq!(header.template_id(), gateway_subscribe_codec::SBE_TEMPLATE_ID);
        let dec = gateway_subscribe_codec::decoder::GatewaySubscribeDecoder::default().header(header);
        assert!(matches!(dec.send_snapshot(), boolean_type::BooleanType::T));
        assert!(matches!(dec.counters(), boolean_type::BooleanType::F));
        let mut group = dec.cache_ids_decoder();
        assert!(group.advance().unwrap().is_some());
        assert_eq!(group.mode(), subscription_mode::SubscriptionMode::PATCH);
        assert_eq!(read_str(group.cache_id_decoder(), |c| group.cache_id_slice(c)), "cacheA");
        assert_eq!(read_str(group.key_decoder(), |c| group.key_slice(c)), "mykey");
        assert!(group.advance().unwrap().is_none());
        let mut dec = group.parent().unwrap();
        assert_eq!(read_str(dec.correlation_id_decoder(), |c| dec.correlation_id_slice(c)), "sub-1");
    }

    #[test]
    fn subscribe_defaults_to_full_mode_and_empty_key() {
        let frame = encode_subscribe(
            "sub-2", "cacheB", false, true,
            subscription_mode::SubscriptionMode::FULL, "",
        );
        let header = decode_header(&frame);
        let dec = gateway_subscribe_codec::decoder::GatewaySubscribeDecoder::default().header(header);
        let mut group = dec.cache_ids_decoder();
        assert!(group.advance().unwrap().is_some());
        assert_eq!(group.mode(), subscription_mode::SubscriptionMode::FULL);
        assert_eq!(read_str(group.cache_id_decoder(), |c| group.cache_id_slice(c)), "cacheB");
        assert_eq!(read_str(group.key_decoder(), |c| group.key_slice(c)), "");
    }

    #[test]
    fn map_mode_recognizes_patch_case_insensitively() {
        assert_eq!(map_mode(Some("patch")), subscription_mode::SubscriptionMode::PATCH);
        assert_eq!(map_mode(Some("PATCH")), subscription_mode::SubscriptionMode::PATCH);
        assert_eq!(map_mode(Some("full")), subscription_mode::SubscriptionMode::FULL);
        assert_eq!(map_mode(None), subscription_mode::SubscriptionMode::FULL);
    }

    /// Encode a `GatewayBulkResponse` the way the gateway would, for decode/dispatch tests.
    fn encode_bulk_response(
        correlation_id: &str,
        ops: &[(operation_status::OperationStatus, &str, &str, &str, &str)],
    ) -> Vec<u8> {
        let mut cap = message_header_codec::ENCODED_LENGTH + 8 + correlation_id.len() + 16;
        for (_, rid, cid, k, v) in ops {
            cap += 1 + 16 + rid.len() + cid.len() + k.len() + v.len();
        }
        let mut buf = vec![0u8; cap];
        let len;
        {
            use gateway_bulk_response_codec::encoder::{GatewayBulkResponseEncoder, OperationsEncoder};
            let mut enc = GatewayBulkResponseEncoder::default()
                .wrap(WriteBuf::new(&mut buf), message_header_codec::ENCODED_LENGTH);
            enc = enc.header(0).parent().unwrap();
            enc.end_of_batch(boolean_type::BooleanType::T);
            let mut group = enc.operations_encoder(ops.len() as u16, OperationsEncoder::default());
            for (status, rid, cid, k, v) in ops {
                group.advance().unwrap();
                group.status(*status);
                group.request_id(rid);
                group.cache_id(cid);
                group.key(k);
                group.value(v);
            }
            let mut enc = group.parent().unwrap();
            enc.correlation_id(correlation_id);
            len = message_header_codec::ENCODED_LENGTH + enc.encoded_length();
        }
        buf.truncate(len);
        buf
    }

    #[test]
    fn bulk_response_decodes_and_routes_to_pending() {
        let shared = Shared::new();
        let (tx, rx) = channel();
        shared.pending_bulk.lock().unwrap().insert("batch-9".to_string(), BulkReq { sender: tx, responses: Vec::new() });

        let frame = encode_bulk_response("batch-9", &[
            (operation_status::OperationStatus::SUCCESS, "r1", "c1", "k1", "v1"),
            (operation_status::OperationStatus::UNKNOWN_KEY, "r2", "c2", "", ""),
        ]);
        dispatch(&frame, &shared);

        let resp = rx.recv_timeout(Duration::from_secs(1)).unwrap().unwrap();
        assert_eq!(resp.request_id, "batch-9");
        assert_eq!(resp.operation_responses.len(), 2);
        assert_eq!(resp.operation_responses[0].status, "SUCCESS");
        assert_eq!(resp.operation_responses[0].cache_id, "c1");
        assert_eq!(resp.operation_responses[0].key.as_deref(), Some("k1"));
        assert_eq!(resp.operation_responses[0].value.as_deref(), Some("v1"));
        assert_eq!(resp.operation_responses[1].request_id, "r2");
        assert_eq!(resp.operation_responses[1].status, "UNKNOWN_KEY");
        assert_eq!(resp.operation_responses[1].key, None);
        assert_eq!(resp.operation_responses[1].value, None);
    }

    /// Encode a `GatewaySubscribeAck` the way the gateway would, for decode/dispatch tests.
    fn encode_subscribe_ack(
        correlation_id: &str,
        status: operation_status::OperationStatus,
        cache_ids: &[&str],
    ) -> Vec<u8> {
        let mut cap = message_header_codec::ENCODED_LENGTH + 8 + correlation_id.len() + 16;
        for c in cache_ids {
            cap += 4 + c.len();
        }
        let mut buf = vec![0u8; cap];
        let len;
        {
            use gateway_subscribe_ack_codec::encoder::{CacheIdsEncoder, GatewaySubscribeAckEncoder};
            let mut enc = GatewaySubscribeAckEncoder::default()
                .wrap(WriteBuf::new(&mut buf), message_header_codec::ENCODED_LENGTH);
            enc = enc.header(0).parent().unwrap();
            enc.status(status);
            let mut group = enc.cache_ids_encoder(cache_ids.len() as u16, CacheIdsEncoder::default());
            for c in cache_ids {
                group.advance().unwrap();
                group.cache_id(c);
            }
            let mut enc = group.parent().unwrap();
            enc.correlation_id(correlation_id);
            len = message_header_codec::ENCODED_LENGTH + enc.encoded_length();
        }
        buf.truncate(len);
        buf
    }

    #[test]
    fn subscribe_ack_decodes_and_completes_barrier() {
        let shared = Shared::new();
        let (tx, rx) = channel();
        shared.pending_sub_ack.lock().unwrap().insert("sub-7".to_string(), tx);

        let frame = encode_subscribe_ack(
            "sub-7",
            operation_status::OperationStatus::SUCCESS,
            &["cacheA", "cacheB"],
        );
        dispatch(&frame, &shared);

        assert!(rx.recv_timeout(Duration::from_secs(1)).is_ok());
    }

    fn encode_stream_update(cache_id: &str, key: &str, value: &str) -> Vec<u8> {
        use gateway_stream_update_codec::encoder::GatewayStreamUpdateEncoder;
        let mut buf = vec![0u8; 256];
        let mut enc = GatewayStreamUpdateEncoder::default()
            .wrap(WriteBuf::new(&mut buf), message_header_codec::ENCODED_LENGTH);
        enc = enc.header(0).parent().unwrap();
        enc.event_type(update_event_type::UpdateEventType::ADD_ITEM);
        enc.cache_id(cache_id);
        enc.key(key);
        enc.value(value);
        enc.correlation_id("c");
        let len = message_header_codec::ENCODED_LENGTH + enc.encoded_length();
        buf.truncate(len);
        buf
    }

    /// The gateway discards updates for a client that is too slow to read them, so the supervisor must
    /// not rest while there are more. Resting 1 ms for every [`FRAGMENT_LIMIT`], this takes over 6 s.
    #[test]
    fn reads_a_backlog_without_resting() {
        const UPDATES: usize = 100_000;
        const LIMIT: Duration = Duration::from_secs(3);

        let driver = rusteron_media_driver::testing::EmbeddedDriver::launch().unwrap();
        let connect = |dir: &str| {
            let ctx = AeronContext::new().unwrap();
            ctx.set_dir(&cformat!("{dir}")).unwrap();
            let aeron = Aeron::new(&ctx).unwrap();
            aeron.start().unwrap();
            (ctx, aeron)
        };
        let publish = |aeron: &Aeron, stream_id: i32| {
            aeron.async_add_publication(&cformat!("aeron:ipc"), stream_id).unwrap()
                .poll_blocking(Duration::from_secs(5)).unwrap()
        };
        let (_ctx, aeron) = connect(driver.dir());
        let subscribe = |stream_id: i32| {
            aeron.async_add_subscription(&cformat!("aeron:ipc"), stream_id, Handlers::NONE, Handlers::NONE).unwrap()
                .poll_blocking(Duration::from_secs(5)).unwrap()
        };
        let responses = subscribe(1);
        let _requests = subscribe(2);
        let requests = Arc::new(Mutex::new(publish(&aeron, 2)));

        let shared = Arc::new(Shared::new());
        let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = received.clone();
        shared.cache_listeners.lock().unwrap().insert("cache".to_string(), vec![Arc::new(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        })]);

        let running = Arc::new(AtomicBool::new(true));
        let (dir, stop) = (driver.dir().to_string(), running.clone());
        let gateway = std::thread::spawn(move || {
            let (_ctx, aeron) = connect(&dir);
            let publication = Arc::new(Mutex::new(publish(&aeron, 1)));
            let start = Instant::now();
            let sent = (0..UPDATES).try_for_each(|i| {
                let frame = encode_stream_update("cache", &i.to_string(), "value");
                let left = LIMIT.saturating_sub(start.elapsed());
                offer_frame(&publication, &frame, left).map_err(|e| e.to_string())
            });
            while sent.is_ok() && received.load(Ordering::Relaxed) < UPDATES && start.elapsed() < LIMIT {
                std::thread::sleep(Duration::from_millis(1));
            }
            stop.store(false, Ordering::Release);
            (received.load(Ordering::Relaxed), start.elapsed())
        });
        supervise(&aeron, TransportMedia::Ipc, None, 2, None, 1, responses, requests, shared, running);
        let (received, elapsed) = gateway.join().unwrap();
        assert_eq!(received, UPDATES, "in {elapsed:?}");
    }

    /// The gateway may still have the subscriptions of a connection that was lost and comes back, so
    /// they must be made again on a new session.
    #[test]
    fn resubscribes_on_a_new_session() {
        let driver = rusteron_media_driver::testing::EmbeddedDriver::launch().unwrap();
        let break_connection = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(true));

        // A gateway that responds to each session, and returns the sessions that subscribed.
        let gateway = std::thread::spawn({
            let (dir, break_connection, running) =
                (driver.dir().to_string(), break_connection.clone(), running.clone());
            move || {
                let ctx = AeronContext::new().unwrap();
                ctx.set_dir(&cformat!("{dir}")).unwrap();
                let aeron = Aeron::new(&ctx).unwrap();
                aeron.start().unwrap();
                let requests = aeron
                    .async_add_subscription(&cformat!("aeron:ipc"), DEFAULT_REQUEST_STREAM_ID, Handlers::NONE, Handlers::NONE)
                    .unwrap().poll_blocking(Duration::from_secs(5)).unwrap();
                let mut responses = HashMap::new();
                let mut assembler = AeronFragmentClosureAssembler::new().unwrap();
                let mut subscribed = Vec::new();
                while running.load(Ordering::Acquire) {
                    let mut received = Vec::new();
                    assembler.poll(&requests, &mut received, |received: &mut Vec<(i32, u16)>, frame: &[u8], header| {
                        let session = header.get_values().unwrap().frame().session_id();
                        received.push((session, decode_header(frame).template_id()));
                    }, FRAGMENT_LIMIT).unwrap();
                    if break_connection.swap(false, Ordering::AcqRel) {
                        // The next request on the same session brings it back.
                        responses.clear();
                    }
                    for (session, template_id) in received {
                        responses.entry(session).or_insert_with(|| {
                            let id = requests.image_by_session_id(session).unwrap().get_constants().unwrap().correlation_id();
                            let channel = format!("aeron:ipc?control-mode=response|response-correlation-id={id}");
                            aeron.async_add_publication(&cformat!("{channel}"), DEFAULT_RESPONSE_STREAM_ID)
                                .unwrap().poll_blocking(Duration::from_secs(5)).unwrap()
                        });
                        if template_id == gateway_subscribe_codec::SBE_TEMPLATE_ID {
                            subscribed.push(session);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                subscribed
            }
        });

        let client = AeronGatewayClient::connect_ipc(driver.dir()).unwrap()
            .with_request_timeout(Duration::from_millis(500));
        let states = Arc::new(Mutex::new(Vec::new()));
        let seen = states.clone();
        let on_state = Arc::new(move |state| seen.lock().unwrap().push(state));
        let _subscription = client.subscribe_observed("cache", false, None, None, |_| {}, on_state).unwrap();
        std::thread::sleep(CONNECTION_HEALTH_INTERVAL * 3);
        break_connection.store(true, Ordering::Release);
        let start = Instant::now();
        while states.lock().unwrap().len() < 3 && start.elapsed() < Duration::from_secs(15) {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        running.store(false, Ordering::Release);
        let subscribed = gateway.join().unwrap();
        use ConnectionState::{Connected, Disconnected};
        assert_eq!(*states.lock().unwrap(), [Connected, Disconnected, Connected]);
        assert_eq!(subscribed.len(), 2, "{subscribed:?}");
        assert_ne!(subscribed[0], subscribed[1]);
    }
}
