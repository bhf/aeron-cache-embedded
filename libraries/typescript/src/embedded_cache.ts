import { AeronCacheClient } from './index';
import { 
    PutItemResponse, 
    GetItemResponse, 
    DeleteItemResponse, 
    DeleteCacheResponse,
    CacheUpdateEvent
} from './models';
import { ConnectionStatus, SnapshotResync } from './reconnect';

export class EmbeddedAeronCache {
    private localCache: Map<string, string> = new Map();
    private resync = new SnapshotResync(this.localCache);

    constructor(private client: AeronCacheClient, private cacheId: string) {}

    get(key: string): string | undefined {
        this.resync.beforeRead();
        return this.localCache.get(key);
    }

    async put(key: string, value: string): Promise<PutItemResponse> {
        return this.client.putItem(this.cacheId, key, value);
    }

    async putTimed(key: string, value: string, ttl: number): Promise<PutItemResponse> {
        return this.client.putTimedItem(this.cacheId, key, value, ttl);
    }

    async getRemote(key: string): Promise<GetItemResponse> {
        return this.client.getItem(this.cacheId, key);
    }

    async delete(key: string): Promise<DeleteItemResponse> {
        return this.client.deleteItem(this.cacheId, key);
    }

    async clear(): Promise<DeleteCacheResponse> {
        return this.client.deleteCache(this.cacheId);
    }

    subscribe(
        onMessage: (data: CacheUpdateEvent) => void,
        onError?: (err: any) => void,
        onStatusChange?: (status: ConnectionStatus) => void,
        hydrate: boolean = false,
        keys?: string,
        mode?: 'full' | 'patch'
    ): { close: () => void } {
        if (mode && mode.toLowerCase() === 'patch') {
            throw new Error(
                'EmbeddedAeronCache does not support patch-mode subscriptions: PATCH_ITEM deltas cannot ' +
                'be merged into opaque string values. Use EmbeddedObjectCache instead.'
            );
        }
        const wrappedOnMessage = (data: CacheUpdateEvent) => {
            this.updateLocalCache(data);
            onMessage(data);
        };
        return this.client.subscribe(
            this.cacheId, wrappedOnMessage, onError,
            this.resync.statusCallback(hydrate, onStatusChange), hydrate, keys, mode
        );
    }

    private updateLocalCache(event: CacheUpdateEvent) {
        if (!event || !event.eventType) return;
        this.resync.beforeUpdate(event.snapshot);

        switch (event.eventType) {
            case 'ADD_ITEM':
                if (event.itemKey != null && event.itemValue != null) {
                    this.localCache.set(event.itemKey, event.itemValue);
                    this.resync.confirm(event.itemKey);
                }
                break;
            case 'PATCH_ITEM':
                // Intentionally ignored: PATCH_ITEM carries only the changed fields (a delta), so applying
                // it to this string mirror would overwrite the full stored value with the fragment and lose
                // the untouched fields. Use EmbeddedObjectCache, which deep-merges deltas, for patch mode.
                break;
            case 'REMOVE_ITEM':
                if (event.itemKey) {
                    this.localCache.delete(event.itemKey);
                }
                break;
            case 'CLEAR_CACHE':
            case 'DELETE_CACHE':
                this.localCache.clear();
                break;
        }
    }
}
