import requests
import json
import asyncio
import aiohttp
import websockets
from urllib.parse import urlencode

from ._reconnect import invoke, next_reconnect_delay_seconds
from .embedded_cache import EmbeddedAeronCache
from .embedded_counter_cache import EmbeddedCounterCache
from .embedded_object_cache import EmbeddedObjectCache
from .models import (
    CreateResponse,
    PutItemResponse,
    GetItemResponse,
    DeleteItemResponse,
    DeleteCacheResponse,
    GetCacheResponse,
    ClearCacheResponse,
    CacheUpdateEvent,
    CounterResponse,
    CounterUpdateEvent,
    BulkCacheOpsRequest,
    BulkCacheOpsResponse,
    BulkOperationType,
    PatchItemResponse,
    CancelItemRemovalResponse,
    CacheDetails,
    CacheStatsResponse,
    GetCountersResponse,
    GetTimersResponse,
    GetCacheHashResponse
)

class AeronCacheClient:
    def __init__(self, base_url, ws_url):
        # Trim a trailing slash off the HTTP base URL so a caller-supplied "http://host:8080/"
        # does not produce "//api/v1/..." paths (the WS URL is already trimmed at its use sites).
        self.base_url = base_url.rstrip("/")
        self.ws_url = ws_url

    # --- Sync Operations ---

    def create_cache(self, cache_id) -> CreateResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}"
        response = requests.put(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return CreateResponse(
            cacheId=data.get('cacheId'),
            operationStatus=data.get('operationStatus')
        )

    def put_item(self, cache_id, key, value) -> PutItemResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}"
        response = requests.post(url, json={"key": key, "value": value})
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return PutItemResponse(
            cacheId=data.get('cacheId'),
            key=data.get('key'),
            operationStatus=data.get('operationStatus')
        )

    def put_timed_item(self, cache_id, key, value, ttl) -> PutItemResponse:
        url = f"{self.base_url}/api/v1/cache/timed/{cache_id}"
        response = requests.post(url, json={"key": key, "value": value, "ttl": ttl})
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return PutItemResponse(
            cacheId=data.get('cacheId'),
            key=data.get('key'),
            operationStatus=data.get('operationStatus')
        )

    def get_item(self, cache_id, key) -> GetItemResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}/{key}"
        response = requests.get(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return GetItemResponse(
            cacheId=data.get('cacheId'),
            key=data.get('key'),
            value=data.get('value'),
            operationStatus=data.get('operationStatus')
        )

    def delete_item(self, cache_id, key) -> DeleteItemResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}/{key}"
        response = requests.delete(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return DeleteItemResponse(
            cacheId=data.get('cacheId'),
            key=data.get('key'),
            operationStatus=data.get('operationStatus')
        )
        
    def delete_cache(self, cache_id) -> DeleteCacheResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}"
        response = requests.delete(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return DeleteCacheResponse(
            cacheId=data.get('cacheId'),
            operationStatus=data.get('operationStatus')
        )

    def bulk_ops(self, request: BulkCacheOpsRequest) -> BulkCacheOpsResponse:
        url = f"{self.base_url}/api/v1/cache/bulkops"
        payload = {
            "requestId": request.requestId,
            "operations": [
                {k: (v.value if hasattr(v, 'value') else v) 
                 for k, v in op.__dict__.items() if v is not None}
                for op in request.operations
            ]
        }
        response = requests.post(url, json=payload)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        return BulkCacheOpsResponse.from_dict(response.json())

    # --- Counter Operations (Sync) ---

    def create_counter_cache(self, cache_id) -> CreateResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}"
        response = requests.put(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return CreateResponse(cacheId=data.get('cacheId'), operationStatus=data.get('operationStatus'))

    def put_counter(self, cache_id, key, value) -> PutItemResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}"
        response = requests.post(url, json={"key": key, "value": value})
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return PutItemResponse(cacheId=data.get('cacheId'), key=data.get('key'), operationStatus=data.get('operationStatus'))

    def put_timed_counter(self, cache_id, key, value, ttl) -> PutItemResponse:
        url = f"{self.base_url}/api/v1/counters/timed/{cache_id}"
        response = requests.post(url, json={"key": key, "value": value, "ttl": ttl})
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return PutItemResponse(cacheId=data.get('cacheId'), key=data.get('key'), operationStatus=data.get('operationStatus'))

    def get_counter(self, cache_id, key) -> CounterResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}/{key}"
        response = requests.get(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return CounterResponse(cacheId=data.get('cacheId'), key=data.get('key'), value=data.get('value'), operationStatus=data.get('operationStatus'))

    def delete_counter(self, cache_id, key) -> DeleteItemResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}/{key}"
        response = requests.delete(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return DeleteItemResponse(cacheId=data.get('cacheId'), key=data.get('key'), operationStatus=data.get('operationStatus'))

    def delete_counter_cache(self, cache_id) -> DeleteCacheResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}"
        response = requests.delete(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return DeleteCacheResponse(cacheId=data.get('cacheId'), operationStatus=data.get('operationStatus'))

    def increment_counter(self, cache_id, key, amount) -> CounterResponse:
        return self._counter_op("increment", cache_id, {"key": key, "amount": amount})

    def decrement_counter(self, cache_id, key, amount) -> CounterResponse:
        return self._counter_op("decrement", cache_id, {"key": key, "amount": amount})

    def set_counter(self, cache_id, key, value) -> CounterResponse:
        return self._counter_op("set", cache_id, {"key": key, "value": value})

    def _counter_op(self, op, cache_id, body) -> CounterResponse:
        url = f"{self.base_url}/api/v1/counters/{op}/{cache_id}"
        response = requests.post(url, json=body)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return CounterResponse(cacheId=data.get('cacheId'), key=data.get('key'), value=data.get('value'), operationStatus=data.get('operationStatus'))

    # --- Additional Cache Operations (Sync) ---

    def patch_item(self, cache_id, key, value) -> PatchItemResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}/{key}"
        response = requests.patch(url, json={"value": value})
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return PatchItemResponse(cacheId=data.get('cacheId'), key=data.get('key'), operationStatus=data.get('operationStatus'))

    def cancel_item_removal(self, cache_id, key) -> CancelItemRemovalResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}/{key}/cancel-removal"
        response = requests.post(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return CancelItemRemovalResponse(cacheId=data.get('cacheId'), key=data.get('key'), operationStatus=data.get('operationStatus'))

    def get_caches(self) -> list[CacheDetails]:
        url = f"{self.base_url}/api/v1/caches"
        response = requests.get(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        return [CacheDetails(**item) for item in response.json()]

    def get_stats(self) -> CacheStatsResponse:
        url = f"{self.base_url}/api/v1/stats"
        response = requests.get(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        return CacheStatsResponse(**response.json())

    def get_timers(self) -> GetTimersResponse:
        url = f"{self.base_url}/api/v1/timers"
        response = requests.get(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        return GetTimersResponse.from_dict(response.json())

    def get_cache_hash(self, cache_id) -> GetCacheHashResponse:
        url = f"{self.base_url}/api/v1/cache/hash/{cache_id}"
        response = requests.get(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        return GetCacheHashResponse.from_dict(response.json())

    # --- Additional Counter Operations (Sync) ---

    def get_counter_items(self, cache_id) -> GetCountersResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}"
        response = requests.get(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        return GetCountersResponse.from_dict(response.json())

    def clear_counter_cache(self, cache_id) -> ClearCacheResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}"
        response = requests.patch(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        return ClearCacheResponse(**response.json())

    def cancel_counter_item_removal(self, cache_id, key) -> CancelItemRemovalResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}/{key}/cancel-removal"
        response = requests.post(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        data = response.json()
        return CancelItemRemovalResponse(cacheId=data.get('cacheId'), key=data.get('key'), operationStatus=data.get('operationStatus'))

    def get_counter_cache_hash(self, cache_id) -> GetCacheHashResponse:
        url = f"{self.base_url}/api/v1/counters/hash/{cache_id}"
        response = requests.get(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        return GetCacheHashResponse.from_dict(response.json())

    def get_counter_caches(self) -> list[CacheDetails]:
        url = f"{self.base_url}/api/v1/counters-caches"
        response = requests.get(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        return [CacheDetails(**item) for item in response.json()]

    def get_counter_stats(self) -> CacheStatsResponse:
        url = f"{self.base_url}/api/v1/counters-stats"
        response = requests.get(url)
        if response.status_code >= 400 and response.status_code not in [400, 401, 404]:
             response.raise_for_status()
        return CacheStatsResponse(**response.json())

    # --- Async Operations ---

    async def create_cache_async(self, cache_id) -> CreateResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}"
        async with aiohttp.ClientSession() as session:
            async with session.put(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return CreateResponse(
                    cacheId=data.get('cacheId'),
                    operationStatus=data.get('operationStatus')
                )

    async def put_item_async(self, cache_id, key, value) -> PutItemResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}"
        async with aiohttp.ClientSession() as session:
            async with session.post(url, json={"key": key, "value": value}) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return PutItemResponse(
                    cacheId=data.get('cacheId'),
                    key=data.get('key'),
                    operationStatus=data.get('operationStatus')
                )

    async def put_timed_item_async(self, cache_id, key, value, ttl) -> PutItemResponse:
        url = f"{self.base_url}/api/v1/cache/timed/{cache_id}"
        async with aiohttp.ClientSession() as session:
            async with session.post(url, json={"key": key, "value": value, "ttl": ttl}) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return PutItemResponse(
                    cacheId=data.get('cacheId'),
                    key=data.get('key'),
                    operationStatus=data.get('operationStatus')
                )

    async def get_item_async(self, cache_id, key) -> GetItemResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}/{key}"
        async with aiohttp.ClientSession() as session:
            async with session.get(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return GetItemResponse(
                    cacheId=data.get('cacheId'),
                    key=data.get('key'),
                    value=data.get('value'),
                    operationStatus=data.get('operationStatus')
                )

    async def delete_item_async(self, cache_id, key) -> DeleteItemResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}/{key}"
        async with aiohttp.ClientSession() as session:
            async with session.delete(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return DeleteItemResponse(
                    cacheId=data.get('cacheId'),
                    key=data.get('key'),
                    operationStatus=data.get('operationStatus')
                )
        
    def get_cache_items(self, cache_id) -> GetCacheResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}"
        response = requests.get(url)
        return GetCacheResponse.from_dict(response.json())

    def clear_cache(self, cache_id) -> ClearCacheResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}"
        response = requests.patch(url)
        return ClearCacheResponse(**response.json())

    async def get_cache_async(self, cache_id) -> GetCacheResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}"
        async with aiohttp.ClientSession() as session:
            async with session.get(url) as response:
                return GetCacheResponse.from_dict(await response.json())

    async def clear_cache_async(self, cache_id) -> ClearCacheResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}"
        async with aiohttp.ClientSession() as session:
            async with session.patch(url) as response:
                return ClearCacheResponse(**await response.json())

    async def delete_cache_async(self, cache_id) -> DeleteCacheResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}"
        async with aiohttp.ClientSession() as session:
            async with session.delete(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return DeleteCacheResponse(
                    cacheId=data.get('cacheId'),
                    operationStatus=data.get('operationStatus')
                )

    async def bulk_ops_async(self, request: BulkCacheOpsRequest) -> BulkCacheOpsResponse:
        url = f"{self.base_url}/api/v1/cache/bulkops"
        payload = {
            "requestId": request.requestId,
            "operations": [
                {k: (v.value if isinstance(v, BulkOperationType) else v) 
                 for k, v in op.__dict__.items() if v is not None}
                for op in request.operations
            ]
        }
        async with aiohttp.ClientSession() as session:
            async with session.post(url, json=payload) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return BulkCacheOpsResponse.from_dict(data)

    # --- Counter Operations (Async) ---

    async def create_counter_cache_async(self, cache_id) -> CreateResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}"
        async with aiohttp.ClientSession() as session:
            async with session.put(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return CreateResponse(cacheId=data.get('cacheId'), operationStatus=data.get('operationStatus'))

    async def put_counter_async(self, cache_id, key, value) -> PutItemResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}"
        async with aiohttp.ClientSession() as session:
            async with session.post(url, json={"key": key, "value": value}) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return PutItemResponse(cacheId=data.get('cacheId'), key=data.get('key'), operationStatus=data.get('operationStatus'))

    async def put_timed_counter_async(self, cache_id, key, value, ttl) -> PutItemResponse:
        url = f"{self.base_url}/api/v1/counters/timed/{cache_id}"
        async with aiohttp.ClientSession() as session:
            async with session.post(url, json={"key": key, "value": value, "ttl": ttl}) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return PutItemResponse(cacheId=data.get('cacheId'), key=data.get('key'), operationStatus=data.get('operationStatus'))

    async def get_counter_async(self, cache_id, key) -> CounterResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}/{key}"
        async with aiohttp.ClientSession() as session:
            async with session.get(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return CounterResponse(cacheId=data.get('cacheId'), key=data.get('key'), value=data.get('value'), operationStatus=data.get('operationStatus'))

    async def delete_counter_async(self, cache_id, key) -> DeleteItemResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}/{key}"
        async with aiohttp.ClientSession() as session:
            async with session.delete(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return DeleteItemResponse(cacheId=data.get('cacheId'), key=data.get('key'), operationStatus=data.get('operationStatus'))

    async def delete_counter_cache_async(self, cache_id) -> DeleteCacheResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}"
        async with aiohttp.ClientSession() as session:
            async with session.delete(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return DeleteCacheResponse(cacheId=data.get('cacheId'), operationStatus=data.get('operationStatus'))

    async def increment_counter_async(self, cache_id, key, amount) -> CounterResponse:
        return await self._counter_op_async("increment", cache_id, {"key": key, "amount": amount})

    async def decrement_counter_async(self, cache_id, key, amount) -> CounterResponse:
        return await self._counter_op_async("decrement", cache_id, {"key": key, "amount": amount})

    async def set_counter_async(self, cache_id, key, value) -> CounterResponse:
        return await self._counter_op_async("set", cache_id, {"key": key, "value": value})

    async def _counter_op_async(self, op, cache_id, body) -> CounterResponse:
        url = f"{self.base_url}/api/v1/counters/{op}/{cache_id}"
        async with aiohttp.ClientSession() as session:
            async with session.post(url, json=body) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return CounterResponse(cacheId=data.get('cacheId'), key=data.get('key'), value=data.get('value'), operationStatus=data.get('operationStatus'))

    # --- Additional Cache Operations (Async) ---

    async def patch_item_async(self, cache_id, key, value) -> PatchItemResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}/{key}"
        async with aiohttp.ClientSession() as session:
            async with session.patch(url, json={"value": value}) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return PatchItemResponse(cacheId=data.get('cacheId'), key=data.get('key'), operationStatus=data.get('operationStatus'))

    async def cancel_item_removal_async(self, cache_id, key) -> CancelItemRemovalResponse:
        url = f"{self.base_url}/api/v1/cache/{cache_id}/{key}/cancel-removal"
        async with aiohttp.ClientSession() as session:
            async with session.post(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return CancelItemRemovalResponse(cacheId=data.get('cacheId'), key=data.get('key'), operationStatus=data.get('operationStatus'))

    async def get_caches_async(self) -> list[CacheDetails]:
        url = f"{self.base_url}/api/v1/caches"
        async with aiohttp.ClientSession() as session:
            async with session.get(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return [CacheDetails(**item) for item in data]

    async def get_stats_async(self) -> CacheStatsResponse:
        url = f"{self.base_url}/api/v1/stats"
        async with aiohttp.ClientSession() as session:
            async with session.get(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                return CacheStatsResponse(**await response.json())

    async def get_timers_async(self) -> GetTimersResponse:
        url = f"{self.base_url}/api/v1/timers"
        async with aiohttp.ClientSession() as session:
            async with session.get(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                return GetTimersResponse.from_dict(await response.json())

    async def get_cache_hash_async(self, cache_id) -> GetCacheHashResponse:
        url = f"{self.base_url}/api/v1/cache/hash/{cache_id}"
        async with aiohttp.ClientSession() as session:
            async with session.get(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                return GetCacheHashResponse.from_dict(await response.json())

    # --- Additional Counter Operations (Async) ---

    async def get_counter_items_async(self, cache_id) -> GetCountersResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}"
        async with aiohttp.ClientSession() as session:
            async with session.get(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                return GetCountersResponse.from_dict(await response.json())

    async def clear_counter_cache_async(self, cache_id) -> ClearCacheResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}"
        async with aiohttp.ClientSession() as session:
            async with session.patch(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                return ClearCacheResponse(**await response.json())

    async def cancel_counter_item_removal_async(self, cache_id, key) -> CancelItemRemovalResponse:
        url = f"{self.base_url}/api/v1/counters/{cache_id}/{key}/cancel-removal"
        async with aiohttp.ClientSession() as session:
            async with session.post(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return CancelItemRemovalResponse(cacheId=data.get('cacheId'), key=data.get('key'), operationStatus=data.get('operationStatus'))

    async def get_counter_cache_hash_async(self, cache_id) -> GetCacheHashResponse:
        url = f"{self.base_url}/api/v1/counters/hash/{cache_id}"
        async with aiohttp.ClientSession() as session:
            async with session.get(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                return GetCacheHashResponse.from_dict(await response.json())

    async def get_counter_caches_async(self) -> list[CacheDetails]:
        url = f"{self.base_url}/api/v1/counters-caches"
        async with aiohttp.ClientSession() as session:
            async with session.get(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                data = await response.json()
                return [CacheDetails(**item) for item in data]

    async def get_counter_stats_async(self) -> CacheStatsResponse:
        url = f"{self.base_url}/api/v1/counters-stats"
        async with aiohttp.ClientSession() as session:
            async with session.get(url) as response:
                if response.status >= 400 and response.status not in [400, 401, 404]:
                    response.raise_for_status()
                return CacheStatsResponse(**await response.json())

    # --- WebSocket ---

    def get_cache(self, cache_id: str) -> EmbeddedAeronCache:
        return EmbeddedAeronCache(self, cache_id)

    def get_counter_cache(self, cache_id: str) -> EmbeddedCounterCache:
        return EmbeddedCounterCache(self, cache_id)

    def get_object_cache(self, cache_id: str) -> EmbeddedObjectCache:
        return EmbeddedObjectCache(self, cache_id)

    @staticmethod
    def _ws_query(keys=None, mode=None) -> str:
        """Build the optional WebSocket query string for key filters and subscription mode."""
        params = {}
        if keys is not None:
            params["keys"] = keys if isinstance(keys, str) else ",".join(keys)
        if mode is not None:
            params["mode"] = mode.value if hasattr(mode, "value") else mode
        return ("?" + urlencode(params)) if params else ""

    async def subscribe(self, cache_ids: str, on_message, hydrate: bool = False, keys=None, mode=None, on_status_change=None):
        """
        Subscribe to updates for one or more caches.
        :param cache_ids: Comma-separated list of cache IDs.
        :param on_message: Callback for incoming messages.
        :param hydrate: Whether to request initial hydration.
        :param keys: Optional key filter(s) — a comma-separated string or list of ``cacheId:key`` / bare ``key`` tokens.
        :param mode: Optional subscription mode, ``"full"`` (default) or ``"patch"`` (cache-only; emits PATCH_ITEM events).
        :param on_status_change: Optional callback given ``"Connected"`` on every connect and ``"Disconnected"``
            when an established connection drops. A ``"Connected"`` after a ``"Disconnected"`` marks a gap:
            changes made in between are not streamed, and with ``hydrate`` the events that follow with
            ``snapshot`` set are the complete current contents, so a key missing from them was deleted.
        """
        prefix = "/api/ws/v1/cache/hydrate" if hydrate else "/api/ws/v1/cache"
        if "," in cache_ids:
            prefix = "/api/ws/v1/caches/hydrate" if hydrate else "/api/ws/v1/caches"

        uri = f"{self.ws_url.rstrip('/')}{prefix}/{cache_ids}{self._ws_query(keys, mode)}"

        await self._stream(uri, CacheUpdateEvent, on_message, on_status_change)

    async def subscribe_counter(self, cache_ids: str, on_message, hydrate: bool = False, keys=None, on_status_change=None):
        """
        Subscribe to updates for one or more counter caches.
        :param cache_ids: Comma-separated list of counter cache IDs.
        :param on_message: Callback for incoming messages.
        :param hydrate: Whether to request initial hydration.
        :param keys: Optional key filter(s) — a comma-separated string or list of ``cacheId:key`` / bare ``key`` tokens.
            (Patch ``mode`` is cache-only and is not supported for counter subscriptions.)
        :param on_status_change: Optional callback given ``"Connected"`` on every connect and ``"Disconnected"``
            when an established connection drops. A ``"Connected"`` after a ``"Disconnected"`` marks a gap:
            changes made in between are not streamed, and with ``hydrate`` the events that follow with
            ``snapshot`` set are the complete current contents, so a key missing from them was deleted.
        """
        prefix = "/api/ws/v1/counter/hydrate" if hydrate else "/api/ws/v1/counter"
        if "," in cache_ids:
            prefix = "/api/ws/v1/counters/hydrate" if hydrate else "/api/ws/v1/counters"

        uri = f"{self.ws_url.rstrip('/')}{prefix}/{cache_ids}{self._ws_query(keys)}"

        await self._stream(uri, CounterUpdateEvent, on_message, on_status_change)

    async def _stream(self, uri, event_type, on_message, on_status_change):
        """Deliver updates from ``uri``, reconnecting to it whenever the connection ends, until cancelled."""
        attempt = 0
        while True:
            connected = False
            reason = "connection closed by server"
            try:
                async with websockets.connect(uri) as websocket:
                    connected = True
                    await invoke(on_status_change, "Connected")
                    subscription_id = None
                    async for message in websocket:
                        # Reset on data rather than on connecting, so a server that accepts and then drops
                        # connections is still backed off from.
                        attempt = 0
                        data = json.loads(message)
                        if data.get("type") == "subscribed":
                            subscription_id = data.get("requestId")
                            continue
                        event = event_type.from_dict(data)
                        # Snapshot entries carry the subscription's own id; live updates carry the id of the
                        # request that caused them.
                        event.snapshot = subscription_id is not None and event.requestId == subscription_id
                        await invoke(on_message, event)
            except Exception as e:
                reason = e
            # A clean close ends the loop above without an exception, so both paths back off here.
            if connected:
                await invoke(on_status_change, "Disconnected")
            delay = next_reconnect_delay_seconds(attempt)
            attempt += 1
            print(f"WebSocket error: {reason}. Reconnecting in {delay:.1f}s...")
            await asyncio.sleep(delay)
