package com.bhf.aeroncache.client.gateway;

import com.bhf.aeroncache.gateway.messages.OperationStatus;
import com.bhf.aeroncache.gateway.messages.UpdateEventType;
import com.bhf.aeroncache.models.CacheOperationResponse;
import com.bhf.aeroncache.models.TimerInfo;

import java.util.List;
import java.util.Map;

/**
 * Callback interface for responses, streamed data and updates received by a {@link GatewayClient}.
 * <p>
 * All callbacks are invoked on the {@link GatewayClient}'s agent thread (the thread driving
 * {@link GatewayClient#doWork()}), so implementations must not block.
 */
public interface GatewayClientListener {

    /**
     * A response to a request/response command (create/add/get-entry/clear/delete/remove/counter ops).
     */
    void onCommandResponse(String correlationId, OperationStatus status, String cacheId, String key, String value);

    /**
     * A batch of entries streamed in response to a getEntries command. Entries arrive in one or more
     * batches; the final batch carries {@code endOfBatch=true}. Accumulate across invocations with the
     * same {@code correlationId} until an end-of-batch frame. {@code hash} carries the cache's content
     * hash: the running hash on earlier batches, the full hash on the final (end-of-batch) frame.
     */
    void onEntries(String correlationId, OperationStatus status, String cacheId, Map<String, String> items, boolean endOfBatch, long hash);

    /**
     * A batch of cache stats streamed in response to a getStats command.
     */
    void onStats(String correlationId, OperationStatus status, List<GatewayStat> stats, boolean endOfBatch);

    /**
     * A batch of pending TTL removal timers streamed in response to a getTimers command. Timers arrive
     * in one or more batches; the final batch carries {@code endOfBatch=true}. Accumulate across
     * invocations with the same {@code correlationId} until an end-of-batch frame. Default no-op so
     * implementations that do not issue getTimers requests are unaffected.
     */
    default void onTimers(String correlationId, OperationStatus status, List<TimerInfo> timers, boolean endOfBatch) {
    }

    /**
     * A streaming cache update pushed to a subscribed client.
     */
    void onStreamUpdate(String correlationId, UpdateEventType eventType, String cacheId, String key, String value);

    /**
     * An error correlated to a request.
     */
    void onError(String correlationId, OperationStatus status, String message);

    /**
     * Acknowledgement that a subscription is live (the cluster has registered it and updates for the
     * requested caches will now be delivered). Emitted once per subscribe request. Default no-op so
     * implementations that do not care about the ack barrier are unaffected.
     */
    default void onSubscribeAck(String correlationId, OperationStatus status, List<String> cacheIds) {
    }

    /**
     * A batch of bulk-operation results, carrying one result per requested operation in request order.
     * Results arrive in one or more batches; the final batch carries {@code endOfBatch=true}. Accumulate
     * across invocations with the same {@code correlationId} until an end-of-batch frame. Default no-op so
     * implementations that do not issue bulk requests are unaffected.
     */
    default void onBulkResponse(String correlationId, List<CacheOperationResponse> operations, boolean endOfBatch) {
    }

    /**
     * The content hash of a cache (or counter cache), in response to a getCacheHash command. A single
     * frame correlated via {@code correlationId}. Default no-op so implementations that do not issue
     * getCacheHash requests are unaffected.
     */
    default void onHash(String correlationId, OperationStatus status, String cacheId, long hash) {
    }
}
