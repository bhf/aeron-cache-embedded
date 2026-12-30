import { EmbeddedAeronCache } from './embedded_cache';
import { EmbeddedCounterCache } from './embedded_counter_cache';
import { EmbeddedObjectCache } from './embedded_object_cache';
import {
    CreateResponse,
    PutItemResponse,
    GetItemResponse,
    DeleteItemResponse,
    DeleteCacheResponse,
    CacheUpdateEvent,
    GetCacheResponse,
    ClearCacheResponse,
    BulkCacheOpsRequest,
    BulkCacheOpsResponse,
    CounterResponse,
    CounterUpdateEvent,
    PatchItemResponse,
    CancelItemRemovalResponse,
    CacheDetails,
    CacheStatsResponse,
    GetCountersResponse,
    GetTimersResponse,
    GetCacheHashResponse
} from './models';
import { ConnectionStatus, nextReconnectDelayMs } from './reconnect';

export type { ConnectionStatus } from './reconnect';
export { EmbeddedAeronCache };
export { EmbeddedCounterCache };
export { EmbeddedObjectCache };
export type { JsonObject } from './embedded_object_cache';
export { AeronBidiClient, BidiError } from './bidi';
export type { BidiSubscription, WsOp, SubscriptionMode } from './bidi';
export * from './models';

export class AeronCacheClient {
    private baseUrl: string;
    private wsUrl: string;

    constructor(baseUrl: string, wsUrl: string) {
        // Trim a trailing slash off the HTTP base URL so a caller-supplied "http://host:8080/"
        // does not produce "//api/v1/..." paths (the WS URL is already trimmed at its use sites).
        this.baseUrl = baseUrl.replace(/\/+$/, '');
        this.wsUrl = wsUrl;
    }

    // Note: TypeScript/JavaScript is inherently asynchronous for Network I/O.
    // Sync operations are not supported in standard environment without blocking the event loop.
    // Providing Async methods.

    async createCache(cacheId: string): Promise<CreateResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/cache/${cacheId}`, {
            method: 'PUT'
        });
        return this.handleResponse(response);
    }

    async putItem(cacheId: string, key: string, value: string): Promise<PutItemResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/cache/${cacheId}`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ key, value })
        });
        return this.handleResponse(response);
    }

    async putTimedItem(cacheId: string, key: string, value: string, ttl: number): Promise<PutItemResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/cache/timed/${cacheId}`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ key, value, ttl })
        });
        return this.handleResponse(response);
    }

    async getItem(cacheId: string, key: string): Promise<GetItemResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/cache/${cacheId}/${key}`);
        return this.handleResponse(response);
    }

    async deleteItem(cacheId: string, key: string): Promise<DeleteItemResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/cache/${cacheId}/${key}`, {
            method: 'DELETE'
        });
        return this.handleResponse(response);
    }

    
    async getCacheItems(cacheId: string): Promise<GetCacheResponse> {
        const url = `${this.baseUrl}/api/v1/cache/${cacheId}`;
        const response = await fetch(url);
        
        if (!response.ok && response.status !== 404 && response.status !== 400) {
            throw new Error(`Http Error: ${response.status}`);
        }
        
        return response.json();
    }

    async getCacheHash(cacheId: string): Promise<GetCacheHashResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/cache/hash/${cacheId}`);
        return this.handleResponse(response);
    }

    async clearCache(cacheId: string): Promise<ClearCacheResponse> {
        const url = `${this.baseUrl}/api/v1/cache/${cacheId}`;
        const response = await fetch(url, { method: 'PATCH' });
        
        if (!response.ok && response.status !== 404 && response.status !== 400) {
            throw new Error(`Http Error: ${response.status}`);
        }
        
        return response.json();
    }

    async deleteCache(cacheId: string): Promise<DeleteCacheResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/cache/${cacheId}`, {
            method: 'DELETE'
        });
        return this.handleResponse(response);
    }

    async bulkOps(request: BulkCacheOpsRequest): Promise<BulkCacheOpsResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/cache/bulkops`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(request)
        });
        return this.handleResponse(response);
    }

    // --- Additional Cache Operations ---

    async patchItem(cacheId: string, key: string, value: string): Promise<PatchItemResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/cache/${cacheId}/${key}`, {
            method: 'PATCH',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ value })
        });
        return this.handleResponse(response);
    }

    async cancelItemRemoval(cacheId: string, key: string): Promise<CancelItemRemovalResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/cache/${cacheId}/${key}/cancel-removal`, {
            method: 'POST'
        });
        return this.handleResponse(response);
    }

    async getCaches(): Promise<CacheDetails[]> {
        const response = await fetch(`${this.baseUrl}/api/v1/caches`);
        return this.handleResponse(response);
    }

    async getStats(): Promise<CacheStatsResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/stats`);
        return this.handleResponse(response);
    }

    /** Get all pending TTL removal timers across caches and counter caches. */
    async getTimers(): Promise<GetTimersResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/timers`);
        return this.handleResponse(response);
    }

    getCache(cacheId: string): EmbeddedAeronCache {
        return new EmbeddedAeronCache(this, cacheId);
    }

    getObjectCache(cacheId: string): EmbeddedObjectCache {
        return new EmbeddedObjectCache(this, cacheId);
    }

    // --- Counter Operations ---

    async createCounterCache(cacheId: string): Promise<CreateResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/counters/${cacheId}`, {
            method: 'PUT'
        });
        return this.handleResponse(response);
    }

    async putCounter(cacheId: string, key: string, value: number): Promise<PutItemResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/counters/${cacheId}`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ key, value })
        });
        return this.handleResponse(response);
    }

    async putTimedCounter(cacheId: string, key: string, value: number, ttl: number): Promise<PutItemResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/counters/timed/${cacheId}`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ key, value, ttl })
        });
        return this.handleResponse(response);
    }

    async getCounter(cacheId: string, key: string): Promise<CounterResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/counters/${cacheId}/${key}`);
        return this.handleResponse(response);
    }

    async deleteCounter(cacheId: string, key: string): Promise<DeleteItemResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/counters/${cacheId}/${key}`, {
            method: 'DELETE'
        });
        return this.handleResponse(response);
    }

    async deleteCounterCache(cacheId: string): Promise<DeleteCacheResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/counters/${cacheId}`, {
            method: 'DELETE'
        });
        return this.handleResponse(response);
    }

    async incrementCounter(cacheId: string, key: string, amount: number): Promise<CounterResponse> {
        return this.counterAmountOp('increment', cacheId, key, amount);
    }

    async decrementCounter(cacheId: string, key: string, amount: number): Promise<CounterResponse> {
        return this.counterAmountOp('decrement', cacheId, key, amount);
    }

    private async counterAmountOp(op: string, cacheId: string, key: string, amount: number): Promise<CounterResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/counters/${op}/${cacheId}`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ key, amount })
        });
        return this.handleResponse(response);
    }

    async setCounter(cacheId: string, key: string, value: number): Promise<CounterResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/counters/set/${cacheId}`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ key, value })
        });
        return this.handleResponse(response);
    }

    // --- Additional Counter Operations ---

    async getCounterItems(cacheId: string): Promise<GetCountersResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/counters/${cacheId}`);
        return this.handleResponse(response);
    }

    async clearCounterCache(cacheId: string): Promise<ClearCacheResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/counters/${cacheId}`, {
            method: 'PATCH'
        });
        return this.handleResponse(response);
    }

    async cancelCounterItemRemoval(cacheId: string, key: string): Promise<CancelItemRemovalResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/counters/${cacheId}/${key}/cancel-removal`, {
            method: 'POST'
        });
        return this.handleResponse(response);
    }

    async getCounterCacheHash(cacheId: string): Promise<GetCacheHashResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/counters/hash/${cacheId}`);
        return this.handleResponse(response);
    }

    async getCounterCaches(): Promise<CacheDetails[]> {
        const response = await fetch(`${this.baseUrl}/api/v1/counters-caches`);
        return this.handleResponse(response);
    }

    async getCounterStats(): Promise<CacheStatsResponse> {
        const response = await fetch(`${this.baseUrl}/api/v1/counters-stats`);
        return this.handleResponse(response);
    }

    getCounterCache(cacheId: string): EmbeddedCounterCache {
        return new EmbeddedCounterCache(this, cacheId);
    }

    /**
     * Build the optional WebSocket query string for key filters and subscription mode.
     * Mirrors the Python client's `_ws_query`. Each provided value is URL-encoded and only
     * the params that are supplied are included.
     * @param keys Optional comma-separated key filters; each token is `cacheId:key` or a bare `key`.
     * @param mode Optional subscription mode, `'full'` (default) or `'patch'` (cache-only).
     */
    static wsQuery(keys?: string, mode?: 'full' | 'patch'): string {
        const parts: string[] = [];
        if (keys !== undefined && keys !== null) {
            parts.push(`keys=${encodeURIComponent(keys)}`);
        }
        if (mode !== undefined && mode !== null) {
            parts.push(`mode=${encodeURIComponent(mode)}`);
        }
        return parts.length ? `?${parts.join('&')}` : '';
    }

    /**
     * Subscribe to updates for one or more caches.
     * @param keys Optional key filter(s) — a comma-separated string of `cacheId:key` / bare `key` tokens.
     * @param mode Optional subscription mode, `'full'` (default, ADD_ITEM events) or `'patch'`
     *   (only changed fields, PATCH_ITEM events).
     */
    subscribe(
        cacheIds: string,
        onMessage: (data: CacheUpdateEvent) => void,
        onError?: (err: any) => void,
        onStatusChange?: (status: ConnectionStatus) => void,
        hydrate: boolean = false,
        keys?: string,
        mode?: 'full' | 'patch'
    ): { close: () => void } {
        const prefix = hydrate ?
            (cacheIds.includes(',') ? '/api/ws/v1/caches/hydrate' : '/api/ws/v1/cache/hydrate') :
            (cacheIds.includes(',') ? '/api/ws/v1/caches' : '/api/ws/v1/cache');
        const query = AeronCacheClient.wsQuery(keys, mode);
        return this.openSocket<CacheUpdateEvent>(`${prefix}/${cacheIds}${query}`, onMessage, onError, onStatusChange);
    }

    /**
     * Subscribe to updates for one or more counter caches.
     * @param keys Optional key filter(s) — a comma-separated string of `cacheId:key` / bare `key` tokens.
     *   (Patch `mode` is cache-only and is not supported for counter subscriptions.)
     */
    subscribeCounter(
        cacheIds: string,
        onMessage: (data: CounterUpdateEvent) => void,
        onError?: (err: any) => void,
        onStatusChange?: (status: ConnectionStatus) => void,
        hydrate: boolean = false,
        keys?: string
    ): { close: () => void } {
        const prefix = hydrate ?
            (cacheIds.includes(',') ? '/api/ws/v1/counters/hydrate' : '/api/ws/v1/counter/hydrate') :
            (cacheIds.includes(',') ? '/api/ws/v1/counters' : '/api/ws/v1/counter');
        const query = AeronCacheClient.wsQuery(keys);
        return this.openSocket<CounterUpdateEvent>(`${prefix}/${cacheIds}${query}`, onMessage, onError, onStatusChange);
    }

    private openSocket<T extends { requestId: string; snapshot?: boolean }>(
        path: string,
        onMessage: (data: T) => void,
        onError?: (err: any) => void,
        onStatusChange?: (status: ConnectionStatus) => void
    ): { close: () => void } {
        let ws: WebSocket | null = null;
        let isClosed = false;
        let reconnectTimeout: any = null;
        // Consecutive failed reconnects, driving the backoff window; reset to 0 once data arrives.
        let reconnectAttempts = 0;
        const wsUrl = `${this.wsUrl.replace(/\/$/, '')}${path}`;

        const connect = () => {
            if (isClosed) return;

            ws = new WebSocket(wsUrl);

            // Announced by the server's acknowledgement at the start of each connection.
            let subscriptionId: string | undefined;

            ws.onopen = () => {
                if (onStatusChange) onStatusChange('Connected');
            };

            ws.onmessage = (event) => {
                // Reset on data rather than on connecting, so a server that accepts and then drops connections
                // is still backed off from.
                reconnectAttempts = 0;
                try {
                    const data = JSON.parse(event.data);
                    if (data.type === 'subscribed') {
                        subscriptionId = data.requestId;
                        return;
                    }
                    // Snapshot entries carry the subscription's own id; live updates carry the id of the
                    // request that caused them.
                    data.snapshot = subscriptionId !== undefined && data.requestId === subscriptionId;
                    onMessage(data as T);
                } catch (e) {
                    if (onError) onError(e);
                }
            };

            ws.onerror = (err) => {
                if (onError) onError(err);
            };

            ws.onclose = () => {
                if (onStatusChange) onStatusChange('Disconnected');
                if (!isClosed) {
                    reconnectTimeout = setTimeout(connect, nextReconnectDelayMs(reconnectAttempts++));
                }
            };
        };

        connect();

        return {
            close: () => {
                isClosed = true;
                if (reconnectTimeout) clearTimeout(reconnectTimeout);
                if (ws) ws.close();
            }
        };
    }

    private async handleResponse(response: Response): Promise<any> {
        const allowStatus = [200, 201, 400, 401, 404];
        if (!response.ok && !allowStatus.includes(response.status)) {
            throw new Error(`HTTP Error: ${response.status} ${response.statusText}`);
        }
        return response.json();
    }
}
