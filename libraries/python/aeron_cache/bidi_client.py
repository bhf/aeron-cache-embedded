"""
Bidirectional WebSocket transport for Aeron Cache.

A single WebSocket connection to ``/api/ws/v1/bidi`` carries the full cache + counter command
surface plus dynamic subscribe/unsubscribe, multiplexed by a client-minted ``correlationId`` that
the server echoes on every correlated frame. This is the JSON/WebSocket analogue of the Aeron
gateway transport, and an alternative to the HTTP+WS :class:`AeronCacheClient`.

The API is async (the connection is persistent); method names and response models mirror the
HTTP client.
"""

import asyncio
import json
import uuid

import websockets

from .models import (
    CreateResponse,
    PutItemResponse,
    GetItemResponse,
    DeleteItemResponse,
    DeleteCacheResponse,
    ClearCacheResponse,
    GetCacheResponse,
    GetCountersResponse,
    GetCacheHashResponse,
    CacheItem,
    CounterItem,
    CounterResponse,
    PatchItemResponse,
    CancelItemRemovalResponse,
    StatEntry,
    CacheDetails,
    TimerInfo,
    BulkCacheOpsRequest,
    BulkCacheOpsResponse,
    CacheOperationResponse,
    CacheUpdateEvent,
    CounterUpdateEvent,
)


class BidiError(Exception):
    """An error frame correlated to a request."""

    def __init__(self, status, message):
        super().__init__(f"{status}: {message}")
        self.status = status
        self.message = message


class BidiSubscription:
    """Handle for an active subscription; ``await close()`` to unsubscribe."""

    def __init__(self, client, correlation_id, cache_id, counters):
        self._client = client
        self.correlation_id = correlation_id
        self.cache_id = cache_id
        self.counters = counters

    async def close(self):
        await self._client._unsubscribe(self.correlation_id, self.cache_id, self.counters)


# Pause before replaying subscriptions onto a freshly reconnected socket. An involuntary drop is
# noticed by the client (the read loop ends) before the server has finished reaping the dropped
# connection's subscriptions. If the replayed SUBSCRIBE lands during that window the server's late
# teardown clobbers the fresh registration, and the subscription silently stops delivering with no
# error (the server still acks it). A short settle lets the reap complete first. Measured: with a
# near-instant reconnect the replay is clobbered ~90% of the time; a 50ms settle removed it entirely
# across repeated runs, and this margin is well above that while costing nothing outside reconnect.
_RESUBSCRIBE_SETTLE_SECONDS = 0.25


class AeronBidiClient:
    def __init__(self, ws_url, request_timeout: float = 10.0):
        self.ws_url = ws_url.rstrip("/")
        self.request_timeout = request_timeout
        self._ws = None
        self._reader_task = None
        self._closed = False
        self._connect_lock = asyncio.Lock()
        # correlationId -> asyncio.Future for single-response commands
        self._pending = {}
        # correlationId -> {"items": {}, "cacheId": str, "status": str, "future": Future}
        self._entries = {}
        # correlationId -> {"stats": [], "status": str, "future": Future}
        self._stats = {}
        # correlationId -> {"timers": [], "status": str, "future": Future}
        self._timers = {}
        # correlationId -> {"operations": [], "future": Future}
        self._bulk = {}
        # correlationId -> Future resolving to the ack's cacheIds
        self._sub_acks = {}
        # cacheId -> list of {"cid", "on_message", "counters"}. Stream updates are routed by cacheId
        # because the server stamps streamUpdate.correlationId with the *causing command's* id
        # (the update's requestId), not the subscription's id.
        self._subs = {}

    # ------------------------------------------------------------------ lifecycle

    async def connect(self):
        if self._closed:
            raise ConnectionError("AeronBidiClient is closed")
        if self._ws is not None:
            return
        async with self._connect_lock:
            if self._closed:
                raise ConnectionError("AeronBidiClient is closed")
            if self._ws is not None:
                return
            reconnecting = bool(self._subs)
            ws = await websockets.connect(f"{self.ws_url}/api/ws/v1/bidi")
            self._ws = ws
            self._reader_task = asyncio.create_task(self._read_loop(ws))
            if reconnecting:
                # Let the server reap the dropped connection's subscriptions before replaying,
                # otherwise its late teardown clobbers the fresh registration (see the constant).
                await asyncio.sleep(_RESUBSCRIBE_SETTLE_SECONDS)
                # Resume streaming for subscriptions that outlived the dropped connection.
                await self._resubscribe_all(ws)

    async def close(self):
        self._closed = True
        ws = self._ws
        self._ws = None
        if self._reader_task is not None:
            self._reader_task.cancel()
            self._reader_task = None
        if ws is not None:
            await ws.close()
        self._fail_all(ConnectionError("AeronBidiClient closed"))

    async def __aenter__(self):
        await self.connect()
        return self

    async def __aexit__(self, *exc):
        await self.close()

    # ------------------------------------------------------------------ reader / dispatch

    async def _read_loop(self, ws):
        try:
            async for raw in ws:
                try:
                    self._dispatch(json.loads(raw))
                except Exception:
                    pass
        except asyncio.CancelledError:
            raise
        except Exception as e:
            self._fail_all(e)
        finally:
            # The connection ended (drop or clean server close — the latter ends the async-for with
            # no exception). Clear it so the next send reconnects, unless an explicit close() or a
            # newer connection has already replaced it.
            if self._ws is ws:
                self._ws = None
                self._reader_task = None
                self._fail_all(ConnectionError("bidi connection closed"))

    def _dispatch(self, msg):
        msg_type = msg.get("type")
        cid = msg.get("correlationId")
        if msg_type == "commandResponse":
            fut = self._pending.pop(cid, None)
            if fut is not None and not fut.done():
                fut.set_result(msg)
        elif msg_type == "hash":
            # A content-hash reply is a single frame (not a batch), correlated like a command
            # response, so it resolves the pending future registered by get_cache_hash.
            fut = self._pending.pop(cid, None)
            if fut is not None and not fut.done():
                fut.set_result(msg)
        elif msg_type == "entries":
            acc = self._entries.get(cid)
            if acc is not None:
                acc["items"].update(msg.get("items") or {})
                acc["cacheId"] = msg.get("cacheId")
                acc["status"] = msg.get("status")
                if msg.get("hash") is not None:
                    acc["hash"] = msg.get("hash")
                if msg.get("endOfBatch"):
                    self._entries.pop(cid, None)
                    if not acc["future"].done():
                        acc["future"].set_result(acc)
        elif msg_type == "stats":
            acc = self._stats.get(cid)
            if acc is not None:
                acc["stats"].extend(msg.get("stats") or [])
                acc["status"] = msg.get("status")
                if msg.get("endOfBatch"):
                    self._stats.pop(cid, None)
                    if not acc["future"].done():
                        acc["future"].set_result(acc)
        elif msg_type == "timers":
            acc = self._timers.get(cid)
            if acc is not None:
                acc["timers"].extend(msg.get("timers") or [])
                acc["status"] = msg.get("status")
                if msg.get("endOfBatch"):
                    self._timers.pop(cid, None)
                    if not acc["future"].done():
                        acc["future"].set_result(acc)
        elif msg_type == "bulkResponse":
            acc = self._bulk.get(cid)
            if acc is not None:
                acc["operations"].extend(msg.get("operationResponses") or [])
                if msg.get("endOfBatch"):
                    self._bulk.pop(cid, None)
                    if not acc["future"].done():
                        acc["future"].set_result(acc)
        elif msg_type == "subscribed":
            fut = self._sub_acks.pop(cid, None)
            if fut is not None and not fut.done():
                fut.set_result(msg.get("cacheIds") or [])
        elif msg_type == "streamUpdate":
            self._dispatch_stream_update(cid, msg)
        elif msg_type == "error":
            self._dispatch_error(cid, msg)

    def _dispatch_stream_update(self, cid, msg):
        cache_id = msg.get("cacheId")
        subs = self._subs.get(cache_id)
        if not subs:
            return
        value = msg.get("value")
        for sub in list(subs):
            on_message = sub["on_message"]
            if sub["counters"]:
                event = CounterUpdateEvent(
                    cacheId=cache_id,
                    eventType=msg.get("eventType"),
                    requestId=cid,
                    itemKey=msg.get("key"),
                    itemValue=(int(value) if value is not None else None),
                )
            else:
                event = CacheUpdateEvent(
                    cacheId=cache_id,
                    eventType=msg.get("eventType"),
                    requestId=cid,
                    itemKey=msg.get("key"),
                    itemValue=(str(value) if value is not None else None),
                )
            if asyncio.iscoroutinefunction(on_message):
                asyncio.create_task(on_message(event))
            else:
                on_message(event)

    def _dispatch_error(self, cid, msg):
        err = BidiError(msg.get("status"), msg.get("message"))
        if cid is None:
            return
        fut = self._pending.pop(cid, None)
        if fut is not None and not fut.done():
            fut.set_exception(err)
            return
        acc = (self._entries.pop(cid, None) or self._stats.pop(cid, None)
               or self._timers.pop(cid, None) or self._bulk.pop(cid, None)
               or self._sub_acks.pop(cid, None))
        if acc is not None:
            future = acc["future"] if isinstance(acc, dict) else acc
            if not future.done():
                future.set_exception(err)

    def _fail_all(self, exc):
        for fut in self._pending.values():
            if not fut.done():
                fut.set_exception(exc)
        self._pending.clear()
        for acc in (list(self._entries.values()) + list(self._stats.values())
                    + list(self._timers.values()) + list(self._bulk.values())):
            if not acc["future"].done():
                acc["future"].set_exception(exc)
        self._entries.clear()
        self._stats.clear()
        self._timers.clear()
        self._bulk.clear()
        for fut in self._sub_acks.values():
            if not fut.done():
                fut.set_exception(exc)
        self._sub_acks.clear()

    # ------------------------------------------------------------------ send helpers

    async def _resubscribe_all(self, ws):
        """Re-send a SUBSCRIBE frame for every tracked subscription, reusing its original
        correlationId and parameters. Writes directly to the freshly opened socket (not via
        :meth:`_send`) to avoid re-entering :meth:`connect`.
        """
        for cache_id, subs in list(self._subs.items()):
            for sub in subs:
                selector = {"cacheId": cache_id}
                if sub.get("key") is not None:
                    selector["key"] = sub["key"]
                if sub.get("mode") is not None:
                    selector["mode"] = sub["mode"]
                try:
                    await ws.send(json.dumps({
                        "type": "subscribe", "correlationId": sub["cid"],
                        "counters": sub["counters"], "sendSnapshot": sub.get("send_snapshot", False),
                        "caches": [selector],
                    }))
                except Exception:
                    pass

    async def _send(self, frame):
        await self.connect()
        await self._ws.send(json.dumps(frame))

    async def _command(self, op, cache_id=None, key=None, value=None, ttl=0, counter_value=0):
        cid = str(uuid.uuid4())
        fut = asyncio.get_event_loop().create_future()
        self._pending[cid] = fut
        await self._send({
            "type": "command", "correlationId": cid, "op": op,
            "cacheId": cache_id, "key": key, "value": value,
            "ttl": ttl, "counterValue": counter_value,
        })
        try:
            return await asyncio.wait_for(fut, self.request_timeout)
        finally:
            self._pending.pop(cid, None)

    async def _batched(self, op, cache_id, kind):
        cid = str(uuid.uuid4())
        fut = asyncio.get_event_loop().create_future()
        acc = {"items": {}, "stats": [], "cacheId": cache_id, "status": None, "hash": 0, "future": fut}
        (self._entries if kind == "entries" else self._stats)[cid] = acc
        await self._send({
            "type": "command", "correlationId": cid, "op": op,
            "cacheId": cache_id, "key": None, "value": None, "ttl": 0, "counterValue": 0,
        })
        try:
            return await asyncio.wait_for(fut, self.request_timeout)
        finally:
            self._entries.pop(cid, None)
            self._stats.pop(cid, None)

    # ------------------------------------------------------------------ cache commands

    async def create_cache(self, cache_id) -> CreateResponse:
        r = await self._command("CREATE_CACHE", cache_id)
        return CreateResponse(cacheId=r.get("cacheId"), operationStatus=r.get("status"))

    async def put_item(self, cache_id, key, value) -> PutItemResponse:
        return await self.put_timed_item(cache_id, key, value, 0)

    async def put_timed_item(self, cache_id, key, value, ttl) -> PutItemResponse:
        r = await self._command("ADD_CACHE_ENTRY", cache_id, key, value, ttl=ttl)
        return PutItemResponse(cacheId=r.get("cacheId"), key=r.get("key"), operationStatus=r.get("status"))

    async def patch_item(self, cache_id, key, value) -> PatchItemResponse:
        r = await self._command("PATCH_CACHE_ENTRY", cache_id, key, value)
        return PatchItemResponse(cacheId=r.get("cacheId"), key=r.get("key"), operationStatus=r.get("status"))

    async def get_item(self, cache_id, key) -> GetItemResponse:
        r = await self._command("GET_CACHE_ENTRY", cache_id, key)
        return GetItemResponse(cacheId=r.get("cacheId"), key=r.get("key"), value=r.get("value"), operationStatus=r.get("status"))

    async def delete_item(self, cache_id, key) -> DeleteItemResponse:
        r = await self._command("REMOVE_CACHE_ENTRY", cache_id, key)
        return DeleteItemResponse(cacheId=r.get("cacheId"), key=r.get("key"), operationStatus=r.get("status"))

    async def cancel_item_removal(self, cache_id, key) -> CancelItemRemovalResponse:
        r = await self._command("CANCEL_CACHE_ITEM_REMOVAL", cache_id, key)
        return CancelItemRemovalResponse(cacheId=r.get("cacheId"), key=r.get("key"), operationStatus=r.get("status"))

    async def clear_cache(self, cache_id) -> ClearCacheResponse:
        r = await self._command("CLEAR_CACHE", cache_id)
        return ClearCacheResponse(cacheId=r.get("cacheId"), operationStatus=r.get("status"))

    async def delete_cache(self, cache_id) -> DeleteCacheResponse:
        r = await self._command("DELETE_CACHE", cache_id)
        return DeleteCacheResponse(cacheId=r.get("cacheId"), operationStatus=r.get("status"))

    async def get_cache_items(self, cache_id) -> GetCacheResponse:
        acc = await self._batched("GET_CACHE_ENTRIES", cache_id, "entries")
        items = [CacheItem(key=k, value=v) for k, v in acc["items"].items()]
        return GetCacheResponse(cacheId=acc.get("cacheId"), operationStatus=acc.get("status"), items=items, hash=acc.get("hash", 0))

    async def get_cache_hash(self, cache_id) -> GetCacheHashResponse:
        """Get the content hash of a cache.

        The server replies with a single ``hash`` frame carrying the cache's content hash,
        recomputed only when stale (mirrors the HTTP get_cache_hash endpoint and the gateway
        GatewayHash message).
        """
        r = await self._command("GET_CACHE_HASH", cache_id)
        return GetCacheHashResponse(cacheId=r.get("cacheId"), operationStatus=r.get("status"), hash=r.get("hash", 0))

    async def get_stats(self) -> list:
        acc = await self._batched("GET_CACHE_STATS", None, "stats")
        return [StatEntry(**s) for s in acc["stats"]]

    async def get_caches(self) -> list:
        """List all caches.

        The bidi transport has no dedicated list op; the cache set is derived from the
        GET_CACHE_STATS stream, exactly as the HTTP get_caches endpoint keeps its list current.
        Each CacheDetails carries the cache id and its current item count (size).
        """
        stats = await self.get_stats()
        return [CacheDetails(cacheId=s.cacheId, itemCount=s.size) for s in stats]

    # ------------------------------------------------------------------ timers

    async def get_timers(self) -> list:
        """Request all pending TTL removal timers across caches and counter caches.

        Sends a ``GET_TIMERS`` command (no cacheId, like get_stats) and accumulates the
        server's ``timers`` frames until endOfBatch, returning the full list of
        :class:`TimerInfo` (each tagged ``CACHE`` or ``COUNTER``).
        """
        cid = str(uuid.uuid4())
        fut = asyncio.get_event_loop().create_future()
        acc = {"timers": [], "status": None, "future": fut}
        self._timers[cid] = acc
        await self._send({
            "type": "command", "correlationId": cid, "op": "GET_TIMERS",
            "cacheId": None, "key": None, "value": None, "ttl": 0, "counterValue": 0,
        })
        try:
            result = await asyncio.wait_for(fut, self.request_timeout)
        finally:
            self._timers.pop(cid, None)
        return [TimerInfo(**t) for t in result["timers"]]

    # ------------------------------------------------------------------ bulk operations

    async def bulk_ops(self, request: BulkCacheOpsRequest) -> BulkCacheOpsResponse:
        """Apply a batch of cache/counter operations in one ``bulk`` frame.

        Mirrors :meth:`AeronCacheClient.bulk_ops`. Per-operation results are streamed back
        as one or more ``bulkResponse`` frames, accumulated until endOfBatch; each result
        echoes its operation's requestId, in request order.
        """
        cid = str(uuid.uuid4())
        fut = asyncio.get_event_loop().create_future()
        acc = {"operations": [], "future": fut}
        self._bulk[cid] = acc
        operations = [
            {k: (v.value if hasattr(v, 'value') else v)
             for k, v in op.__dict__.items() if v is not None}
            for op in request.operations
        ]
        await self._send({
            "type": "bulk", "correlationId": cid, "operations": operations,
        })
        try:
            result = await asyncio.wait_for(fut, self.request_timeout)
        finally:
            self._bulk.pop(cid, None)
        known = {"requestId", "status", "cacheId", "key", "value"}
        ops = [
            CacheOperationResponse(**{k: v for k, v in o.items() if k in known})
            for o in result["operations"]
        ]
        return BulkCacheOpsResponse(requestId=request.requestId, operationResponses=ops)

    # ------------------------------------------------------------------ counter commands

    async def create_counter_cache(self, cache_id) -> CreateResponse:
        r = await self._command("CREATE_COUNTER_CACHE", cache_id)
        return CreateResponse(cacheId=r.get("cacheId"), operationStatus=r.get("status"))

    async def put_counter(self, cache_id, key, value) -> PutItemResponse:
        r = await self._command("ADD_COUNTER_ENTRY", cache_id, key, counter_value=value)
        return PutItemResponse(cacheId=r.get("cacheId"), key=r.get("key"), operationStatus=r.get("status"))

    async def put_timed_counter(self, cache_id, key, value, ttl) -> PutItemResponse:
        r = await self._command("ADD_COUNTER_ENTRY", cache_id, key, ttl=ttl, counter_value=value)
        return PutItemResponse(cacheId=r.get("cacheId"), key=r.get("key"), operationStatus=r.get("status"))

    async def get_counter(self, cache_id, key) -> CounterResponse:
        r = await self._command("GET_COUNTER_ENTRY", cache_id, key)
        return self._counter_response(r)

    async def delete_counter(self, cache_id, key) -> DeleteItemResponse:
        r = await self._command("REMOVE_COUNTER_ENTRY", cache_id, key)
        return DeleteItemResponse(cacheId=r.get("cacheId"), key=r.get("key"), operationStatus=r.get("status"))

    async def cancel_counter_item_removal(self, cache_id, key) -> CancelItemRemovalResponse:
        r = await self._command("CANCEL_COUNTER_ITEM_REMOVAL", cache_id, key)
        return CancelItemRemovalResponse(cacheId=r.get("cacheId"), key=r.get("key"), operationStatus=r.get("status"))

    async def clear_counter_cache(self, cache_id) -> ClearCacheResponse:
        r = await self._command("CLEAR_COUNTER_CACHE", cache_id)
        return ClearCacheResponse(cacheId=r.get("cacheId"), operationStatus=r.get("status"))

    async def delete_counter_cache(self, cache_id) -> DeleteCacheResponse:
        r = await self._command("DELETE_COUNTER_CACHE", cache_id)
        return DeleteCacheResponse(cacheId=r.get("cacheId"), operationStatus=r.get("status"))

    async def increment_counter(self, cache_id, key, amount) -> CounterResponse:
        r = await self._command("INCREMENT_COUNTER_ENTRY", cache_id, key, counter_value=amount)
        return self._counter_response(r)

    async def decrement_counter(self, cache_id, key, amount) -> CounterResponse:
        r = await self._command("DECREMENT_COUNTER_ENTRY", cache_id, key, counter_value=amount)
        return self._counter_response(r)

    async def set_counter(self, cache_id, key, value) -> CounterResponse:
        r = await self._command("SET_COUNTER_ENTRY", cache_id, key, counter_value=value)
        return self._counter_response(r)

    async def get_counter_items(self, cache_id) -> GetCountersResponse:
        acc = await self._batched("GET_COUNTER_ENTRIES", cache_id, "entries")
        items = [CounterItem(key=k, value=int(v)) for k, v in acc["items"].items()]
        return GetCountersResponse(cacheId=acc.get("cacheId"), operationStatus=acc.get("status"), items=items, hash=acc.get("hash", 0))

    async def get_counter_cache_hash(self, cache_id) -> GetCacheHashResponse:
        """Get the content hash of a counter cache.

        The server replies with a single ``hash`` frame (mirrors the HTTP get_counter_cache_hash
        endpoint and the gateway GatewayHash message).
        """
        r = await self._command("GET_COUNTER_HASH", cache_id)
        return GetCacheHashResponse(cacheId=r.get("cacheId"), operationStatus=r.get("status"), hash=r.get("hash", 0))

    async def get_counter_stats(self) -> list:
        acc = await self._batched("GET_COUNTER_STATS", None, "stats")
        return [StatEntry(**s) for s in acc["stats"]]

    async def get_counter_caches(self) -> list:
        """List all counter caches, derived from the GET_COUNTER_STATS stream (the bidi
        counterpart of the HTTP get_counter_caches endpoint). Each CacheDetails carries the
        counter cache id and its current size.
        """
        stats = await self.get_counter_stats()
        return [CacheDetails(cacheId=s.cacheId, itemCount=s.size) for s in stats]

    @staticmethod
    def _counter_response(r) -> CounterResponse:
        value = r.get("value")
        return CounterResponse(
            cacheId=r.get("cacheId"), key=r.get("key"),
            value=(int(value) if value not in (None, "") else 0),
            operationStatus=r.get("status"),
        )

    # ------------------------------------------------------------------ subscriptions

    async def subscribe(self, cache_id, on_message, send_snapshot: bool = False, key=None, mode=None) -> BidiSubscription:
        return await self._subscribe(cache_id, on_message, counters=False, send_snapshot=send_snapshot, key=key, mode=mode)

    async def subscribe_counter(self, cache_id, on_message, send_snapshot: bool = False, key=None) -> BidiSubscription:
        return await self._subscribe(cache_id, on_message, counters=True, send_snapshot=send_snapshot, key=key, mode=None)

    async def _subscribe(self, cache_id, on_message, counters, send_snapshot, key, mode) -> BidiSubscription:
        cid = str(uuid.uuid4())
        mode_str = None
        if mode is not None:
            mode_str = mode.value if hasattr(mode, "value") else str(mode).upper()
        selector = {"cacheId": cache_id}
        if key is not None:
            selector["key"] = key
        if mode_str is not None:
            selector["mode"] = mode_str
        # Retain the subscribe parameters so the subscription can be replayed on reconnect.
        self._subs.setdefault(cache_id, []).append({
            "cid": cid, "on_message": on_message, "counters": counters,
            "send_snapshot": send_snapshot, "key": key, "mode": mode_str,
        })
        ack = asyncio.get_event_loop().create_future()
        self._sub_acks[cid] = ack
        await self._send({
            "type": "subscribe", "correlationId": cid, "counters": counters,
            "sendSnapshot": send_snapshot, "caches": [selector],
        })
        try:
            await asyncio.wait_for(ack, self.request_timeout)
        except asyncio.TimeoutError:
            # Proceed without a confirmed ack; updates may still arrive.
            self._sub_acks.pop(cid, None)
        return BidiSubscription(self, cid, cache_id, counters)

    async def _unsubscribe(self, correlation_id, cache_id, counters):
        subs = self._subs.get(cache_id)
        if subs is not None:
            remaining = [s for s in subs if s["cid"] != correlation_id]
            if remaining:
                self._subs[cache_id] = remaining
            else:
                self._subs.pop(cache_id, None)
        await self._send({
            "type": "unsubscribe", "correlationId": str(uuid.uuid4()),
            "counters": counters, "cacheId": cache_id,
        })
