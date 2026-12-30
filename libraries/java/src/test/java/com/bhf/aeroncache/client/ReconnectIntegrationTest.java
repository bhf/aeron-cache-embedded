package com.bhf.aeroncache.client;

import com.bhf.aeroncache.client.bidi.AeronBidiClient;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.condition.EnabledIfEnvironmentVariable;

import java.io.IOException;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.URI;
import java.util.ArrayList;
import java.util.List;
import java.util.UUID;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.function.BooleanSupplier;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

/** Recovery from an outage, simulated by a severable TCP proxy in front of a real backend. */
@EnabledIfEnvironmentVariable(named = "AERON_CACHE_BASE_URL", matches = ".+")
@EnabledIfEnvironmentVariable(named = "AERON_CACHE_WS_URL", matches = ".+")
class ReconnectIntegrationTest {

    private static final long TIMEOUT_MS = 15_000;
    private static final String BASE_URL = System.getenv("AERON_CACHE_BASE_URL");
    private static final String WS_URL = System.getenv("AERON_CACHE_WS_URL");

    private final String cacheId = "reconnect-java-" + UUID.randomUUID();
    private final AeronCacheClient direct = new AeronCacheClient(BASE_URL, WS_URL);
    private Proxy proxy;

    @BeforeEach
    void setUp() throws Exception {
        proxy = new Proxy(URI.create(WS_URL));
        direct.createCache(cacheId);
        direct.putItem(cacheId, "kept", "{\"v\":1}");
        direct.putItem(cacheId, "deleted", "{\"v\":1}");
    }

    @AfterEach
    void tearDown() throws Exception {
        proxy.close();
        direct.deleteCache(cacheId);
    }

    @Test
    void embeddedCachesRecoverFromAnOutage() throws Exception {
        final String counterId = cacheId + "-counters";
        direct.createCounterCache(counterId);
        direct.putCounter(counterId, "kept", 1);
        direct.putCounter(counterId, "deleted", 1);
        final AeronCacheClient client = new AeronCacheClient(BASE_URL, proxy.url());
        final EmbeddedAeronCache cache = client.getCache(cacheId);
        final EmbeddedObjectCache objects = client.getObjectCache(cacheId);
        final EmbeddedCounterCache counters = client.getCounterCache(counterId);
        try (AutoCloseable a = cache.subscribe(e -> { }, true);
             AutoCloseable b = objects.subscribe(e -> { }, true);
             AutoCloseable c = counters.subscribe(e -> { }, true)) {
            await("initial snapshot", () -> cache.getCache().size() == 2 && objects.getCache().size() == 2
                    && counters.getCache().size() == 2);

            proxy.sever();
            direct.deleteItem(cacheId, "deleted");
            direct.deleteCounter(counterId, "deleted");
            direct.putItem(cacheId, "added", "{\"v\":2}");
            direct.putCounter(counterId, "added", 2);
            assertEquals(2, cache.getCache().size(), "contents stay readable during the outage");
            proxy.restore();

            final var expected = java.util.Set.of("kept", "added");
            await("the deleted key to go and the new one to arrive", () -> cache.getCache().keySet().equals(expected)
                    && objects.getCache().keySet().equals(expected) && counters.getCache().keySet().equals(expected));
            direct.putItem(cacheId, "live", "{\"v\":3}");
            await("live updates to resume", () -> cache.get("live") != null && objects.get("live") != null);
        } finally {
            direct.deleteCounterCache(counterId);
        }
    }

    @Test
    void bidiSubscriberThatSendsNothingRecoversFromAnOutage() throws Exception {
        final List<String> log = new CopyOnWriteArrayList<>();
        try (AeronBidiClient client = new AeronBidiClient(proxy.url())) {
            client.subscribe(cacheId, true, "kept", null,
                    e -> log.add(e.getItemKey() + " snapshot=" + e.isSnapshot()), s -> log.add(s.toString()));
            await("the initial snapshot", () -> log.contains("kept snapshot=true"));
            proxy.sever();
            await("the drop", () -> log.contains("DISCONNECTED"));
            log.clear();
            proxy.restore();
            await("the new snapshot", () -> log.contains("kept snapshot=true"));
            assertEquals("CONNECTED", log.get(0));
            direct.putItem(cacheId, "kept", "{\"v\":2}");
            await("live updates to resume", () -> log.contains("kept snapshot=false"));
            // One subscription, so one snapshot entry per key: the replay must not be duplicated.
            assertEquals(1, log.stream().filter("kept snapshot=true"::equals).count());
        }
    }

    private static void await(String what, BooleanSupplier condition) throws InterruptedException {
        final long deadline = System.nanoTime() + TIMEOUT_MS * 1_000_000;
        while (!condition.getAsBoolean()) {
            assertTrue(System.nanoTime() < deadline, "timed out waiting for " + what);
            Thread.sleep(20);
        }
    }

    /** Forwards TCP connections to a backend until severed, when existing ones are cut and new ones refused. */
    private static final class Proxy implements AutoCloseable {
        private final ServerSocket listener = new ServerSocket(0, 50, InetAddress.getLoopbackAddress());
        private final List<Socket> sockets = new ArrayList<>();
        private boolean up = true;

        Proxy(URI target) throws IOException {
            Thread.ofVirtual().start(() -> {
                try {
                    while (true) {
                        final Socket client = listener.accept();
                        synchronized (this) {
                            if (!up) {
                                client.close();
                                continue;
                            }
                            final Socket server = new Socket(target.getHost(), target.getPort());
                            sockets.add(client);
                            sockets.add(server);
                            pump(client, server);
                            pump(server, client);
                        }
                    }
                } catch (IOException e) {
                    // listener closed
                }
            });
        }

        String url() {
            return "ws://127.0.0.1:" + listener.getLocalPort();
        }

        synchronized void sever() throws IOException {
            up = false;
            for (Socket socket : sockets) {
                socket.close();
            }
            sockets.clear();
        }

        synchronized void restore() {
            up = true;
        }

        @Override
        public void close() throws IOException {
            listener.close();
            sever();
        }

        private static void pump(Socket from, Socket to) {
            Thread.ofVirtual().start(() -> {
                try (from; to) {
                    from.getInputStream().transferTo(to.getOutputStream());
                } catch (IOException e) {
                    // severed
                }
            });
        }
    }
}
