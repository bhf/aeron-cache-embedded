package com.bhf.aeroncache.client;

import java.util.HashSet;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;

/**
 * Recovers an embedded cache's local contents after a reconnect.
 * <p>
 * Changes made while disconnected are never streamed, and a hydration snapshot only says which keys exist: a
 * key deleted during the outage simply does not appear in it. Applying the new snapshot on top of the old
 * contents would therefore keep deleted keys forever. So on a reconnect every key held is marked
 * <em>unconfirmed</em>; the snapshot confirms the ones that still exist, and whatever is left unconfirmed once
 * it has finished is dropped. Reads keep being served from the old contents until then, so a reconnect never
 * exposes an empty cache.
 * <p>
 * The wire has no end-of-snapshot marker, so the end is inferred: the first live update after a snapshot entry
 * (the server sends a cache's snapshot contiguously), or {@link #QUIET_PERIOD_MS} with no snapshot entry (an
 * idle or empty cache). Finishing early is safe: an entry that arrives late just puts its key back.
 * <p>
 * A subscription that does not hydrate gets no snapshot to repair from, so its contents are cleared on a
 * reconnect: a miss is preferable to serving a value that may have changed or been deleted.
 */
final class SnapshotResync {
    /** How long without a snapshot entry before a post-reconnect snapshot is taken to have finished. */
    static final long QUIET_PERIOD_MS = 2_000L;

    private final Map<String, ?> contents;
    /** Keys held from before the drop that the snapshot has not yet confirmed; null when not resyncing. */
    private Set<String> unconfirmed;
    private boolean snapshotStarted;
    private long lastProgressNanos;

    SnapshotResync(Map<String, ?> contents) {
        this.contents = contents;
    }

    /** The connection was re-established; {@code hydrate} is whether a new snapshot is on its way. */
    synchronized void onReconnect(boolean hydrate) {
        if (!hydrate) {
            contents.clear();
            unconfirmed = null;
            return;
        }
        unconfirmed = new HashSet<>(contents.keySet());
        snapshotStarted = false;
        lastProgressNanos = System.nanoTime();
        finishWhenQuiet(unconfirmed, QUIET_PERIOD_MS);
    }

    /** Note an update that is about to be applied. */
    synchronized void beforeUpdate(boolean snapshot) {
        if (unconfirmed == null) {
            return;
        }
        if (snapshot) {
            snapshotStarted = true;
            lastProgressNanos = System.nanoTime();
        } else if (snapshotStarted) {
            finish();
        }
    }

    /**
     * Note that a full value for {@code key} is about to be stored. Not for a delta, which is applied to a
     * base that may itself be out of date.
     */
    synchronized void confirm(String key) {
        if (unconfirmed != null) {
            unconfirmed.remove(key);
        }
    }

    private void finishWhenQuiet(Set<String> resync, long delayMs) {
        CompletableFuture.delayedExecutor(delayMs, TimeUnit.MILLISECONDS).execute(() -> {
            synchronized (this) {
                if (unconfirmed != resync) {
                    return; // already finished, or superseded by another reconnect
                }
                final long remaining =
                        QUIET_PERIOD_MS - TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - lastProgressNanos);
                if (remaining > 0) {
                    finishWhenQuiet(resync, remaining);
                } else {
                    finish();
                }
            }
        });
    }

    private void finish() {
        contents.keySet().removeAll(unconfirmed);
        unconfirmed = null;
    }
}
