"""Shared pieces of reconnection: backoff, callback dispatch, and embedded-cache recovery."""

import asyncio
import random
import time

# Smallest reconnect delay; the full-jitter window starts here and doubles each failed attempt.
_RECONNECT_BASE_SECONDS = 0.5
# Upper bound on the reconnect delay, so backoff plateaus instead of growing without limit.
_RECONNECT_CAP_SECONDS = 30.0

# How long without a snapshot entry before a post-reconnect snapshot is taken to have finished.
SNAPSHOT_QUIET_PERIOD_SECONDS = 2.0


def next_reconnect_delay_seconds(attempt: int) -> float:
    """
    Full-jitter capped exponential backoff: a uniform random delay in [0, min(cap, base*2**attempt)].
    The cap bounds the wait; the randomness decorrelates many clients that lost the same server at once,
    so they do not all reconnect at the same instant and re-storm it.
    """
    window = min(_RECONNECT_CAP_SECONDS, _RECONNECT_BASE_SECONDS * (2 ** min(attempt, 20)))
    return random.uniform(0, window)


async def invoke(callback, *args):
    """Call an optional callback that may be a plain function or a coroutine function."""
    if callback is None:
        return
    if asyncio.iscoroutinefunction(callback):
        await callback(*args)
    else:
        callback(*args)


class SnapshotResync:
    """
    Recovers an embedded cache's local contents after a reconnect.

    Changes made while disconnected are never streamed, and a hydration snapshot only says which keys exist:
    a key deleted during the outage simply does not appear in it. Applying the new snapshot on top of the old
    contents would therefore keep deleted keys forever. So on a reconnect every key held is marked
    *unconfirmed*; the snapshot confirms the ones that still exist, and whatever is left unconfirmed once it
    has finished is dropped. Reads keep being served from the old contents until then, so a reconnect never
    exposes an empty cache.

    The wire has no end-of-snapshot marker, so the end is inferred: the first live update after a snapshot
    entry (the server sends a cache's snapshot contiguously), or ``SNAPSHOT_QUIET_PERIOD_SECONDS`` with no
    snapshot entry (an idle or empty cache). Finishing early is safe: an entry that arrives late just puts its
    key back.

    A subscription that does not hydrate gets no snapshot to repair from, so its contents are cleared on a
    reconnect: a miss is preferable to serving a value that may have changed or been deleted.
    """

    def __init__(self, contents: dict):
        self._contents = contents
        self._unconfirmed = None  # keys not yet confirmed by the snapshot; None when not resyncing
        self._snapshot_started = False
        self._last_progress = 0.0

    def status_callback(self, hydrate: bool, on_status_change):
        """Wrap a subscriber's status callback so that each reconnect starts a resync first."""
        dropped = False

        async def on_status(status):
            nonlocal dropped
            if status == "Disconnected":
                dropped = True
            elif dropped:
                dropped = False
                self.on_reconnect(hydrate)
            await invoke(on_status_change, status)
        return on_status

    def on_reconnect(self, hydrate: bool):
        """The connection was re-established; ``hydrate`` is whether a new snapshot is on its way."""
        if not hydrate:
            self._contents.clear()
            self._unconfirmed = None
            return
        self._unconfirmed = set(self._contents)
        self._snapshot_started = False
        self._last_progress = time.monotonic()
        self._finish_when_quiet(self._unconfirmed, SNAPSHOT_QUIET_PERIOD_SECONDS)

    def before_update(self, snapshot: bool):
        """Note an update that is about to be applied."""
        if self._unconfirmed is None:
            return
        if snapshot:
            self._snapshot_started = True
            self._last_progress = time.monotonic()
        elif self._snapshot_started:
            self._finish()

    def confirm(self, key):
        """Note that a full value for ``key`` is being stored. Not for a delta, which is applied to a base
        that may itself be out of date."""
        if self._unconfirmed is not None:
            self._unconfirmed.discard(key)

    def _finish_when_quiet(self, resync, delay):
        asyncio.get_running_loop().call_later(delay, self._check_quiet, resync)

    def _check_quiet(self, resync):
        if self._unconfirmed is not resync:
            return  # already finished, or superseded by another reconnect
        remaining = SNAPSHOT_QUIET_PERIOD_SECONDS - (time.monotonic() - self._last_progress)
        if remaining > 0:
            self._finish_when_quiet(resync, remaining)
        else:
            self._finish()

    def _finish(self):
        for key in self._unconfirmed:
            self._contents.pop(key, None)
        self._unconfirmed = None
