import { AeronBidiClient } from './bidi';
import { CacheOperationRequest, CacheUpdateEvent, CounterUpdateEvent } from './models';

const baseUrl = process.env.AERON_CACHE_BASE_URL;
let wsUrl = process.env.AERON_CACHE_WS_URL;

const shouldRun = !!baseUrl;
if (shouldRun && !wsUrl) {
    wsUrl = baseUrl!.replace('http://', 'ws://').replace('https://', 'wss://');
}

const rid = () => Math.random().toString(36).substring(2, 10);

(shouldRun ? describe : describe.skip)('AeronBidiClient Integration', () => {
    let client: AeronBidiClient;

    beforeAll(async () => {
        client = new AeronBidiClient(wsUrl!);
        await client.connect();
    });

    afterAll(async () => {
        await client.close();
    });

    it('cache lifecycle', async () => {
        const cacheId = `bidi-cache-${rid()}`;
        expect((await client.createCache(cacheId)).cacheId).toBe(cacheId);
        expect((await client.putItem(cacheId, 'k1', 'v1')).operationStatus).toBe('SUCCESS');
        expect((await client.getItem(cacheId, 'k1')).value).toBe('v1');

        await client.putItem(cacheId, 'doc', '{"a":1}');
        await client.patchItem(cacheId, 'doc', '{"b":2}');
        const doc = (await client.getItem(cacheId, 'doc')).value;
        expect(doc).toContain('"a":1');
        expect(doc).toContain('"b":2');

        const items = (await client.getCacheItems(cacheId)).items;
        expect(new Set(items.map((i) => i.key))).toEqual(new Set(['k1', 'doc']));

        expect((await client.deleteItem(cacheId, 'k1')).operationStatus).toBe('SUCCESS');
        expect((await client.clearCache(cacheId)).operationStatus).toBe('SUCCESS');
        await client.deleteCache(cacheId);
    });

    it('counter lifecycle', async () => {
        const cacheId = `bidi-counter-${rid()}`;
        await client.createCounterCache(cacheId);
        await client.putCounter(cacheId, 'hits', 10);
        expect((await client.incrementCounter(cacheId, 'hits', 5)).value).toBe(15);
        expect((await client.decrementCounter(cacheId, 'hits', 3)).value).toBe(12);
        expect((await client.setCounter(cacheId, 'hits', 100)).value).toBe(100);
        expect((await client.getCounter(cacheId, 'hits')).value).toBe(100);

        await client.putCounter(cacheId, 'misses', 7);
        const got = await client.getCounterItems(cacheId);
        const map: Record<string, number> = {};
        for (const i of got.items) map[i.key] = i.value;
        expect(map).toEqual({ hits: 100, misses: 7 });

        await client.clearCounterCache(cacheId);
        await client.deleteCounterCache(cacheId);
    });

    it('getStats returns per-cache entries', async () => {
        const cacheId = `bidi-stats-${rid()}`;
        await client.createCache(cacheId);
        await client.putItem(cacheId, 'k', 'v');
        const stats = await client.getStats();
        expect(Array.isArray(stats)).toBe(true);
        const entry = stats.find((s) => s.cacheId === cacheId);
        expect(entry).toBeDefined();
        expect(entry!.size).toBeGreaterThanOrEqual(1);
        await client.deleteCache(cacheId);
    });

    it('getCaches lists the cache derived from stats', async () => {
        const cacheId = `bidi-caches-${rid()}`;
        await client.createCache(cacheId);
        await client.putItem(cacheId, 'k', 'v');
        const caches = await client.getCaches();
        const details = caches.find((c) => c.cacheId === cacheId);
        expect(details).toBeDefined();
        expect(details!.itemCount).toBeGreaterThanOrEqual(1);
        await client.deleteCache(cacheId);
    });

    it('getCacheHash returns the content hash, matching the getCacheItems hash', async () => {
        const cacheId = `bidi-hash-${rid()}`;
        await client.createCache(cacheId);
        await client.putItem(cacheId, 'k1', 'v1');
        await client.putItem(cacheId, 'k2', 'v2');

        const hashResp = await client.getCacheHash(cacheId);
        expect(hashResp.cacheId).toBe(cacheId);
        expect(hashResp.operationStatus).toBe('SUCCESS');
        expect(typeof hashResp.hash).toBe('number');

        // Backend content hasher is a no-op (always 0); cross-check the standalone hash against the
        // hash carried on the getCacheItems stream rather than a specific value.
        const items = await client.getCacheItems(cacheId);
        expect(items.hash).toBe(hashResp.hash);

        await client.deleteCache(cacheId);
    });

    it('getCounterCacheHash returns the content hash, matching the getCounterItems hash', async () => {
        const cacheId = `bidi-counter-hash-${rid()}`;
        await client.createCounterCache(cacheId);
        await client.putCounter(cacheId, 'hits', 3);
        await client.putCounter(cacheId, 'misses', 7);

        const hashResp = await client.getCounterCacheHash(cacheId);
        expect(hashResp.cacheId).toBe(cacheId);
        expect(hashResp.operationStatus).toBe('SUCCESS');
        expect(typeof hashResp.hash).toBe('number');

        // Backend content hasher is a no-op (always 0); cross-check against the getCounterItems hash.
        const items = await client.getCounterItems(cacheId);
        expect(items.hash).toBe(hashResp.hash);

        await client.clearCounterCache(cacheId);
        await client.deleteCounterCache(cacheId);
    });

    it('getCounterCaches lists the counter cache derived from stats', async () => {
        const cacheId = `bidi-counter-caches-${rid()}`;
        await client.createCounterCache(cacheId);
        await client.putCounter(cacheId, 'hits', 1);
        const caches = await client.getCounterCaches();
        const details = caches.find((c) => c.cacheId === cacheId);
        expect(details).toBeDefined();
        await client.clearCounterCache(cacheId);
        await client.deleteCounterCache(cacheId);
    });

    it('getTimers returns a pending cache timer', async () => {
        const cacheId = `bidi-timers-${crypto.randomUUID()}`;
        await client.createCache(cacheId);
        await client.putTimedItem(cacheId, 'timed', 'val', 600000);

        const timers = await client.getTimers();
        expect(Array.isArray(timers)).toBe(true);
        const timer = timers.find((t) => t.cacheId === cacheId && t.key === 'timed');
        expect(timer).toBeDefined();
        expect(timer!.timerType).toBe('CACHE');
        expect(timer!.deadline).toBeGreaterThan(0);

        await client.deleteCache(cacheId);
    });

    it('bulkOps applies a batch of operations', async () => {
        const cacheId = `bidi-bulk-${crypto.randomUUID()}`;
        const requestId = `req-${crypto.randomUUID()}`;
        await client.createCache(cacheId);

        const resp = await client.bulkOps({
            requestId,
            operations: [
                { operationType: 'ADD_ITEM', requestId: 'op-1', cacheId, key: 'k1', value: 'v1' },
                { operationType: 'ADD_ITEM', requestId: 'op-2', cacheId, key: 'k2', value: 'v2' },
                { operationType: 'GET_ITEM', requestId: 'op-3', cacheId, key: 'k1' }
            ]
        });

        expect(resp.requestId).toBe(requestId);
        expect(resp.operationResponses.length).toBe(3);
        const get = resp.operationResponses.find((o) => o.requestId === 'op-3');
        expect(get).toBeDefined();
        expect(get!.value).toBe('v1');

        await client.deleteCache(cacheId);
    });

    it('cancel-item-removal keeps a timed item', async () => {
        const cacheId = `bidi-cancel-${rid()}`;
        await client.createCache(cacheId);
        await client.putTimedItem(cacheId, 'keep', 'val', 2000);
        expect((await client.cancelItemRemoval(cacheId, 'keep')).key).toBe('keep');
        await new Promise((r) => setTimeout(r, 3000));
        expect((await client.getItem(cacheId, 'keep')).value).toBe('val');
        await client.deleteCache(cacheId);
    }, 10000);

    it('subscription receives ADD_ITEM', async () => {
        const cacheId = `bidi-sub-${rid()}`;
        await client.createCache(cacheId);

        const received: CacheUpdateEvent[] = [];
        const done = new Promise<void>((resolve) => {
            client
                .subscribe(cacheId, (ev) => {
                    if (ev.eventType === 'ADD_ITEM' && ev.itemKey === 'sk') {
                        received.push(ev);
                        resolve();
                    }
                })
                .then(() => client.putItem(cacheId, 'sk', 'sv'));
        });

        await Promise.race([
            done,
            new Promise((_, reject) => setTimeout(() => reject(new Error('no stream update')), 5000))
        ]);
        expect(received[0].itemValue).toBe('sv');
        await client.deleteCache(cacheId);
    }, 10000);

    it('keyed subscription receives only the subscribed key', async () => {
        const cacheId = `bidi-sub-keys-${crypto.randomUUID()}`;
        await client.createCache(cacheId);

        const received: string[] = [];
        // Subscribe filtered to only "k1".
        const sub = await client.subscribe(
            cacheId,
            (ev) => {
                if (ev.eventType === 'ADD_ITEM' && ev.itemKey) {
                    received.push(ev.itemKey);
                }
            },
            { key: 'k1' }
        );

        await Promise.all([client.putItem(cacheId, 'k1', 'v1'), client.putItem(cacheId, 'k2', 'v2')]);

        // Allow time for both events to propagate; only the keyed one should have arrived.
        await new Promise((r) => setTimeout(r, 3000));
        expect(received).toContain('k1');
        expect(received).not.toContain('k2');

        await sub.close();
        await client.deleteCache(cacheId);
    }, 10000);

    it('patch-mode subscription receives PATCH_ITEM', async () => {
        const cacheId = `bidi-sub-patch-${crypto.randomUUID()}`;
        await client.createCache(cacheId);
        await client.putItem(cacheId, 'doc', '{"a":1}');

        const received: CacheUpdateEvent[] = [];
        const done = new Promise<void>((resolve) => {
            client
                .subscribe(
                    cacheId,
                    (ev) => {
                        if (ev.eventType === 'PATCH_ITEM' && ev.itemKey === 'doc') {
                            received.push(ev);
                            resolve();
                        }
                    },
                    { mode: 'patch' }
                )
                .then(() => client.patchItem(cacheId, 'doc', '{"b":2}'));
        });

        await Promise.race([
            done,
            new Promise((_, reject) => setTimeout(() => reject(new Error('no PATCH_ITEM update')), 5000))
        ]);
        expect(received[0].itemKey).toBe('doc');
        await client.deleteCache(cacheId);
    }, 10000);

    it('synthesises patch traffic from regular puts in patch mode', async () => {
        // Synthetic patch generation over bidi: regular putItem writes (no explicit patchItem) are turned
        // into patch traffic for a patch-mode subscriber by the cache service. A first insert arrives as a
        // full ADD_ITEM baseline, an overwrite as a PATCH_ITEM delta, a no-op put is suppressed, and a
        // non-JSON value falls back to a full ADD_ITEM.
        const cacheId = `bidi-synthpatch-${crypto.randomUUID()}`;
        await client.createCache(cacheId);

        const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
        const events: CacheUpdateEvent[] = [];
        // Subscribe in patch mode BEFORE the key exists -> the first put arrives as an ADD_ITEM baseline.
        const sub = await client.subscribe(
            cacheId,
            (ev) => { if (ev.itemKey === 'doc') events.push(ev); },
            { mode: 'patch' }
        );
        await sleep(700);

        await client.putItem(cacheId, 'doc', '{"a":1}');
        await sleep(500);
        await client.putItem(cacheId, 'doc', '{"a":1,"b":2}');
        await sleep(500);
        await client.putItem(cacheId, 'doc', '{"a":1,"b":2}'); // no-op
        await sleep(500);
        await client.putItem(cacheId, 'doc', 'not-json');
        await sleep(1000);

        await sub.close();

        expect(events.map((e) => [e.eventType, e.itemValue])).toHaveLength(3);
        expect(events[0].eventType).toBe('ADD_ITEM');
        expect(events[0].itemValue).toContain('"a":1');
        expect(events[1].eventType).toBe('PATCH_ITEM');
        expect(events[1].itemValue).toContain('"b":2');
        expect(events[1].itemValue).not.toContain('"a":1');
        expect(events[2].eventType).toBe('ADD_ITEM');
        expect(events[2].itemValue).toContain('not-json');

        await client.deleteCache(cacheId);
    }, 15000);

    it('counter subscription receives updates', async () => {
        const cacheId = `bidi-sub-counter-${crypto.randomUUID()}`;
        await client.createCounterCache(cacheId);

        const received: CounterUpdateEvent[] = [];
        const done = new Promise<void>((resolve) => {
            client
                .subscribeCounter(cacheId, (ev) => {
                    if (ev.itemKey === 'hits') {
                        received.push(ev);
                        resolve();
                    }
                })
                .then(() => client.putCounter(cacheId, 'hits', 7));
        });

        await Promise.race([
            done,
            new Promise((_, reject) => setTimeout(() => reject(new Error('no counter update')), 5000))
        ]);
        expect(received[0].itemValue).toBe(7);
        await client.deleteCounterCache(cacheId);
    }, 10000);

    // ---------------------------------------------------------------- batched-response reassembly
    //
    // The bidi transport streams getCacheItems / getTimers / bulkOps responses as one or more
    // `entries`/`timers`/`bulkResponse` frames sharing a correlationId, each carrying an
    // `endOfBatch` flag; AeronBidiClient accumulates frames until endOfBatch=true (see dispatch()).
    // That flag is consumed internally and is NOT observable to callers in TS — the client only ever
    // hands back the fully-reassembled result. So, unlike the Java batch test which asserts on the
    // raw per-batch flags, these are REASSEMBLY-COMPLETENESS tests: we populate ENOUGH entries
    // (N below) to force the server to split the response across multiple batches, then assert that
    // the reassembled result contains ALL N items with correct values. If accumulation stopped at the
    // first batch (or dropped a frame), the counts would fall short. The single-item bidi tests above
    // never cross a batch boundary, so this is the only coverage that exercises multi-batch reassembly.

    // 300 entries force the server to split the response across multiple batch frames while keeping
    // the write load light enough for a cold CI RAFT cluster (populating 1000 entries timed out on CI).
    const N = 300;
    // Small so each populate bulk commits well within the bidi request timeout on a slow CI cluster,
    // and well under the bidi WebSocket ~64KB max text-message limit (else the server closes with 1009).
    const CHUNK = 20;
    // Value long enough that N entries comfortably exceed one batch frame.
    const VALUE = 'v'.repeat(300);
    const REASSEMBLY_TIMEOUT = 60000;

    // Populate `count` entries (k0..k{count-1} -> VALUE) via chunked ADD_ITEM bulkOps, with an
    // optional TTL so each entry also schedules a pending removal timer.
    const populateEntries = async (cacheId: string, count: number, ttl = 0): Promise<void> => {
        for (let start = 0; start < count; start += CHUNK) {
            const end = Math.min(start + CHUNK, count);
            const operations: CacheOperationRequest[] = [];
            for (let i = start; i < end; i++) {
                operations.push({
                    operationType: 'ADD_ITEM',
                    requestId: `op-${i}`,
                    cacheId,
                    key: `k${i}`,
                    value: VALUE,
                    ttl
                });
            }
            await client.bulkOps({ requestId: `populate-${start}-${crypto.randomUUID()}`, operations });
        }
    };

    it(
        'getCacheItems reassembles all entries across multiple batches',
        async () => {
            const cacheId = `bidi-batch-entries-${crypto.randomUUID()}`;
            await client.createCache(cacheId);
            await populateEntries(cacheId, N);

            const items = (await client.getCacheItems(cacheId)).items;
            expect(items.length).toBe(N);
            const map = new Map(items.map((i) => [i.key, i.value]));
            for (let i = 0; i < N; i++) {
                expect(map.get(`k${i}`)).toBe(VALUE);
            }

            await client.deleteCache(cacheId);
        },
        REASSEMBLY_TIMEOUT
    );

    it(
        'getTimers reassembles all pending timers across multiple batches',
        async () => {
            const cacheId = `bidi-batch-timers-${crypto.randomUUID()}`;
            await client.createCache(cacheId);
            // A large TTL keeps every scheduled removal timer pending for the duration of the call.
            await populateEntries(cacheId, N, 600000);

            const timers = await client.getTimers();
            // getTimers is global (all caches); assert this cache's timers all survived reassembly.
            const ours = timers.filter((t) => t.cacheId === cacheId);
            expect(ours.length).toBe(N);
            for (const timer of ours) {
                expect(timer.timerType).toBe('CACHE');
                expect(timer.deadline).toBeGreaterThan(0);
            }
            expect(new Set(ours.map((t) => t.key))).toEqual(
                new Set(Array.from({ length: N }, (_, i) => `k${i}`))
            );

            await client.deleteCache(cacheId);
        },
        REASSEMBLY_TIMEOUT
    );

    it('reconnects and replays subscriptions after an involuntary drop', async () => {
        const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
        const cacheId = `bidi-recon-${crypto.randomUUID()}`;
        await client.createCache(cacheId);

        const keys = new Set<string>();
        const sub = await client.subscribe(cacheId, (ev: CacheUpdateEvent) => {
            if (ev.eventType === 'ADD_ITEM' && ev.itemKey) {
                keys.add(ev.itemKey);
            }
        });
        const awaitKey = async (key: string, attempts = 50) => {
            for (let i = 0; i < attempts; i++) {
                if (keys.has(key)) return true;
                await sleep(100);
            }
            return false;
        };

        // Baseline: subscription delivers before any drop.
        await client.putItem(cacheId, 'before', 'v0');
        expect(await awaitKey('before')).toBe(true);

        // Force an involuntary drop: close the underlying socket (not client.close()).
        const inner = (client as any).ws as WebSocket;
        expect(inner).toBeTruthy();
        inner.close();
        for (let i = 0; i < 50 && (client as any).ws; i++) {
            await sleep(20);
        }
        expect((client as any).ws).toBeNull();

        // Next command should transparently reconnect.
        const put = await client.putItem(cacheId, 'after', 'v1');
        expect(put.operationStatus).toBe('SUCCESS');
        expect((client as any).ws).not.toBeNull();

        // The replayed subscription must resume delivering updates. Re-registration on the new
        // connection can land slightly after reconnect, and any event produced before it is live falls
        // in the reconnect gap and is lost. Prove the subscription *eventually* resumes by producing a
        // fresh-keyed update each round until one is delivered.
        let resumed = false;
        for (let i = 0; i < 40; i++) {
            const key = `postreconnect-${i}`;
            await client.putItem(cacheId, key, 'v2');
            if (await awaitKey(key, 5)) {
                resumed = true;
                break;
            }
        }
        expect(resumed).toBe(true);

        await sub.close();
        await client.deleteCache(cacheId);
    });
});
