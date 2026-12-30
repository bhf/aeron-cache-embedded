/** Shared pieces of reconnection: backoff, and embedded-cache recovery. */

/** Smallest reconnect delay; the full-jitter window starts here and doubles each failed attempt. */
const RECONNECT_BASE_MS = 500;
/** Upper bound on the reconnect delay, so backoff plateaus instead of growing without limit. */
const RECONNECT_CAP_MS = 30_000;

/**
 * Full-jitter capped exponential backoff: a uniform random delay in [0, min(cap, base*2^attempt)].
 * The cap bounds the wait; the randomness decorrelates many clients that lost the same server at once,
 * so they do not all reconnect on the same tick and re-storm it.
 */
export function nextReconnectDelayMs(attempt: number): number {
    const window = Math.min(RECONNECT_CAP_MS, RECONNECT_BASE_MS * 2 ** Math.min(attempt, 20));
    return Math.floor(Math.random() * (window + 1));
}

/**
 * State of the connection carrying a subscription. A `'Connected'` that follows a `'Disconnected'` marks a gap:
 * changes made in between are not streamed, and if the subscription hydrates, the events that follow with
 * `snapshot` set are the complete current contents, so a key missing from them was deleted.
 */
export type ConnectionStatus = 'Connected' | 'Disconnected';

/** How long without a snapshot entry before a post-reconnect snapshot is taken to have finished. */
export const SNAPSHOT_QUIET_PERIOD_MS = 2000;

/**
 * Recovers an embedded cache's local contents after a reconnect.
 *
 * Changes made while disconnected are never streamed, and a hydration snapshot only says which keys exist: a
 * key deleted during the outage simply does not appear in it. Applying the new snapshot on top of the old
 * contents would therefore keep deleted keys forever. So on a reconnect every key held is marked
 * *unconfirmed*; the snapshot confirms the ones that still exist, and whatever is left unconfirmed once it has
 * finished is dropped. Reads keep being served from the old contents until then, so a reconnect never exposes
 * an empty cache.
 *
 * The wire has no end-of-snapshot marker, so the end is inferred: the first live update after a snapshot entry
 * (the server sends a cache's snapshot contiguously), or {@link SNAPSHOT_QUIET_PERIOD_MS} with no snapshot
 * entry (an idle or empty cache). Finishing early is safe: an entry that arrives late just puts its key back.
 *
 * A subscription that does not hydrate gets no snapshot to repair from, so its contents are cleared on a
 * reconnect: a miss is preferable to serving a value that may have changed or been deleted.
 */
export class SnapshotResync {
    // Keys held from before the drop that the snapshot has not yet confirmed; null when not resyncing.
    private unconfirmed: Set<string> | null = null;
    private snapshotStarted = false;
    private quietDeadline = 0;

    constructor(private readonly contents: Map<string, unknown>) {}

    /** Wrap a subscriber's status callback so that each reconnect starts a resync first. */
    statusCallback(
        hydrate: boolean,
        onStatusChange?: (status: ConnectionStatus) => void
    ): (status: ConnectionStatus) => void {
        let dropped = false;
        return (status) => {
            if (status === 'Disconnected') {
                dropped = true;
            } else if (dropped) {
                dropped = false;
                this.onReconnect(hydrate);
            }
            if (onStatusChange) onStatusChange(status);
        };
    }

    /** The connection was re-established; `hydrate` is whether a new snapshot is on its way. */
    onReconnect(hydrate: boolean): void {
        if (!hydrate) {
            this.contents.clear();
            this.unconfirmed = null;
            return;
        }
        this.unconfirmed = new Set(this.contents.keys());
        this.snapshotStarted = false;
        this.quietDeadline = Date.now() + SNAPSHOT_QUIET_PERIOD_MS;
    }

    /** Note an update that is about to be applied. */
    beforeUpdate(snapshot: boolean | undefined): void {
        if (!this.unconfirmed) return;
        if (snapshot) {
            this.snapshotStarted = true;
            this.quietDeadline = Date.now() + SNAPSHOT_QUIET_PERIOD_MS;
        } else if (this.snapshotStarted) {
            this.finish();
        }
    }

    /**
     * Note that a full value for `key` is being stored. Not for a delta, which is applied to a base that may
     * itself be out of date.
     */
    confirm(key: string): void {
        this.unconfirmed?.delete(key);
    }

    /**
     * Must be called before reading the contents: finishes a snapshot whose quiet period has elapsed. Settling
     * on read needs no timer, and is indistinguishable to a reader from settling on time.
     */
    beforeRead(): void {
        if (this.unconfirmed && Date.now() >= this.quietDeadline) {
            this.finish();
        }
    }

    private finish(): void {
        for (const key of this.unconfirmed ?? []) {
            this.contents.delete(key);
        }
        this.unconfirmed = null;
    }
}
