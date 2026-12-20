# Aeron Cache Java Client

This is the Java client library for Aeron Cache.

## Installation

Add the following to your `build.gradle.kts` dependencies:

```kotlin
implementation("com.aeron.cache:aeron-cache-embedded-client:1.0.0")
```

## Usage

```java
import com.aeron.cache.client.AeronCacheClient;
import com.aeron.cache.client.EmbeddedAeronCache;

public class Example {
    public static void main(String[] args) throws Exception {
        AeronCacheClient client = new AeronCacheClient("http://localhost:7070", "ws://localhost:7071");
        EmbeddedAeronCache cache = client.getCache("my-cache");

        // Remote writes
        cache.put("key", "value");

        // Local reads (from embedded cache)
        System.out.println(cache.get("key"));
    }
}
```

## Counters

Counter caches hold `int64` values and add `increment`, `decrement`, `set`, and timed-put operations:

```java
import com.bhf.aeroncache.client.AeronCacheClient;
import com.bhf.aeroncache.client.EmbeddedCounterCache;

AeronCacheClient client = new AeronCacheClient("http://localhost:7070", "ws://localhost:7071");
client.createCounterCache("counter-cache");
EmbeddedCounterCache counters = client.getCounterCache("counter-cache");

counters.put("requests", 10);
counters.increment("requests", 5); // -> 15
counters.decrement("requests", 3); // -> 12
counters.set("requests", 100);     // -> 100
System.out.println(counters.getRemote("requests").getValue());
```

Counter operations are also available via `bulkOps` using the counter `BulkOperationType` values and the `counterValue` field on `CacheOperationRequest`.

## Inspection & management operations

Beyond basic CRUD, the client exposes the full HTTP management surface (each has an `*Async` `CompletableFuture` variant):

```java
client.patchItem("my-cache", "doc", "{\"b\":2}"); // deep-merge into an existing item
client.cancelItemRemoval("my-cache", "key");        // cancel a scheduled TTL removal
client.getCaches();                                 // -> List<CacheDetails> (cacheId, itemCount)
client.getStats();                                  // -> CacheStatsResponse (totals + errorCount)

// Counter equivalents:
client.getCounterItems("counter-cache");            // -> GetCountersResponse (items: List<CounterItem>)
client.clearCounterCache("counter-cache");
client.cancelCounterItemRemoval("counter-cache", "key");
client.getCounterCaches();                           // -> List<CacheDetails>
client.getCounterStats();                            // -> CacheStatsResponse
```

## Transports: HTTP+WS or Aeron

The library offers two transports for the same operations. Pick whichever suits your deployment — you can even use both:

- **HTTP + WebSocket** — [`AeronCacheClient`](src/main/java/com/bhf/aeroncache/client/AeronCacheClient.java): REST for commands, WebSocket for streaming updates. No media driver required.
- **Aeron gateway** — [`AeronGatewayClient`](src/main/java/com/bhf/aeroncache/client/gateway/AeronGatewayClient.java): a single low-latency, bidirectional Aeron connection carrying both commands and streaming updates, using the shared SBE wire protocol (`gateway-schema.xml`).
- **Bidirectional WebSocket** — [`AeronBidiClient`](src/main/java/com/bhf/aeroncache/client/bidi/AeronBidiClient.java): a single WebSocket connection to `/api/ws/v1/bidi` carrying the full cache + counter command surface plus dynamic subscribe/unsubscribe as JSON frames. The JSON/WebSocket analogue of the Aeron gateway, with no media driver required.

Enable the Aeron gateway on the backend with `-Daeron.gateway.enabled=true` (or `AERON_GATEWAY_ENABLED=true`). By default it binds the request endpoint on port `7075` (stream `100`) and the response control endpoint on port `7076` (stream `101`), over **UDP**. The gateway also supports **IPC** (`GATEWAY_TRANSPORT_MEDIA=ipc` on the backend) for clients co-located on the same host and media driver — see [Aeron transport media](#aeron-transport-media) below.

### Aeron usage

`AeronGatewayClient` mirrors the HTTP client's method names and response models, but is asynchronous: each method has a `CompletableFuture` variant, and the synchronous variant simply blocks on it.

```java
import com.bhf.aeroncache.client.gateway.AeronGatewayClient;
import com.bhf.aeroncache.client.gateway.GatewaySubscription;
import io.aeron.driver.MediaDriver;

import java.util.concurrent.TimeUnit;

// An embedded media driver keeps the example self-contained; the gateway is reached over UDP.
try (MediaDriver driver = MediaDriver.launchEmbedded();
     AeronGatewayClient client = AeronGatewayClient.connect(driver.aeronDirectoryName(), "127.0.0.1")) {

    client.awaitConnected(10, TimeUnit.SECONDS);

    client.createCache("my-cache");
    client.putItem("my-cache", "key", "value");
    System.out.println(client.getItem("my-cache", "key").getValue());

    // Streaming updates over the same connection; closing the handle unsubscribes.
    try (GatewaySubscription sub = client.subscribe("my-cache",
            e -> System.out.println(e.getEventType() + " " + e.getItemKey() + "=" + e.getItemValue()))) {
        client.putItem("my-cache", "streamed", "value");
        Thread.sleep(1000);
    }

    // Counters ride the same transport.
    client.createCounterCache("counters");
    client.incrementCounter("counters", "hits", 5);
}
```

### Aeron transport media

`AeronGatewayClient` and the lower-level `GatewayClient` connect over **UDP** by default. They also support **IPC** via `TransportMedia.IPC` — lower latency, no network stack, but the client and gateway server must share the same media driver (same host, same `aeron.dir`/`AERON_DIR`):

```java
import com.bhf.aeroncache.client.gateway.AeronGatewayClient;

// aeronDir must be the SAME directory the gateway server's media driver is using
// (start the backend with GATEWAY_TRANSPORT_MEDIA=ipc AERON_DIR=<aeronDir>).
try (AeronGatewayClient client = AeronGatewayClient.connectIpc(aeronDir)) {
    client.awaitConnected(10, TimeUnit.SECONDS);
    client.createCache("my-cache");
}
```

For IPC there is no embedded media driver to launch and no host/port to reach — `connectIpc` connects to the driver already running at `aeronDir`, which must be the same one the gateway server was started with.

The Aeron transport also exposes operations not available over HTTP+WS: `getCacheItems` / `getCounterItems` (full snapshots), `getStats` / `getCounterStats`, and `clearCache`. `getCaches()` / `getCounterCaches()` return `List<CacheDetails>` (cacheId, itemCount) as on the HTTP client — the gateway has no dedicated list op, so the list is derived from the stats response, which is how the HTTP endpoint keeps its list current too. `getCacheHash` / `getCounterCacheHash` return the cache's content hash (as on the HTTP client), and `getCacheItems` / `getCounterItems` carry the same hash on their response.

### Bidirectional WebSocket usage

`AeronBidiClient` multiplexes every command and subscription over one persistent WebSocket connection, correlating each request/response by a client-minted `correlationId`. Like the gateway client, each operation has a `CompletableFuture` variant and a synchronous variant that blocks on it. The connection is established lazily on first use (or eagerly via `connect()`).

```java
import com.bhf.aeroncache.client.bidi.AeronBidiClient;
import com.bhf.aeroncache.client.bidi.BidiSubscription;

// Derive the ws URL from your backend (http -> ws); the client appends /api/ws/v1/bidi.
try (AeronBidiClient client = new AeronBidiClient("ws://localhost:7071")) {

    client.createCache("my-cache");
    client.putItem("my-cache", "key", "value");
    System.out.println(client.getItem("my-cache", "key").getValue());

    // Streaming updates over the same connection; closing the handle unsubscribes.
    try (BidiSubscription sub = client.subscribe("my-cache",
            e -> System.out.println(e.getEventType() + " " + e.getItemKey() + "=" + e.getItemValue()))) {
        client.putItem("my-cache", "streamed", "value");
        Thread.sleep(1000);
    }

    // Counters ride the same transport; counter stream values are numeric.
    client.createCounterCache("counters");
    client.incrementCounter("counters", "hits", 5);
    client.subscribeCounter("counters", e -> System.out.println("hits=" + e.getItemValue()));
}
```

Like the Aeron gateway, this transport exposes `getCacheItems` / `getCounterItems` (full snapshots) and `clearCache`. Its `getStats()` / `getCounterStats()` return per-cache `List<StatEntry>` (added/removed/cleared counts and size), not the HTTP aggregate `CacheStatsResponse`. `getCaches()` / `getCounterCaches()` return `List<CacheDetails>` (cacheId, itemCount) just like the HTTP client — the bidi transport has no dedicated list op, so the list is derived from the stats stream, which is how the HTTP endpoint keeps its list current too. `getCacheHash` / `getCounterCacheHash` return the cache's content hash (as on the HTTP client), and `getCacheItems` / `getCounterItems` carry the same hash on their response.

> **Note:** the server stamps each `streamUpdate` with the correlation id of the *command that caused it* (the update's `requestId`), so updates are routed to subscription listeners by `cacheId` and that causing-command id is surfaced as `getRequestId()` on the event.

### Transport-neutral embedded caches

Both clients implement the [`CacheTransport`](src/main/java/com/bhf/aeroncache/client/CacheTransport.java) interface, so the local-mirroring `EmbeddedAeronCache`/`EmbeddedCounterCache` work identically over either transport. Use the transport-neutral `subscribe(Consumer<...>)` (it returns an `AutoCloseable` that unsubscribes on close):

```java
// `client` may be an AeronCacheClient (HTTP+WS) or an AeronGatewayClient (Aeron)
EmbeddedAeronCache cache = client.getCache("my-cache");
try (AutoCloseable sub = cache.subscribe(event -> System.out.println("update: " + event.getItemKey()))) {
    cache.put("key", "value");
    // ... the local mirror is kept up to date from streaming updates
    System.out.println(cache.get("key"));
}
```

The WebSocket-listener form `subscribe(AeronCacheSubscriber)` remains available on the HTTP transport for backwards compatibility.

> **Note:** The SBE codecs are generated at build time from the vendored `src/main/resources/sbe/gateway-schema.xml` via the `generateSbeCodecs` Gradle task. Aeron/Agrona require `--add-opens java.base/jdk.internal.misc=ALL-UNNAMED --add-opens java.base/java.util.zip=ALL-UNNAMED` on the JVM running your application.
