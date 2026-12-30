package com.bhf.aeroncache.client;

import java.util.function.Consumer;

/**
 * The state of the connection carrying a subscription.
 * <p>
 * {@link #CONNECTED} is reported when the subscription is first made and after every reconnect, always
 * before any update from that connection. A {@code CONNECTED} that follows a {@link #DISCONNECTED}
 * therefore marks a gap: changes made in between are not streamed, and if the subscription hydrates, the
 * entries that follow with {@code isSnapshot()} true are the complete current contents. A key missing from
 * them was deleted.
 * <p>
 * State listeners run on the client's own threads, so like update listeners they must not block or wait for
 * commands on the same client.
 */
public enum ConnectionState {
    CONNECTED,
    DISCONNECTED;

    /** A listener that runs {@code action} on each reconnect, i.e. on a CONNECTED that follows a DISCONNECTED. */
    static Consumer<ConnectionState> onReconnect(Runnable action) {
        return new Consumer<>() {
            private boolean dropped;

            @Override
            public synchronized void accept(ConnectionState state) {
                if (state == DISCONNECTED) {
                    dropped = true;
                } else if (dropped) {
                    dropped = false;
                    action.run();
                }
            }
        };
    }
}
