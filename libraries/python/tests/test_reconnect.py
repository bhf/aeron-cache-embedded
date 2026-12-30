"""Recovery from dropped connections.

The scripted-server tests need no backend; the ``live`` ones put a severable TCP proxy in front of the backend
named by ``AERON_CACHE_BASE_URL`` / ``AERON_CACHE_WS_URL``.
"""

import asyncio
import json
import os
import time
import uuid
from urllib.parse import urlparse

import pytest
import websockets

from aeron_cache import _reconnect
from aeron_cache.bidi_client import AeronBidiClient
from aeron_cache.client import AeronCacheClient

BASE_URL = os.environ.get("AERON_CACHE_BASE_URL")
WS_URL = os.environ.get("AERON_CACHE_WS_URL")
live = pytest.mark.skipif(not (BASE_URL and WS_URL), reason="no backend configured")

ACK = {"type": "subscribed", "cacheIds": ["c"], "requestId": "sub"}


def add(key, request_id):
    return {"cacheId": "c", "eventType": "ADD_ITEM", "itemKey": key, "itemValue": "v", "requestId": request_id}


async def wait_until(condition, what):
    deadline = time.monotonic() + 15
    while not condition():
        assert time.monotonic() < deadline, f"timed out waiting for {what}"
        await asyncio.sleep(0.02)


class ScriptedServer:
    """Sends each connection its list of frames; cleanly closes every connection but the last."""

    def __init__(self, *scripts):
        self.scripts = list(scripts)
        self.paths = []

    async def _serve(self, ws, path):
        self.paths.append(path)
        frames = self.scripts.pop(0) if self.scripts else []
        for frame in frames:
            await ws.send(json.dumps(frame))
        if self.scripts:
            return
        await ws.wait_closed()

    async def __aenter__(self):
        self._server = await websockets.serve(self._serve, "127.0.0.1", 0)
        self.url = f"ws://127.0.0.1:{self._server.sockets[0].getsockname()[1]}"
        return self

    async def __aexit__(self, *exc):
        self._server.close()
        await self._server.wait_closed()


@pytest.mark.asyncio
async def test_reconnect_repeats_the_request_and_reports_the_gap():
    log = []
    async with ScriptedServer([ACK, add("a", "sub"), add("b", "cmd")], [ACK, add("a", "sub")]) as server:
        client = AeronCacheClient("http://unused", server.url)
        task = asyncio.create_task(client.subscribe(
            "c", lambda e: log.append((e.itemKey, e.snapshot)), hydrate=True, keys="a,b", mode="patch",
            on_status_change=log.append))
        await wait_until(lambda: len(log) == 6, "updates from the second connection")
        task.cancel()
    assert log == ["Connected", ("a", True), ("b", False), "Disconnected", "Connected", ("a", True)]
    assert server.paths == ["/api/ws/v1/cache/hydrate/c?keys=a%2Cb&mode=patch"] * 2


@pytest.mark.asyncio
async def test_clean_close_backs_off(monkeypatch):
    attempts = []
    monkeypatch.setattr("aeron_cache.client.next_reconnect_delay_seconds", lambda n: attempts.append(n) or 0)
    async with ScriptedServer([], [], [], [ACK]) as server:
        client = AeronCacheClient("http://unused", server.url)
        task = asyncio.create_task(client.subscribe("c", None))
        await wait_until(lambda: len(server.paths) == 4, "the fourth connection")
        task.cancel()
    assert attempts == [0, 1, 2], "connections that deliver nothing must not reset the backoff"


@pytest.mark.asyncio
async def test_resync_drops_deleted_keys_when_the_snapshot_ends():
    contents = {"kept": 1, "deleted": 1}
    resync = _reconnect.SnapshotResync(contents)
    resync.on_reconnect(hydrate=True)
    resync.before_update(snapshot=True)
    resync.confirm("kept")
    assert set(contents) == {"kept", "deleted"}, "old contents stay readable during the snapshot"
    resync.before_update(snapshot=False)
    assert set(contents) == {"kept"}


@pytest.mark.asyncio
async def test_resync_with_an_empty_snapshot_ends_after_the_quiet_period(monkeypatch):
    monkeypatch.setattr(_reconnect, "SNAPSHOT_QUIET_PERIOD_SECONDS", 0.1)
    contents = {"deleted": 1}
    _reconnect.SnapshotResync(contents).on_reconnect(hydrate=True)
    assert contents
    await asyncio.sleep(0.3)
    assert not contents


@pytest.mark.asyncio
async def test_non_hydrating_reconnect_clears():
    contents = {"a": 1}
    _reconnect.SnapshotResync(contents).on_reconnect(hydrate=False)
    assert not contents


class Proxy:
    """Forwards TCP connections to a backend until severed, when existing ones are cut and new ones refused."""

    def __init__(self, target):
        self._target = urlparse(target)
        self._writers = []
        self._up = True

    async def _accept(self, reader, writer):
        if not self._up:
            writer.close()
            return
        server_reader, server_writer = await asyncio.open_connection(self._target.hostname, self._target.port)
        self._writers += [writer, server_writer]
        await asyncio.gather(self._pump(reader, server_writer), self._pump(server_reader, writer))

    @staticmethod
    async def _pump(reader, writer):
        try:
            while data := await reader.read(8192):
                writer.write(data)
        except OSError:
            pass
        writer.close()

    def sever(self):
        self._up = False
        for writer in self._writers:
            writer.transport.abort()
        self._writers.clear()

    def restore(self):
        self._up = True

    async def __aenter__(self):
        self._server = await asyncio.start_server(self._accept, "127.0.0.1", 0)
        self.url = f"ws://127.0.0.1:{self._server.sockets[0].getsockname()[1]}"
        return self

    async def __aexit__(self, *exc):
        self._server.close()
        self.sever()


@live
@pytest.mark.asyncio
async def test_live_embedded_caches_recover_from_an_outage():
    direct = AeronCacheClient(BASE_URL, WS_URL)
    cache_id = f"reconnect-py-{uuid.uuid4()}"
    counter_id = f"{cache_id}-counters"
    await direct.create_cache_async(cache_id)
    await direct.create_counter_cache_async(counter_id)
    for key in ("kept", "deleted"):
        await direct.put_item_async(cache_id, key, '{"v":1}')
        await direct.put_counter_async(counter_id, key, 1)
    async with Proxy(WS_URL) as proxy:
        client = AeronCacheClient(BASE_URL, proxy.url)
        caches = [client.get_cache(cache_id), client.get_object_cache(cache_id), client.get_counter_cache(counter_id)]
        tasks = [asyncio.create_task(c.subscribe(None, hydrate=True)) for c in caches]
        await wait_until(lambda: all(len(c.cache) == 2 for c in caches), "the initial snapshot")

        proxy.sever()
        await direct.delete_item_async(cache_id, "deleted")
        await direct.delete_counter_async(counter_id, "deleted")
        await direct.put_item_async(cache_id, "added", '{"v":2}')
        await direct.put_counter_async(counter_id, "added", 2)
        assert all(len(c.cache) == 2 for c in caches), "contents stay readable during the outage"
        proxy.restore()

        await wait_until(lambda: all(set(c.cache) == {"kept", "added"} for c in caches),
                         "the deleted key to go and the new one to arrive")
        await direct.put_item_async(cache_id, "live", '{"v":3}')
        await wait_until(lambda: caches[0].get("live") and caches[1].get("live"), "live updates to resume")
        for task in tasks:
            task.cancel()


@live
@pytest.mark.asyncio
async def test_live_bidi_subscriber_that_sends_nothing_recovers_from_an_outage():
    direct = AeronCacheClient(BASE_URL, WS_URL)
    cache_id = f"reconnect-py-{uuid.uuid4()}"
    await direct.create_cache_async(cache_id)
    await direct.put_item_async(cache_id, "before", "v")
    log = []
    async with Proxy(WS_URL) as proxy, AeronBidiClient(proxy.url) as client:
        await client.subscribe(cache_id, lambda e: log.append((e.itemKey, e.snapshot)), send_snapshot=True,
                               on_status_change=log.append)
        await wait_until(lambda: len(log) == 2, "the initial snapshot")
        proxy.sever()
        await wait_until(lambda: len(log) == 3, "the drop")
        await direct.delete_item_async(cache_id, "before")
        await direct.put_item_async(cache_id, "during", "v")
        proxy.restore()
        await wait_until(lambda: len(log) == 5, "the new snapshot")
        await direct.put_item_async(cache_id, "after", "v")
        await wait_until(lambda: len(log) == 6, "live updates to resume")
    assert log == ["Connected", ("before", True), "Disconnected", "Connected", ("during", True), ("after", False)]
