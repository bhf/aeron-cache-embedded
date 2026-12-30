package com.bhf.aeroncache.client.gateway;

import com.bhf.aeroncache.client.CacheTransport;
import com.bhf.aeroncache.client.ConnectionState;
import com.bhf.aeroncache.gateway.messages.OperationStatus;
import com.bhf.aeroncache.gateway.messages.SubscriptionMode;
import com.bhf.aeroncache.gateway.messages.UpdateEventType;
import com.bhf.aeroncache.models.BulkCacheOpsRequest;
import com.bhf.aeroncache.models.BulkCacheOpsResponse;
import com.bhf.aeroncache.models.CacheDetails;
import com.bhf.aeroncache.models.CacheItem;
import com.bhf.aeroncache.models.CacheOperationRequest;
import com.bhf.aeroncache.models.CacheOperationResponse;
import com.bhf.aeroncache.models.CacheUpdateEvent;
import com.bhf.aeroncache.models.CounterItem;
import com.bhf.aeroncache.models.CounterUpdateEvent;
import com.bhf.aeroncache.models.GetCountersResponse;
import com.bhf.aeroncache.models.CreateResponse;
import com.bhf.aeroncache.models.DeleteCacheResponse;
import com.bhf.aeroncache.models.DeleteItemResponse;
import com.bhf.aeroncache.models.TimerInfo;
import com.bhf.aeroncache.models.GetCacheResponse;
import com.bhf.aeroncache.models.GetCacheHashResponse;
import com.bhf.aeroncache.models.GetItemResponse;
import com.bhf.aeroncache.models.CounterResponse;
import com.bhf.aeroncache.models.ClearCacheResponse;
import com.bhf.aeroncache.models.PutItemResponse;
import com.bhf.aeroncache.models.PatchItemResponse;
import com.bhf.aeroncache.models.CancelItemRemovalResponse;
import io.aeron.Aeron;
import org.agrona.CloseHelper;
import org.agrona.concurrent.AgentRunner;
import org.agrona.concurrent.BackoffIdleStrategy;
import org.agrona.concurrent.IdleStrategy;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.UUID;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.ThreadLocalRandom;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.locks.LockSupport;
import java.util.function.Consumer;

/**
 * High-level client for the Aeron Cache gateway — the Aeron-transport counterpart to
 * {@link com.bhf.aeroncache.client.AeronCacheClient} (HTTP+WS).
 * <p>
 * It owns the {@link GatewayClient} agent thread and presents a futures-based API mirroring the HTTP
 * client's method names and response models: each command mints a correlation id, registers a pending
 * {@link CompletableFuture}, and completes it when the correlated {@code GatewayCommandResponse} (or
 * {@code GatewayError}) arrives. Synchronous variants simply block on the future.
 * <p>
 * Cache and counter operations both ride the single bidirectional Aeron connection; subscriptions deliver
 * {@link CacheUpdateEvent}/{@link CounterUpdateEvent} callbacks over the same connection.
 */
public class AeronGatewayClient implements CacheTransport, AutoCloseable {

    private static final System.Logger LOG = System.getLogger(AeronGatewayClient.class.getName());

    /** Default gateway request endpoint port (see the server's GatewayApplication). */
    public static final int DEFAULT_REQUEST_PORT = 7075;
    /** Default gateway response control endpoint port. */
    public static final int DEFAULT_RESPONSE_CONTROL_PORT = 7076;
    /** Default gateway request stream id. */
    public static final int DEFAULT_REQUEST_STREAM_ID = 100;
    /** Default gateway response stream id. */
    public static final int DEFAULT_RESPONSE_STREAM_ID = 101;

    private static final long DEFAULT_REQUEST_TIMEOUT_MS = 5_000L;

    /** How often the connection monitor checks liveness and, while reconnecting, probes the gateway. */
    private static final long CONNECTION_MONITOR_INTERVAL_MS = 250L;

    /** Smallest gap between warmup probes; the full-jitter window starts here and doubles each attempt. */
    private static final long RECONNECT_BACKOFF_BASE_MS = 250L;
    /** Upper bound on the warmup-probe gap, so backoff plateaus instead of growing without limit. */
    private static final long RECONNECT_BACKOFF_CAP_MS = 5_000L;

    private final Aeron aeron;
    private final boolean ownsAeron;
    private final GatewayClient gatewayClient;
    private final AgentRunner agentRunner;
    private final long requestTimeoutMs;

    private final ScheduledExecutorService timeouts =
            Executors.newSingleThreadScheduledExecutor(daemonFactory("aeron-gateway-timeouts"));

    // correlationId -> pending single-response command
    private final Map<String, PendingCommand<?>> pendingCommands = new ConcurrentHashMap<>();
    // correlationId -> accumulating getEntries request
    private final Map<String, EntriesAccumulator> pendingEntries = new ConcurrentHashMap<>();
    // correlationId -> accumulating getCounterEntries request
    private final Map<String, CounterEntriesAccumulator> pendingCounterEntries = new ConcurrentHashMap<>();
    // correlationId -> pending getCacheHash request (single hash frame)
    private final Map<String, CompletableFuture<GetCacheHashResponse>> pendingHash = new ConcurrentHashMap<>();
    // correlationId -> accumulating getStats request
    private final Map<String, StatsAccumulator> pendingStats = new ConcurrentHashMap<>();
    // correlationId -> accumulating getTimers request
    private final Map<String, TimersAccumulator> pendingTimers = new ConcurrentHashMap<>();
    // correlationId -> accumulating bulk-operations request
    private final Map<String, BulkAccumulator> pendingBulk = new ConcurrentHashMap<>();
    // subscribe correlationId -> pending subscribe-ack barrier
    private final Map<String, CompletableFuture<Void>> pendingSubscribeAcks = new ConcurrentHashMap<>();

    // cacheId -> subscription listeners
    private final Map<String, List<Consumer<CacheUpdateEvent>>> cacheListeners = new ConcurrentHashMap<>();
    private final Map<String, List<Consumer<CounterUpdateEvent>>> counterListeners = new ConcurrentHashMap<>();

    // Active subscriptions, retained with their parameters so they can be replayed after a reconnect.
    private final List<SubRegistration> subscriptions = new CopyOnWriteArrayList<>();

    // Connection-monitor state (all touched only on the single-threaded `timeouts` scheduler).
    private volatile boolean everConnected = false;
    private volatile boolean reconnecting = false;
    // Warmup-probe backoff: consecutive probes while disconnected, and the earliest time the next may fire.
    private int reconnectAttempts = 0;
    private long nextWarmupProbeAtNanos = 0L;

    // ------------------------------------------------------------------ construction

    /**
     * Connect over UDP (the default transport media) using an existing {@link Aeron} instance and
     * explicit endpoints/streams. The Aeron instance is <em>not</em> owned by this client and will not
     * be closed by {@link #close()}.
     */
    public AeronGatewayClient(Aeron aeron,
                              String requestEndpoint,
                              int requestStreamId,
                              String responseControl,
                              int responseStreamId) {
        this(aeron, false, TransportMedia.UDP, requestEndpoint, requestStreamId, responseControl, responseStreamId,
                DEFAULT_REQUEST_TIMEOUT_MS);
    }

    /**
     * Connect using an existing {@link Aeron} instance and an explicit transport {@code media}. The
     * Aeron instance is <em>not</em> owned by this client and will not be closed by {@link #close()}.
     * For {@link TransportMedia#IPC}, {@code requestEndpoint}/{@code responseControl} are ignored and
     * this client's {@code aeron} must be connected to the same media driver as the gateway server.
     */
    public AeronGatewayClient(Aeron aeron,
                              TransportMedia media,
                              String requestEndpoint,
                              int requestStreamId,
                              String responseControl,
                              int responseStreamId) {
        this(aeron, false, media, requestEndpoint, requestStreamId, responseControl, responseStreamId,
                DEFAULT_REQUEST_TIMEOUT_MS);
    }

    private AeronGatewayClient(Aeron aeron,
                               boolean ownsAeron,
                               TransportMedia media,
                               String requestEndpoint,
                               int requestStreamId,
                               String responseControl,
                               int responseStreamId,
                               long requestTimeoutMs) {
        this.aeron = aeron;
        this.ownsAeron = ownsAeron;
        this.requestTimeoutMs = requestTimeoutMs;
        this.gatewayClient = new GatewayClient(aeron, media, requestEndpoint, requestStreamId,
                responseControl, responseStreamId, new DispatchingListener());
        final IdleStrategy idleStrategy = new BackoffIdleStrategy();
        this.agentRunner = new AgentRunner(idleStrategy, Throwable::printStackTrace, null, gatewayClient);
        AgentRunner.startOnThread(agentRunner);
        timeouts.scheduleWithFixedDelay(this::monitorConnection,
                CONNECTION_MONITOR_INTERVAL_MS, CONNECTION_MONITOR_INTERVAL_MS, TimeUnit.MILLISECONDS);
    }

    /**
     * Connect to a gateway on the given host over UDP using the default ports and stream ids, creating
     * and owning an {@link Aeron} instance bound to {@code aeronDir}.
     *
     * @param aeronDir the media driver's aeron directory (see {@code aeron.dir}/{@code AERON_DIR}).
     * @param host     the gateway host.
     */
    public static AeronGatewayClient connect(String aeronDir, String host) {
        return connect(aeronDir, host + ":" + DEFAULT_REQUEST_PORT, DEFAULT_REQUEST_STREAM_ID,
                host + ":" + DEFAULT_RESPONSE_CONTROL_PORT, DEFAULT_RESPONSE_STREAM_ID);
    }

    /**
     * Connect over UDP with fully explicit endpoints/streams, creating and owning an {@link Aeron}
     * instance bound to {@code aeronDir}. The created Aeron instance is closed by {@link #close()}.
     */
    public static AeronGatewayClient connect(String aeronDir,
                                             String requestEndpoint,
                                             int requestStreamId,
                                             String responseControl,
                                             int responseStreamId) {
        return connect(aeronDir, TransportMedia.UDP, requestEndpoint, requestStreamId, responseControl, responseStreamId);
    }

    /**
     * Connect with an explicit transport {@code media} and fully explicit endpoints/streams, creating
     * and owning an {@link Aeron} instance bound to {@code aeronDir}. The created Aeron instance is
     * closed by {@link #close()}.
     * <p>
     * For {@link TransportMedia#IPC}, {@code requestEndpoint}/{@code responseControl} are ignored (pass
     * {@code null}); {@code aeronDir} must be the <em>same</em> media driver directory the gateway
     * server is using, since IPC requires client and server to be co-located on one driver.
     */
    public static AeronGatewayClient connect(String aeronDir,
                                             TransportMedia media,
                                             String requestEndpoint,
                                             int requestStreamId,
                                             String responseControl,
                                             int responseStreamId) {
        final Aeron.Context ctx = new Aeron.Context();
        if (aeronDir != null && !aeronDir.isEmpty()) {
            ctx.aeronDirectoryName(aeronDir);
        }
        final Aeron aeron = Aeron.connect(ctx);
        return new AeronGatewayClient(aeron, true, media, requestEndpoint, requestStreamId,
                responseControl, responseStreamId, DEFAULT_REQUEST_TIMEOUT_MS);
    }

    /**
     * Connect over IPC using the default stream ids, creating and owning an {@link Aeron} instance bound
     * to {@code aeronDir}. {@code aeronDir} must be the <em>same</em> media driver directory the gateway
     * server is using (same host, same {@code aeron.dir}/{@code AERON_DIR}); IPC does not cross hosts.
     */
    public static AeronGatewayClient connectIpc(String aeronDir) {
        return connectIpc(aeronDir, DEFAULT_REQUEST_STREAM_ID, DEFAULT_RESPONSE_STREAM_ID);
    }

    /**
     * Connect over IPC with explicit stream ids, creating and owning an {@link Aeron} instance bound to
     * {@code aeronDir}. See {@link #connectIpc(String)} for the co-location requirement.
     */
    public static AeronGatewayClient connectIpc(String aeronDir, int requestStreamId, int responseStreamId) {
        return connect(aeronDir, TransportMedia.IPC, null, requestStreamId, null, responseStreamId);
    }

    /**
     * Block until both the request publication and response subscription are connected, or the timeout
     * elapses.
     * <p>
     * The gateway creates each client's response publication lazily, on receipt of that client's first
     * request frame, so the response subscription cannot connect until the client sends something.
     * This repeatedly sends a harmless warmup probe ({@code getStats}, whose response is ignored) until
     * both channels are up — matching the gateway's reference client. Callers should await this before
     * issuing real commands, otherwise the first commands may be sent before the response channel is up
     * and their responses dropped.
     *
     * @return {@code true} if fully connected within the timeout.
     */
    public boolean awaitConnected(long timeout, TimeUnit unit) {
        final long deadline = System.nanoTime() + unit.toNanos(timeout);
        while (System.nanoTime() < deadline) {
            if (gatewayClient.isConnected()) {
                return true;
            }
            // Fire-and-forget probe; its response has no pending entry and is ignored by the dispatcher.
            gatewayClient.getStats("connection-warmup");
            LockSupport.parkNanos(TimeUnit.MILLISECONDS.toNanos(250));
        }
        return gatewayClient.isConnected();
    }

    /**
     * @return {@code true} once the request publication and response subscription are both fully
     * connected (the latter after the first command has been sent).
     */
    public boolean isConnected() {
        return gatewayClient.isConnected();
    }

    /**
     * @return {@code true} once the client can send requests (request publication connected).
     */
    public boolean isReadyToSend() {
        return gatewayClient.isReadyToSend();
    }

    // ------------------------------------------------------------------ cache commands

    public CompletableFuture<CreateResponse> createCacheAsync(String cacheId) {
        return command(cid -> gatewayClient.createCache(cid, cacheId),
                (status, cId, key, value) -> createResponse(cId, status));
    }

    public CreateResponse createCache(String cacheId) throws Exception {
        return await(createCacheAsync(cacheId));
    }

    public CompletableFuture<PutItemResponse> putItemAsync(String cacheId, String key, String value) {
        return putTimedItemAsync(cacheId, key, value, 0L);
    }

    public PutItemResponse putItem(String cacheId, String key, String value) throws Exception {
        return await(putItemAsync(cacheId, key, value));
    }

    public CompletableFuture<PutItemResponse> putTimedItemAsync(String cacheId, String key, String value, long ttl) {
        return command(cid -> gatewayClient.addEntry(cid, cacheId, key, value, ttl),
                (status, cId, k, v) -> putItemResponse(cId, k, status));
    }

    public PutItemResponse putTimedItem(String cacheId, String key, String value, long ttl) throws Exception {
        return await(putTimedItemAsync(cacheId, key, value, ttl));
    }

    public CompletableFuture<PatchItemResponse> patchItemAsync(String cacheId, String key, String value) {
        return command(cid -> gatewayClient.patchEntry(cid, cacheId, key, value),
                (status, cId, k, v) -> patchItemResponse(cId, k, status));
    }

    public PatchItemResponse patchItem(String cacheId, String key, String value) throws Exception {
        return await(patchItemAsync(cacheId, key, value));
    }

    public CompletableFuture<CancelItemRemovalResponse> cancelItemRemovalAsync(String cacheId, String key) {
        return command(cid -> gatewayClient.cancelItemRemoval(cid, cacheId, key),
                (status, cId, k, v) -> cancelItemRemovalResponse(cId, k, status));
    }

    public CancelItemRemovalResponse cancelItemRemoval(String cacheId, String key) throws Exception {
        return await(cancelItemRemovalAsync(cacheId, key));
    }

    public CompletableFuture<GetItemResponse> getItemAsync(String cacheId, String key) {
        return command(cid -> gatewayClient.getEntry(cid, cacheId, key),
                (status, cId, k, v) -> getItemResponse(cId, k, v, status));
    }

    public GetItemResponse getItem(String cacheId, String key) throws Exception {
        return await(getItemAsync(cacheId, key));
    }

    public CompletableFuture<DeleteItemResponse> deleteItemAsync(String cacheId, String key) {
        return command(cid -> gatewayClient.removeEntry(cid, cacheId, key),
                (status, cId, k, v) -> deleteItemResponse(cId, k, status));
    }

    public DeleteItemResponse deleteItem(String cacheId, String key) throws Exception {
        return await(deleteItemAsync(cacheId, key));
    }

    public CompletableFuture<DeleteCacheResponse> deleteCacheAsync(String cacheId) {
        return command(cid -> gatewayClient.deleteCache(cid, cacheId),
                (status, cId, k, v) -> deleteCacheResponse(cId, status));
    }

    public DeleteCacheResponse deleteCache(String cacheId) throws Exception {
        return await(deleteCacheAsync(cacheId));
    }

    public CompletableFuture<ClearCacheResponse> clearCacheAsync(String cacheId) {
        return command(cid -> gatewayClient.clearCache(cid, cacheId),
                (status, cId, k, v) -> clearCacheResponse(cId, status));
    }

    public ClearCacheResponse clearCache(String cacheId) throws Exception {
        return await(clearCacheAsync(cacheId));
    }

    public CompletableFuture<GetCacheResponse> getCacheItemsAsync(String cacheId) {
        final String cid = UUID.randomUUID().toString();
        final CompletableFuture<GetCacheResponse> future = new CompletableFuture<>();
        pendingEntries.put(cid, new EntriesAccumulator(future));
        scheduleTimeout(cid, future);
        offer(() -> gatewayClient.getEntries(cid, cacheId), future);
        return future;
    }

    public GetCacheResponse getCacheItems(String cacheId) throws Exception {
        return await(getCacheItemsAsync(cacheId));
    }

    /**
     * Fetch every entry in a counter cache. The gateway streams the counter entries in one or more
     * {@code GatewayEntries} frames (mirroring the HTTP getCounterItems endpoint and the bidi
     * counter-entries frame); batches accumulate until the end-of-batch frame completes the future.
     */
    public CompletableFuture<GetCountersResponse> getCounterItemsAsync(String cacheId) {
        final String cid = UUID.randomUUID().toString();
        final CompletableFuture<GetCountersResponse> future = new CompletableFuture<>();
        pendingCounterEntries.put(cid, new CounterEntriesAccumulator(future));
        scheduleTimeout(cid, future);
        offer(() -> gatewayClient.getCounterEntries(cid, cacheId), future);
        return future;
    }

    public GetCountersResponse getCounterItems(String cacheId) throws Exception {
        return await(getCounterItemsAsync(cacheId));
    }

    /**
     * Request the content hash of a cache. The gateway replies with a single {@code GatewayHash} frame
     * carrying the cache's content hash, recomputed only when stale (mirrors the HTTP getCacheHash
     * endpoint and the bidi hash frame).
     */
    public CompletableFuture<GetCacheHashResponse> getCacheHashAsync(String cacheId) {
        final String cid = UUID.randomUUID().toString();
        final CompletableFuture<GetCacheHashResponse> future = new CompletableFuture<>();
        pendingHash.put(cid, future);
        scheduleTimeout(cid, future);
        offer(() -> gatewayClient.getCacheHash(cid, cacheId), future);
        return future;
    }

    public GetCacheHashResponse getCacheHash(String cacheId) throws Exception {
        return await(getCacheHashAsync(cacheId));
    }

    /**
     * Request the content hash of a counter cache. The gateway replies with a single {@code GatewayHash}
     * frame (mirrors the HTTP getCounterCacheHash endpoint and the bidi hash frame).
     */
    public CompletableFuture<GetCacheHashResponse> getCounterCacheHashAsync(String cacheId) {
        final String cid = UUID.randomUUID().toString();
        final CompletableFuture<GetCacheHashResponse> future = new CompletableFuture<>();
        pendingHash.put(cid, future);
        scheduleTimeout(cid, future);
        offer(() -> gatewayClient.getCounterCacheHash(cid, cacheId), future);
        return future;
    }

    public GetCacheHashResponse getCounterCacheHash(String cacheId) throws Exception {
        return await(getCounterCacheHashAsync(cacheId));
    }

    public CompletableFuture<List<GatewayStat>> getStatsAsync() {
        final String cid = UUID.randomUUID().toString();
        final CompletableFuture<List<GatewayStat>> future = new CompletableFuture<>();
        pendingStats.put(cid, new StatsAccumulator(future));
        scheduleTimeout(cid, future);
        offer(() -> gatewayClient.getStats(cid), future);
        return future;
    }

    public List<GatewayStat> getStats() throws Exception {
        return await(getStatsAsync());
    }

    public CompletableFuture<List<GatewayStat>> getCounterStatsAsync() {
        final String cid = UUID.randomUUID().toString();
        final CompletableFuture<List<GatewayStat>> future = new CompletableFuture<>();
        pendingStats.put(cid, new StatsAccumulator(future));
        scheduleTimeout(cid, future);
        offer(() -> gatewayClient.getCounterStats(cid), future);
        return future;
    }

    public List<GatewayStat> getCounterStats() throws Exception {
        return await(getCounterStatsAsync());
    }

    /**
     * List all caches. The gateway transport has no dedicated list op; the cache set is derived from
     * the {@code GET_CACHE_STATS} response, exactly as the HTTP {@code getCaches} endpoint keeps its
     * list current. Each returned {@link CacheDetails} carries the cache id and its current size.
     */
    public CompletableFuture<List<CacheDetails>> getCachesAsync() {
        return getStatsAsync().thenApply(AeronGatewayClient::toCacheDetails);
    }

    public List<CacheDetails> getCaches() throws Exception {
        return await(getCachesAsync());
    }

    /**
     * List all counter caches, derived from the {@code GET_COUNTER_STATS} response (the gateway
     * counterpart of the HTTP {@code getCounterCaches} endpoint). Each returned {@link CacheDetails}
     * carries the counter cache id and its current size.
     */
    public CompletableFuture<List<CacheDetails>> getCounterCachesAsync() {
        return getCounterStatsAsync().thenApply(AeronGatewayClient::toCacheDetails);
    }

    public List<CacheDetails> getCounterCaches() throws Exception {
        return await(getCounterCachesAsync());
    }

    private static List<CacheDetails> toCacheDetails(List<GatewayStat> stats) {
        final List<CacheDetails> caches = new ArrayList<>(stats.size());
        for (GatewayStat s : stats) {
            caches.add(new CacheDetails(s.cacheId(), s.size()));
        }
        return caches;
    }

    /**
     * Request all pending TTL removal timers across both caches and counter caches. Results arrive in one
     * or more {@code GatewayTimers} batches which are accumulated until the end-of-batch frame, then the
     * future completes with the full list (each timer tagged {@code CACHE} or {@code COUNTER}).
     */
    public CompletableFuture<List<TimerInfo>> getTimersAsync() {
        final String cid = UUID.randomUUID().toString();
        final CompletableFuture<List<TimerInfo>> future = new CompletableFuture<>();
        pendingTimers.put(cid, new TimersAccumulator(future));
        scheduleTimeout(cid, future);
        offer(() -> gatewayClient.getTimers(cid), future);
        return future;
    }

    public List<TimerInfo> getTimers() throws Exception {
        return await(getTimersAsync());
    }

    // ------------------------------------------------------------------ bulk operations

    /**
     * Apply a batch of cache/counter operations atomically, mirroring
     * {@link com.bhf.aeroncache.client.AeronCacheClient#bulkOpsAsync}. The whole batch rides a single
     * bulk request/response round trip over the gateway connection; results arrive in request order,
     * each echoing its operation's {@code requestId}.
     */
    public CompletableFuture<BulkCacheOpsResponse> bulkOpsAsync(BulkCacheOpsRequest req) {
        final String cid = UUID.randomUUID().toString();
        final CompletableFuture<BulkCacheOpsResponse> future = new CompletableFuture<>();
        pendingBulk.put(cid, new BulkAccumulator(future));
        scheduleTimeout(cid, future);
        final List<CacheOperationRequest> ops = req.getOperations() == null ? List.of() : req.getOperations();
        offer(() -> gatewayClient.bulkOps(cid, ops), future);
        return future.thenApply(resp -> {
            resp.setRequestId(req.getRequestId());
            return resp;
        });
    }

    public BulkCacheOpsResponse bulkOps(BulkCacheOpsRequest req) throws Exception {
        return await(bulkOpsAsync(req));
    }

    // ------------------------------------------------------------------ counter commands

    public CompletableFuture<CreateResponse> createCounterCacheAsync(String cacheId) {
        return command(cid -> gatewayClient.createCounterCache(cid, cacheId),
                (status, cId, k, v) -> createResponse(cId, status));
    }

    public CreateResponse createCounterCache(String cacheId) throws Exception {
        return await(createCounterCacheAsync(cacheId));
    }

    public CompletableFuture<PutItemResponse> putCounterAsync(String cacheId, String key, long value) {
        return putTimedCounterAsync(cacheId, key, value, 0L);
    }

    public PutItemResponse putCounter(String cacheId, String key, long value) throws Exception {
        return await(putCounterAsync(cacheId, key, value));
    }

    public CompletableFuture<PutItemResponse> putTimedCounterAsync(String cacheId, String key, long value, long ttl) {
        return command(cid -> gatewayClient.addCounterEntry(cid, cacheId, key, value, ttl),
                (status, cId, k, v) -> putItemResponse(cId, k, status));
    }

    public PutItemResponse putTimedCounter(String cacheId, String key, long value, long ttl) throws Exception {
        return await(putTimedCounterAsync(cacheId, key, value, ttl));
    }

    public CompletableFuture<CounterResponse> getCounterAsync(String cacheId, String key) {
        return command(cid -> gatewayClient.getCounterEntry(cid, cacheId, key),
                (status, cId, k, v) -> counterResponse(cId, k, v, status));
    }

    public CounterResponse getCounter(String cacheId, String key) throws Exception {
        return await(getCounterAsync(cacheId, key));
    }

    public CompletableFuture<DeleteItemResponse> deleteCounterAsync(String cacheId, String key) {
        return command(cid -> gatewayClient.removeCounterEntry(cid, cacheId, key),
                (status, cId, k, v) -> deleteItemResponse(cId, k, status));
    }

    public DeleteItemResponse deleteCounter(String cacheId, String key) throws Exception {
        return await(deleteCounterAsync(cacheId, key));
    }

    public CompletableFuture<CancelItemRemovalResponse> cancelCounterItemRemovalAsync(String cacheId, String key) {
        return command(cid -> gatewayClient.cancelCounterItemRemoval(cid, cacheId, key),
                (status, cId, k, v) -> cancelItemRemovalResponse(cId, k, status));
    }

    public CancelItemRemovalResponse cancelCounterItemRemoval(String cacheId, String key) throws Exception {
        return await(cancelCounterItemRemovalAsync(cacheId, key));
    }

    public CompletableFuture<DeleteCacheResponse> deleteCounterCacheAsync(String cacheId) {
        return command(cid -> gatewayClient.deleteCounterCache(cid, cacheId),
                (status, cId, k, v) -> deleteCacheResponse(cId, status));
    }

    public DeleteCacheResponse deleteCounterCache(String cacheId) throws Exception {
        return await(deleteCounterCacheAsync(cacheId));
    }

    public CompletableFuture<CounterResponse> incrementCounterAsync(String cacheId, String key, long amount) {
        return command(cid -> gatewayClient.incrementCounter(cid, cacheId, key, amount, 0L),
                (status, cId, k, v) -> counterResponse(cId, k, v, status));
    }

    public CounterResponse incrementCounter(String cacheId, String key, long amount) throws Exception {
        return await(incrementCounterAsync(cacheId, key, amount));
    }

    public CompletableFuture<CounterResponse> decrementCounterAsync(String cacheId, String key, long amount) {
        return command(cid -> gatewayClient.decrementCounter(cid, cacheId, key, amount, 0L),
                (status, cId, k, v) -> counterResponse(cId, k, v, status));
    }

    public CounterResponse decrementCounter(String cacheId, String key, long amount) throws Exception {
        return await(decrementCounterAsync(cacheId, key, amount));
    }

    public CompletableFuture<CounterResponse> setCounterAsync(String cacheId, String key, long value) {
        return command(cid -> gatewayClient.setCounter(cid, cacheId, key, value, 0L),
                (status, cId, k, v) -> counterResponse(cId, k, v, status));
    }

    public CounterResponse setCounter(String cacheId, String key, long value) throws Exception {
        return await(setCounterAsync(cacheId, key, value));
    }

    // ------------------------------------------------------------------ subscriptions

    /**
     * Subscribe to streaming updates for a regular cache. Updates are delivered as
     * {@link CacheUpdateEvent} on the client's agent thread, so the listener must not block.
     *
     * @return an {@link AutoCloseable} handle; closing it unsubscribes.
     */
    public GatewaySubscription subscribe(String cacheId, Consumer<CacheUpdateEvent> listener) {
        return subscribe(cacheId, false, listener);
    }

    public GatewaySubscription subscribe(String cacheId, boolean sendSnapshot, Consumer<CacheUpdateEvent> listener) {
        return subscribe(cacheId, sendSnapshot, SubscriptionMode.FULL, null, listener);
    }

    /**
     * Subscribe to streaming updates for a regular cache with an explicit subscription {@code mode}
     * ({@link SubscriptionMode#FULL} full values or {@link SubscriptionMode#PATCH} deltas) and an
     * optional {@code key} filter. {@code PATCH_ITEM} updates arrive through the same
     * {@link CacheUpdateEvent} channel (with {@code eventType == "PATCH_ITEM"}).
     * <p>
     * After sending the subscribe frame this best-effort waits up to the request timeout for the
     * gateway's {@code GatewaySubscribeAck}, then returns regardless — servers that do not emit an ack
     * proceed after a logged warning.
     *
     * @return an {@link AutoCloseable} handle; closing it unsubscribes.
     */
    public GatewaySubscription subscribe(String cacheId, boolean sendSnapshot, SubscriptionMode mode, String key,
                                         Consumer<CacheUpdateEvent> listener) {
        return subscribe(cacheId, sendSnapshot, mode, key, listener, state -> { });
    }

    /** @param onState told of each connect and disconnect; see {@link ConnectionState}. */
    public GatewaySubscription subscribe(String cacheId, boolean sendSnapshot, SubscriptionMode mode, String key,
                                         Consumer<CacheUpdateEvent> listener, Consumer<ConnectionState> onState) {
        onState.accept(ConnectionState.CONNECTED);
        cacheListeners.computeIfAbsent(cacheId, k -> new CopyOnWriteArrayList<>()).add(listener);
        final String cid = UUID.randomUUID().toString();
        final SubRegistration registration = new SubRegistration(cid, cacheId, false, sendSnapshot, mode, key, onState);
        subscriptions.add(registration);
        final CompletableFuture<Void> ack = new CompletableFuture<>();
        pendingSubscribeAcks.put(cid, ack);
        offer(() -> gatewayClient.subscribe(cid, List.of(cacheId), sendSnapshot, false, mode, key), null);
        awaitSubscribeAck(cid, ack);
        return new GatewaySubscription(cacheId, false, () -> {
            removeListener(cacheListeners, cacheId, listener);
            subscriptions.remove(registration);
            offer(() -> gatewayClient.unsubscribe(UUID.randomUUID().toString(), cacheId, false), null);
        });
    }

    /**
     * Subscribe to streaming updates for a counter cache. Updates are delivered as
     * {@link CounterUpdateEvent} on the client's agent thread.
     *
     * @return an {@link AutoCloseable} handle; closing it unsubscribes.
     */
    public GatewaySubscription subscribeCounter(String cacheId, Consumer<CounterUpdateEvent> listener) {
        return subscribeCounter(cacheId, false, listener);
    }

    public GatewaySubscription subscribeCounter(String cacheId, boolean sendSnapshot, Consumer<CounterUpdateEvent> listener) {
        return subscribeCounter(cacheId, sendSnapshot, listener, state -> { });
    }

    /** @param onState told of each connect and disconnect; see {@link ConnectionState}. */
    public GatewaySubscription subscribeCounter(String cacheId, boolean sendSnapshot, Consumer<CounterUpdateEvent> listener,
                                                Consumer<ConnectionState> onState) {
        onState.accept(ConnectionState.CONNECTED);
        counterListeners.computeIfAbsent(cacheId, k -> new CopyOnWriteArrayList<>()).add(listener);
        final String cid = UUID.randomUUID().toString();
        final SubRegistration registration = new SubRegistration(cid, cacheId, true, sendSnapshot, SubscriptionMode.FULL, null, onState);
        subscriptions.add(registration);
        final CompletableFuture<Void> ack = new CompletableFuture<>();
        pendingSubscribeAcks.put(cid, ack);
        offer(() -> gatewayClient.subscribe(cid, List.of(cacheId), sendSnapshot, true, SubscriptionMode.FULL, null), null);
        awaitSubscribeAck(cid, ack);
        return new GatewaySubscription(cacheId, true, () -> {
            removeListener(counterListeners, cacheId, listener);
            subscriptions.remove(registration);
            offer(() -> gatewayClient.unsubscribe(UUID.randomUUID().toString(), cacheId, true), null);
        });
    }

    // ------------------------------------------------------------------ connection monitor / reconnect

    /**
     * Periodically checks gateway liveness and drives reconnection. Runs on the single-threaded
     * {@code timeouts} scheduler.
     * <p>
     * Once the client has connected at least once, a subsequent loss of connectivity (both the request
     * publication and response subscription go unconnected — in Aeron this follows the image-liveness
     * timeout) triggers: failing all in-flight requests, requesting the agent rebuild the
     * publication/subscription, and — because the gateway recreates each client's response publication
     * lazily on the first request — firing warmup probes until the connection is re-established. On
     * recovery, active subscriptions are replayed so streaming resumes.
     */
    private void monitorConnection() {
        try {
            if (gatewayClient.isConnected()) {
                everConnected = true;
                if (reconnecting) {
                    reconnecting = false;
                    reconnectAttempts = 0;
                    nextWarmupProbeAtNanos = 0L;
                    notifyState(ConnectionState.CONNECTED);
                    resubscribeAll();
                }
                return;
            }
            // Not connected. The initial connect is driven by the caller (awaitConnected); only react to
            // the loss of a previously established connection.
            if (!everConnected) {
                return;
            }
            if (!reconnecting) {
                reconnecting = true;
                failAllPending(new IllegalStateException("gateway connection lost; reconnecting"));
                notifyState(ConnectionState.DISCONNECTED);
                gatewayClient.requestReconnect();
            }
            // Prompt the gateway to (re)create our response publication so the response subscription
            // reconnects (mirrors awaitConnected's warmup). The probe cadence is a full-jitter backoff
            // so many clients that lost the same gateway at once do not all probe on the same tick and
            // re-storm it; the liveness check above keeps running at the full monitor cadence, so
            // recovery is still observed promptly once the gateway returns.
            if (gatewayClient.isReadyToSend() && System.nanoTime() >= nextWarmupProbeAtNanos) {
                nextWarmupProbeAtNanos = System.nanoTime()
                        + TimeUnit.MILLISECONDS.toNanos(nextWarmupBackoffMillis());
                gatewayClient.getStats("connection-warmup");
            }
        } catch (Throwable t) {
            // Never let the monitor task die; it must keep running for the client's lifetime.
            LOG.log(System.Logger.Level.WARNING, "Connection monitor iteration failed", t);
        }
    }

    private void notifyState(ConnectionState state) {
        for (SubRegistration reg : subscriptions) {
            try {
                reg.onState.accept(state);
            } catch (RuntimeException e) {
                LOG.log(System.Logger.Level.WARNING, "Connection state listener failed", e);
            }
        }
    }

    /**
     * Whether an update is part of a hydration snapshot. Those are stamped with the id of the subscription
     * that asked for them, and live updates with the id of the command that caused them.
     */
    private boolean isSnapshot(boolean counters, String cacheId, String correlationId) {
        for (SubRegistration reg : subscriptions) {
            if (reg.counters == counters && reg.correlationId.equals(correlationId) && reg.cacheId.equals(cacheId)) {
                return true;
            }
        }
        return false;
    }

    /**
     * Re-send a subscribe frame for every active subscription, reusing each subscription's original
     * correlationId and parameters, so streaming resumes after a reconnect. Fire-and-forget: the
     * gateway's ack (if any) has no pending barrier and is ignored.
     */
    private void resubscribeAll() {
        for (SubRegistration reg : subscriptions) {
            offer(() -> gatewayClient.subscribe(reg.correlationId, List.of(reg.cacheId),
                    reg.sendSnapshot, reg.counters, reg.mode, reg.key), null);
        }
    }

    /**
     * Full-jitter capped exponential backoff for the warmup probe: a uniform random delay in
     * {@code [0, min(cap, base*2^attempt)]}, advancing the attempt counter. Called only on the
     * single-threaded {@code timeouts} scheduler, so the counter needs no synchronization.
     */
    private long nextWarmupBackoffMillis() {
        final int attempt = Math.min(reconnectAttempts, 20);
        reconnectAttempts = attempt + 1;
        final long window = Math.min(RECONNECT_BACKOFF_CAP_MS, RECONNECT_BACKOFF_BASE_MS << attempt);
        return ThreadLocalRandom.current().nextLong(window + 1);
    }

    // --- Transport-neutral subscriptions (CacheTransport) ---

    @Override
    public AutoCloseable subscribeCacheUpdates(String cacheId, boolean hydrate, Consumer<CacheUpdateEvent> listener,
                                               Consumer<ConnectionState> onState) {
        return subscribe(cacheId, hydrate, SubscriptionMode.FULL, null, listener, onState);
    }

    @Override
    public AutoCloseable subscribeCacheUpdates(String cacheId, boolean hydrate, Consumer<CacheUpdateEvent> listener) {
        return subscribe(cacheId, hydrate, listener);
    }

    @Override
    public AutoCloseable subscribeCounterUpdates(String cacheId, boolean hydrate, Consumer<CounterUpdateEvent> listener,
                                               Consumer<ConnectionState> onState) {
        return subscribeCounter(cacheId, hydrate, listener, onState);
    }

    @Override
    public AutoCloseable subscribeCounterUpdates(String cacheId, boolean hydrate, Consumer<CounterUpdateEvent> listener) {
        return subscribeCounter(cacheId, hydrate, listener);
    }

    // ------------------------------------------------------------------ lifecycle

    @Override
    public void close() {
        timeouts.shutdownNow();
        CloseHelper.quietClose(agentRunner);
        if (ownsAeron) {
            CloseHelper.quietClose(aeron);
        }
        failAllPending(new IllegalStateException("AeronGatewayClient closed"));
    }

    // ------------------------------------------------------------------ internals

    /** Maps a decoded gateway command response onto a response model of type {@code T}. */
    @FunctionalInterface
    private interface ResponseMapper<T> {
        T map(OperationStatus status, String cacheId, String key, String value);
    }

    private record PendingCommand<T>(CompletableFuture<T> future, ResponseMapper<T> mapper) {
    }

    /** An active subscription's parameters, retained so it can be replayed after a reconnect. */
    private record SubRegistration(String correlationId, String cacheId, boolean counters,
                                   boolean sendSnapshot, SubscriptionMode mode, String key,
                                   Consumer<ConnectionState> onState) {
    }

    private final class EntriesAccumulator {
        final CompletableFuture<GetCacheResponse> future;
        final List<CacheItem> items = new ArrayList<>();
        volatile String cacheId;
        volatile OperationStatus status;
        // Content hash of the cache: the running hash on earlier batches, the full hash on the final
        // (end-of-batch) frame (mirrors the gateway's GatewayEntries.hash).
        volatile long hash;

        EntriesAccumulator(CompletableFuture<GetCacheResponse> future) {
            this.future = future;
        }
    }

    private final class CounterEntriesAccumulator {
        final CompletableFuture<GetCountersResponse> future;
        final List<CounterItem> items = new ArrayList<>();
        volatile String cacheId;
        volatile OperationStatus status;
        // Content hash of the counter cache: the running hash on earlier batches, the full hash on the
        // final (end-of-batch) frame (mirrors the gateway's GatewayEntries.hash).
        volatile long hash;

        CounterEntriesAccumulator(CompletableFuture<GetCountersResponse> future) {
            this.future = future;
        }
    }

    private final class StatsAccumulator {
        final CompletableFuture<List<GatewayStat>> future;
        final List<GatewayStat> stats = new ArrayList<>();

        StatsAccumulator(CompletableFuture<List<GatewayStat>> future) {
            this.future = future;
        }
    }

    private final class TimersAccumulator {
        final CompletableFuture<List<TimerInfo>> future;
        final List<TimerInfo> timers = new ArrayList<>();

        TimersAccumulator(CompletableFuture<List<TimerInfo>> future) {
            this.future = future;
        }
    }

    private final class BulkAccumulator {
        final CompletableFuture<BulkCacheOpsResponse> future;
        final List<CacheOperationResponse> operations = new ArrayList<>();

        BulkAccumulator(CompletableFuture<BulkCacheOpsResponse> future) {
            this.future = future;
        }
    }

    private <T> CompletableFuture<T> command(java.util.function.Function<String, Long> send, ResponseMapper<T> mapper) {
        final String cid = UUID.randomUUID().toString();
        final CompletableFuture<T> future = new CompletableFuture<>();
        pendingCommands.put(cid, new PendingCommand<>(future, mapper));
        scheduleTimeout(cid, future);
        offer(() -> send.apply(cid), future);
        return future;
    }

    /**
     * Offer a request frame to the gateway client, retrying briefly on ring-buffer backpressure. If the
     * offer never succeeds within the request timeout, the future (if any) is failed.
     */
    private void offer(java.util.function.LongSupplier send, CompletableFuture<?> future) {
        final long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(requestTimeoutMs);
        while (true) {
            if (send.getAsLong() != Aeron.NULL_VALUE) {
                return;
            }
            if (System.nanoTime() > deadline) {
                if (future != null) {
                    future.completeExceptionally(new TimeoutException("Timed out enqueuing request (backpressure)"));
                }
                return;
            }
            LockSupport.parkNanos(TimeUnit.MICROSECONDS.toNanos(100));
        }
    }

    private void scheduleTimeout(String correlationId, CompletableFuture<?> future) {
        timeouts.schedule(() -> {
            if (!future.isDone()) {
                pendingCommands.remove(correlationId);
                pendingEntries.remove(correlationId);
                pendingCounterEntries.remove(correlationId);
                pendingHash.remove(correlationId);
                pendingStats.remove(correlationId);
                pendingTimers.remove(correlationId);
                pendingBulk.remove(correlationId);
                future.completeExceptionally(new TimeoutException("Gateway request timed out: " + correlationId));
            }
        }, requestTimeoutMs, TimeUnit.MILLISECONDS);
    }

    /**
     * Best-effort wait for a subscribe acknowledgement, up to the request timeout. On timeout (or any
     * other failure) a warning is logged and control returns so the subscription proceeds regardless —
     * graceful for gateways that do not emit a {@code GatewaySubscribeAck}.
     */
    private void awaitSubscribeAck(String correlationId, CompletableFuture<Void> ack) {
        try {
            ack.get(requestTimeoutMs, TimeUnit.MILLISECONDS);
        } catch (TimeoutException e) {
            LOG.log(System.Logger.Level.WARNING,
                    "No subscribe ack received for {0} within {1}ms; proceeding", correlationId, requestTimeoutMs);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        } catch (java.util.concurrent.ExecutionException e) {
            // Barrier failed (e.g. client closed); proceed regardless.
        } finally {
            pendingSubscribeAcks.remove(correlationId);
        }
    }

    private <T> T await(CompletableFuture<T> future) throws Exception {
        try {
            return future.get(requestTimeoutMs * 2, TimeUnit.MILLISECONDS);
        } catch (java.util.concurrent.ExecutionException e) {
            final Throwable cause = e.getCause();
            if (cause instanceof Exception ex) {
                throw ex;
            }
            throw e;
        }
    }

    private static <E> void removeListener(Map<String, List<E>> map, String cacheId, E listener) {
        final List<E> list = map.get(cacheId);
        if (list != null) {
            list.remove(listener);
            if (list.isEmpty()) {
                map.remove(cacheId, list);
            }
        }
    }

    private void failAllPending(Throwable cause) {
        pendingCommands.values().forEach(p -> p.future().completeExceptionally(cause));
        pendingCommands.clear();
        pendingEntries.values().forEach(a -> a.future.completeExceptionally(cause));
        pendingEntries.clear();
        pendingCounterEntries.values().forEach(a -> a.future.completeExceptionally(cause));
        pendingCounterEntries.clear();
        pendingHash.values().forEach(f -> f.completeExceptionally(cause));
        pendingHash.clear();
        pendingStats.values().forEach(a -> a.future.completeExceptionally(cause));
        pendingStats.clear();
        pendingTimers.values().forEach(a -> a.future.completeExceptionally(cause));
        pendingTimers.clear();
        pendingBulk.values().forEach(a -> a.future.completeExceptionally(cause));
        pendingBulk.clear();
        pendingSubscribeAcks.values().forEach(f -> f.completeExceptionally(cause));
        pendingSubscribeAcks.clear();
    }

    private static ThreadFactory daemonFactory(String name) {
        return r -> {
            final Thread t = new Thread(r, name);
            t.setDaemon(true);
            return t;
        };
    }

    // ------------------------------------------------------------------ response model builders

    private static CreateResponse createResponse(String cacheId, OperationStatus status) {
        final CreateResponse r = new CreateResponse();
        r.setCacheId(cacheId);
        r.setOperationStatus(status.name());
        return r;
    }

    private static PutItemResponse putItemResponse(String cacheId, String key, OperationStatus status) {
        final PutItemResponse r = new PutItemResponse();
        r.setCacheId(cacheId);
        r.setKey(key);
        r.setStatus(status.name());
        r.setOperationStatus(status.name());
        return r;
    }

    private static GetItemResponse getItemResponse(String cacheId, String key, String value, OperationStatus status) {
        final GetItemResponse r = new GetItemResponse();
        r.setCacheId(cacheId);
        r.setKey(key);
        r.setValue(value);
        r.setOperationStatus(status.name());
        return r;
    }

    private static DeleteItemResponse deleteItemResponse(String cacheId, String key, OperationStatus status) {
        final DeleteItemResponse r = new DeleteItemResponse();
        r.setCacheId(cacheId);
        r.setKey(key);
        r.setOperationStatus(status.name());
        return r;
    }

    private static PatchItemResponse patchItemResponse(String cacheId, String key, OperationStatus status) {
        final PatchItemResponse r = new PatchItemResponse();
        r.setCacheId(cacheId);
        r.setKey(key);
        r.setOperationStatus(status.name());
        return r;
    }

    private static CancelItemRemovalResponse cancelItemRemovalResponse(String cacheId, String key, OperationStatus status) {
        final CancelItemRemovalResponse r = new CancelItemRemovalResponse();
        r.setCacheId(cacheId);
        r.setKey(key);
        r.setOperationStatus(status.name());
        return r;
    }

    /** Parse a gateway counter-entry value (the long rendered as a string) back to its numeric value. */
    private static long parseCounterValue(String value) {
        if (value == null || value.isEmpty()) {
            return 0L;
        }
        try {
            return Long.parseLong(value.trim());
        } catch (NumberFormatException e) {
            return 0L;
        }
    }

    private static DeleteCacheResponse deleteCacheResponse(String cacheId, OperationStatus status) {
        final DeleteCacheResponse r = new DeleteCacheResponse();
        r.setCacheId(cacheId);
        r.setOperationStatus(status.name());
        return r;
    }

    private static ClearCacheResponse clearCacheResponse(String cacheId, OperationStatus status) {
        final ClearCacheResponse r = new ClearCacheResponse();
        r.setCacheId(cacheId);
        r.setOperationStatus(status.name());
        return r;
    }

    private static CounterResponse counterResponse(String cacheId, String key, String value, OperationStatus status) {
        final CounterResponse r = new CounterResponse();
        r.setCacheId(cacheId);
        r.setKey(key);
        r.setValue(parseLong(value));
        r.setOperationStatus(status.name());
        return r;
    }

    private static long parseLong(String value) {
        if (value == null || value.isEmpty()) {
            return 0L;
        }
        try {
            return Long.parseLong(value);
        } catch (NumberFormatException e) {
            return 0L;
        }
    }

    // ------------------------------------------------------------------ listener dispatch

    /**
     * Dispatches gateway frames (on the agent thread) to the pending futures and subscription listeners.
     */
    private final class DispatchingListener implements GatewayClientListener {

        @Override
        @SuppressWarnings("unchecked")
        public void onCommandResponse(String correlationId, OperationStatus status, String cacheId, String key, String value) {
            final PendingCommand<?> pending = pendingCommands.remove(correlationId);
            if (pending == null) {
                return;
            }
            try {
                final Object result = ((ResponseMapper<Object>) pending.mapper()).map(status, cacheId, key, value);
                ((CompletableFuture<Object>) pending.future()).complete(result);
            } catch (Exception e) {
                pending.future().completeExceptionally(e);
            }
        }

        @Override
        public void onEntries(String correlationId, OperationStatus status, String cacheId, Map<String, String> items, boolean endOfBatch, long hash) {
            final EntriesAccumulator acc = pendingEntries.get(correlationId);
            if (acc != null) {
                acc.status = status;
                acc.cacheId = cacheId;
                acc.hash = hash;
                items.forEach((k, v) -> acc.items.add(new CacheItem(k, v)));
                if (endOfBatch) {
                    pendingEntries.remove(correlationId);
                    final GetCacheResponse response = new GetCacheResponse();
                    response.setCacheId(cacheId);
                    response.setOperationStatus(status.name());
                    response.setItems(acc.items);
                    response.setHash(acc.hash);
                    acc.future.complete(response);
                }
                return;
            }
            // Counter caches stream their entries through the same GatewayEntries frame; route them to
            // the pending getCounterItems request, parsing each value as the counter's long.
            final CounterEntriesAccumulator counterAcc = pendingCounterEntries.get(correlationId);
            if (counterAcc == null) {
                return;
            }
            counterAcc.status = status;
            counterAcc.cacheId = cacheId;
            counterAcc.hash = hash;
            items.forEach((k, v) -> counterAcc.items.add(new CounterItem(k, parseCounterValue(v))));
            if (endOfBatch) {
                pendingCounterEntries.remove(correlationId);
                final GetCountersResponse response = new GetCountersResponse();
                response.setCacheId(cacheId);
                response.setOperationStatus(status.name());
                response.setItems(counterAcc.items);
                response.setHash(counterAcc.hash);
                counterAcc.future.complete(response);
            }
        }

        @Override
        public void onHash(String correlationId, OperationStatus status, String cacheId, long hash) {
            final CompletableFuture<GetCacheHashResponse> future = pendingHash.remove(correlationId);
            if (future == null) {
                return;
            }
            final GetCacheHashResponse response = new GetCacheHashResponse();
            response.setCacheId(cacheId);
            response.setOperationStatus(status.name());
            response.setHash(hash);
            future.complete(response);
        }

        @Override
        public void onStats(String correlationId, OperationStatus status, List<GatewayStat> stats, boolean endOfBatch) {
            final StatsAccumulator acc = pendingStats.get(correlationId);
            if (acc == null) {
                return;
            }
            acc.stats.addAll(stats);
            if (endOfBatch) {
                pendingStats.remove(correlationId);
                acc.future.complete(acc.stats);
            }
        }

        @Override
        public void onTimers(String correlationId, OperationStatus status, List<TimerInfo> timers, boolean endOfBatch) {
            final TimersAccumulator acc = pendingTimers.get(correlationId);
            if (acc == null) {
                return;
            }
            acc.timers.addAll(timers);
            if (endOfBatch) {
                pendingTimers.remove(correlationId);
                acc.future.complete(acc.timers);
            }
        }

        @Override
        public void onStreamUpdate(String correlationId, UpdateEventType eventType, String cacheId, String key, String value) {
            final List<Consumer<CacheUpdateEvent>> cacheSubs = cacheListeners.get(cacheId);
            if (cacheSubs != null && !cacheSubs.isEmpty()) {
                final CacheUpdateEvent event = new CacheUpdateEvent();
                event.setCacheId(cacheId);
                event.setEventType(eventType.name());
                event.setItemKey(key);
                event.setItemValue(value);
                event.setRequestId(correlationId);
                event.setSnapshot(isSnapshot(false, cacheId, correlationId));
                for (Consumer<CacheUpdateEvent> sub : cacheSubs) {
                    sub.accept(event);
                }
            }
            final List<Consumer<CounterUpdateEvent>> counterSubs = counterListeners.get(cacheId);
            if (counterSubs != null && !counterSubs.isEmpty()) {
                final CounterUpdateEvent event = new CounterUpdateEvent();
                event.setCacheId(cacheId);
                event.setEventType(eventType.name());
                event.setItemKey(key);
                event.setItemValue(value == null || value.isEmpty() ? null : parseLong(value));
                event.setRequestId(correlationId);
                event.setSnapshot(isSnapshot(true, cacheId, correlationId));
                for (Consumer<CounterUpdateEvent> sub : counterSubs) {
                    sub.accept(event);
                }
            }
        }

        @Override
        public void onSubscribeAck(String correlationId, OperationStatus status, List<String> cacheIds) {
            final CompletableFuture<Void> ack = pendingSubscribeAcks.remove(correlationId);
            if (ack != null) {
                ack.complete(null);
            }
        }

        @Override
        public void onBulkResponse(String correlationId, List<CacheOperationResponse> operations, boolean endOfBatch) {
            final BulkAccumulator acc = pendingBulk.get(correlationId);
            if (acc == null) {
                return;
            }
            acc.operations.addAll(operations);
            if (endOfBatch) {
                pendingBulk.remove(correlationId);
                final BulkCacheOpsResponse response = new BulkCacheOpsResponse();
                response.setOperationResponses(new ArrayList<>(acc.operations));
                acc.future.complete(response);
            }
        }

        @Override
        public void onError(String correlationId, OperationStatus status, String message) {
            final GatewayException error = new GatewayException(status, message);
            final PendingCommand<?> pending = pendingCommands.remove(correlationId);
            if (pending != null) {
                pending.future().completeExceptionally(error);
                return;
            }
            final EntriesAccumulator entries = pendingEntries.remove(correlationId);
            if (entries != null) {
                entries.future.completeExceptionally(error);
                return;
            }
            final CounterEntriesAccumulator counterEntries = pendingCounterEntries.remove(correlationId);
            if (counterEntries != null) {
                counterEntries.future.completeExceptionally(error);
                return;
            }
            final StatsAccumulator stats = pendingStats.remove(correlationId);
            if (stats != null) {
                stats.future.completeExceptionally(error);
                return;
            }
            final TimersAccumulator timers = pendingTimers.remove(correlationId);
            if (timers != null) {
                timers.future.completeExceptionally(error);
                return;
            }
            final BulkAccumulator bulk = pendingBulk.remove(correlationId);
            if (bulk != null) {
                bulk.future.completeExceptionally(error);
                return;
            }
            final CompletableFuture<Void> ack = pendingSubscribeAcks.remove(correlationId);
            if (ack != null) {
                ack.completeExceptionally(error);
            }
        }
    }
}
