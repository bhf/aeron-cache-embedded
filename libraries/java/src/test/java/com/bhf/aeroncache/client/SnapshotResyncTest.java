package com.bhf.aeroncache.client;

import com.bhf.aeroncache.models.CacheUpdateEvent;
import org.junit.jupiter.api.Test;

import java.util.Map;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

class SnapshotResyncTest {

    private final Map<String, String> contents = new ConcurrentHashMap<>(Map.of("kept", "v", "deleted", "v"));
    private final SnapshotResync resync = new SnapshotResync(contents);

    private void update(String key, boolean snapshot) {
        resync.beforeUpdate(snapshot);
        resync.confirm(key);
        contents.put(key, "v2");
    }

    @Test
    void deletedKeysAreDroppedByTheFirstLiveUpdateAfterTheSnapshot() {
        resync.onReconnect(true);
        update("kept", true);
        assertEquals(Set.of("kept", "deleted"), contents.keySet(), "old contents stay readable during the snapshot");
        update("live", false);
        assertEquals(Set.of("kept", "live"), contents.keySet());
    }

    @Test
    void aLiveUpdateBeforeTheSnapshotDoesNotEndIt() {
        resync.onReconnect(true);
        update("live", false);
        assertEquals(Set.of("kept", "deleted", "live"), contents.keySet());
        update("kept", true);
        update("live", false);
        assertEquals(Set.of("kept", "live"), contents.keySet());
    }

    @Test
    void anEmptySnapshotDropsEverythingAfterTheQuietPeriod() throws Exception {
        resync.onReconnect(true);
        assertEquals(2, contents.size());
        Thread.sleep(SnapshotResync.QUIET_PERIOD_MS + 1_000);
        assertTrue(contents.isEmpty());
    }

    @Test
    void aSecondDropMidSnapshotStartsOver() {
        resync.onReconnect(true);
        update("kept", true);
        resync.onReconnect(true);
        update("deleted", true);
        update("live", false);
        assertEquals(Set.of("deleted", "live"), contents.keySet());
    }

    @Test
    void aNonHydratingReconnectClears() {
        resync.onReconnect(false);
        assertTrue(contents.isEmpty());
    }

    @Test
    void decoderRecognisesTheAcknowledgementAndReassemblesFragments() throws Exception {
        final UpdateStreamDecoder<CacheUpdateEvent> decoder = new UpdateStreamDecoder<>(CacheUpdateEvent.class);
        assertNull(decoder.decode("{\"type\":\"subscribed\",\"cacheIds\":[\"c\"],\"requestId\":\"sub\"}", true));
        assertNull(decoder.decode("{\"cacheId\":\"c\",\"eventType\":\"ADD_ITEM\",\"itemKey\":\"k\",", false));
        final CacheUpdateEvent event = decoder.decode("\"itemValue\":\"v\",\"requestId\":\"sub\"}", true);
        assertEquals("v", event.getItemValue());
        assertTrue(decoder.isSnapshot(event.getRequestId()));
        assertFalse(decoder.isSnapshot("some-command"));
        decoder.reset();
        assertFalse(decoder.isSnapshot("sub"));
    }
}
