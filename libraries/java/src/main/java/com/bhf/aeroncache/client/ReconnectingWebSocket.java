package com.bhf.aeroncache.client;

import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.WebSocket;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ThreadLocalRandom;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;

public class ReconnectingWebSocket {
    /** Smallest reconnect delay; the full-jitter window starts here and doubles each failed attempt. */
    private static final long RECONNECT_BASE_MS = 500L;
    /** Upper bound on the reconnect delay, so backoff plateaus instead of growing without limit. */
    private static final long RECONNECT_CAP_MS = 30_000L;

    private final HttpClient httpClient;
    private final URI uri;
    private final WebSocket.Listener listener;
    private final ScheduledExecutorService scheduler = Executors.newSingleThreadScheduledExecutor();
    private final AtomicBoolean isClosed = new AtomicBoolean(false);
    // Consecutive failed (re)connect attempts, driving the backoff window; reset to 0 once a socket opens.
    private final AtomicInteger reconnectAttempts = new AtomicInteger(0);
    private WebSocket webSocket;

    public ReconnectingWebSocket(HttpClient httpClient, URI uri, WebSocket.Listener listener) {
        this.httpClient = httpClient;
        this.uri = uri;
        this.listener = listener;
        connect();
    }

    private void connect() {
        if (isClosed.get()) return;

        httpClient.newWebSocketBuilder()
                .buildAsync(uri, new InternalListener())
                .whenComplete((ws, ex) -> {
                    if (ex != null) {
                        scheduleReconnect();
                    } else {
                        this.webSocket = ws;
                    }
                });
    }

    private void scheduleReconnect() {
        if (isClosed.get()) return;
        scheduler.schedule(this::connect, nextBackoffMillis(reconnectAttempts.getAndIncrement()),
                TimeUnit.MILLISECONDS);
    }

    /**
     * Full-jitter capped exponential backoff: a uniform random delay in {@code [0, min(cap, base*2^attempt)]}.
     * The cap bounds the wait; the randomness decorrelates many clients that lost the same server at once,
     * so they do not all reconnect on the same tick and re-storm it.
     */
    private static long nextBackoffMillis(int attempt) {
        final long window = Math.min(RECONNECT_CAP_MS, RECONNECT_BASE_MS << Math.min(attempt, 20));
        return ThreadLocalRandom.current().nextLong(window + 1);
    }

    public void close() {
        isClosed.set(true);
        scheduler.shutdown();
        if (webSocket != null) {
            webSocket.sendClose(WebSocket.NORMAL_CLOSURE, "Closing");
        }
    }

    private class InternalListener implements WebSocket.Listener {
        @Override
        public void onOpen(WebSocket webSocket) {
            reconnectAttempts.set(0);
            listener.onOpen(webSocket);
        }

        @Override
        public java.util.concurrent.CompletionStage<?> onText(WebSocket webSocket, CharSequence data, boolean last) {
            return listener.onText(webSocket, data, last);
        }

        @Override
        public java.util.concurrent.CompletionStage<?> onBinary(WebSocket webSocket, java.nio.ByteBuffer data, boolean last) {
            return listener.onBinary(webSocket, data, last);
        }

        @Override
        public java.util.concurrent.CompletionStage<?> onPing(WebSocket webSocket, java.nio.ByteBuffer message) {
            return listener.onPing(webSocket, message);
        }

        @Override
        public java.util.concurrent.CompletionStage<?> onPong(WebSocket webSocket, java.nio.ByteBuffer message) {
            return listener.onPong(webSocket, message);
        }

        @Override
        public void onError(WebSocket webSocket, Throwable error) {
            listener.onError(webSocket, error);
            scheduleReconnect();
        }

        @Override
        public java.util.concurrent.CompletionStage<?> onClose(WebSocket webSocket, int statusCode, String reason) {
            listener.onClose(webSocket, statusCode, reason);
            scheduleReconnect();
            return null;
        }
    }
}
