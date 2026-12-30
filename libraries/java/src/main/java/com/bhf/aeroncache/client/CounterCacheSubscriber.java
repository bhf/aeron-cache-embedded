package com.bhf.aeroncache.client;

import com.bhf.aeroncache.models.CounterUpdateEvent;
import java.net.http.WebSocket;
import java.util.concurrent.CompletionStage;
import java.util.function.Consumer;

/**
 * An abstraction for subscribing to counter cache updates.
 * It handles the WebSocket request(1) calls and provides lifecycle hooks.
 */
public abstract class CounterCacheSubscriber implements WebSocket.Listener {
    private final UpdateStreamDecoder<CounterUpdateEvent> decoder = new UpdateStreamDecoder<>(CounterUpdateEvent.class);
    private Consumer<CounterUpdateEvent> internalUpdater;

    /**
     * Internal method used by EmbeddedCounterCache to inject the local cache update logic.
     */
    void setInternalUpdater(Consumer<CounterUpdateEvent> internalUpdater) {
        this.internalUpdater = internalUpdater;
    }

    /**
     * Called before the local cache is updated with the event.
     * @param event The update event.
     */
    public void onBeforeUpdate(CounterUpdateEvent event) {}

    /**
     * Called after the local cache has been updated with the event.
     * @param event The update event.
     */
    public void onAfterUpdate(CounterUpdateEvent event) {}

    @Override
    public void onOpen(WebSocket webSocket) {
        decoder.reset();
        webSocket.request(1);
    }

    @Override
    public CompletionStage<?> onText(WebSocket webSocket, CharSequence data, boolean last) {
        try {
            CounterUpdateEvent event = decoder.decode(data, last);
            if (event != null) {
                event.setSnapshot(decoder.isSnapshot(event.getRequestId()));
                onBeforeUpdate(event);
                if (internalUpdater != null) {
                    internalUpdater.accept(event);
                }
                onAfterUpdate(event);
            }
        } catch (Exception e) {
            onError(webSocket, e);
        }

        webSocket.request(1);
        return null;
    }

    @Override
    public void onError(WebSocket webSocket, Throwable error) {
        error.printStackTrace();
    }
}
