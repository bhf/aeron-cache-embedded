import { createServer, connect, Server, Socket, AddressInfo } from 'node:net';
import { AeronBidiClient, AeronCacheClient } from './index';
import { SnapshotResync, SNAPSHOT_QUIET_PERIOD_MS } from './reconnect';

const BASE_URL = process.env.AERON_CACHE_BASE_URL;
const WS_URL = process.env.AERON_CACHE_WS_URL;
const live = BASE_URL && WS_URL ? describe : describe.skip;

async function waitUntil(condition: () => boolean, what: string): Promise<void> {
    const deadline = Date.now() + 15000;
    while (!condition()) {
        if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
        await new Promise((r) => setTimeout(r, 20));
    }
}

describe('SnapshotResync', () => {
    const setup = () => {
        const contents = new Map<string, unknown>([['kept', 1], ['deleted', 1]]);
        return { contents, resync: new SnapshotResync(contents) };
    };

    it('drops deleted keys on the first live update after the snapshot', () => {
        const { contents, resync } = setup();
        resync.onReconnect(true);
        resync.beforeUpdate(false); // live updates may precede the snapshot
        resync.beforeUpdate(true);
        resync.confirm('kept');
        expect([...contents.keys()]).toEqual(['kept', 'deleted']);
        resync.beforeUpdate(false);
        expect([...contents.keys()]).toEqual(['kept']);
    });

    it('drops everything when an empty snapshot goes quiet', () => {
        const { contents, resync } = setup();
        const now = jest.spyOn(Date, 'now').mockReturnValue(1000);
        try {
            resync.onReconnect(true);
            resync.beforeRead();
            expect(contents.size).toBe(2);
            now.mockReturnValue(1000 + SNAPSHOT_QUIET_PERIOD_MS);
            resync.beforeRead();
            expect(contents.size).toBe(0);
        } finally {
            now.mockRestore();
        }
    });

    it('clears when the subscription does not hydrate', () => {
        const { contents, resync } = setup();
        resync.onReconnect(false);
        expect(contents.size).toBe(0);
    });
});

/** Forwards TCP connections to a backend until severed, when existing ones are cut and new ones refused. */
class Proxy {
    private up = true;
    private readonly sockets = new Set<Socket>();
    private readonly server: Server;

    constructor(target: URL) {
        this.server = createServer((client) => {
            if (!this.up) {
                client.destroy();
                return;
            }
            const upstream = connect(Number(target.port), target.hostname);
            for (const [from, to] of [[client, upstream], [upstream, client]]) {
                this.sockets.add(from);
                from.on('error', () => undefined);
                from.on('close', () => { this.sockets.delete(from); to.destroy(); });
                from.pipe(to);
            }
        });
    }

    async listen(): Promise<string> {
        await new Promise<void>((r) => this.server.listen(0, '127.0.0.1', r));
        return `ws://127.0.0.1:${(this.server.address() as AddressInfo).port}`;
    }

    sever(): void {
        this.up = false;
        this.sockets.forEach((s) => s.destroy());
    }

    restore(): void {
        this.up = true;
    }

    close(): void {
        this.sever();
        this.server.close();
    }
}

live('recovery from an outage', () => {
    const direct = new AeronCacheClient(BASE_URL!, WS_URL!);
    let proxy: Proxy;
    let url: string;
    let cacheId: string;

    beforeEach(async () => {
        proxy = new Proxy(new URL(WS_URL!));
        url = await proxy.listen();
        cacheId = `reconnect-ts-${crypto.randomUUID()}`;
        await direct.createCache(cacheId);
    });
    afterEach(() => proxy.close());

    it('embedded caches drop keys deleted during it', async () => {
        const counterId = `${cacheId}-counters`;
        await direct.createCounterCache(counterId);
        for (const key of ['kept', 'deleted']) {
            await direct.putItem(cacheId, key, '{"v":1}');
            await direct.putCounter(counterId, key, 1);
        }
        const client = new AeronCacheClient(BASE_URL!, url);
        const caches = [client.getCache(cacheId), client.getObjectCache(cacheId), client.getCounterCache(counterId)];
        const subs = caches.map((c) => c.subscribe(() => undefined, undefined, undefined, true));
        const all = (key: string, present: boolean) => caches.every((c) => (c.get(key) !== undefined) === present);
        await waitUntil(() => all('kept', true) && all('deleted', true), 'the initial snapshot');

        proxy.sever();
        await direct.deleteItem(cacheId, 'deleted');
        await direct.deleteCounter(counterId, 'deleted');
        await direct.putItem(cacheId, 'added', '{"v":2}');
        await direct.putCounter(counterId, 'added', 2);
        expect(all('deleted', true)).toBe(true); // contents stay readable during the outage
        proxy.restore();

        await waitUntil(() => all('kept', true) && all('added', true) && all('deleted', false), 'recovery');
        subs.forEach((s) => s.close());
    }, 30000);

    it('a bidi subscriber that sends nothing resumes', async () => {
        await direct.putItem(cacheId, 'before', 'v');
        const client = new AeronBidiClient(url);
        const log: string[] = [];
        await client.subscribe(cacheId, (e) => log.push(`${e.itemKey} snapshot=${e.snapshot}`), {
            sendSnapshot: true,
            onStatusChange: (s) => log.push(s)
        });
        await waitUntil(() => log.length === 2, 'the initial snapshot');
        proxy.sever();
        await waitUntil(() => log.length === 3, 'the drop');
        // A command during the outage fails cleanly rather than with an unhandled rejection.
        await expect(client.getItem(cacheId, 'before')).rejects.toThrow('failed to connect');
        await direct.deleteItem(cacheId, 'before');
        await direct.putItem(cacheId, 'during', 'v');
        proxy.restore();
        await waitUntil(() => log.length === 5, 'the new snapshot');
        await direct.putItem(cacheId, 'after', 'v');
        await waitUntil(() => log.length === 6, 'live updates to resume');
        await client.close();
        expect(log).toEqual([
            'Connected', 'before snapshot=true', 'Disconnected',
            'Connected', 'during snapshot=true', 'after snapshot=false'
        ]);
    }, 30000);
});
