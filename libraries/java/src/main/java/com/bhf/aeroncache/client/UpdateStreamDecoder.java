package com.bhf.aeroncache.client;

import com.fasterxml.jackson.core.JsonProcessingException;
import com.fasterxml.jackson.databind.DeserializationFeature;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;

/**
 * Decodes the frames of a one-directional WebSocket subscription.
 * <p>
 * Each connection starts with an acknowledgement announcing the subscription's own request id. The server
 * stamps snapshot entries with that id, and live updates with the id of the request that caused them.
 */
final class UpdateStreamDecoder<E> {
    private static final ObjectMapper MAPPER = new ObjectMapper()
            .configure(DeserializationFeature.FAIL_ON_UNKNOWN_PROPERTIES, false);

    private final Class<E> eventType;
    private final StringBuilder partial = new StringBuilder();
    private String subscriptionId;

    UpdateStreamDecoder(Class<E> eventType) {
        this.eventType = eventType;
    }

    /** Start of a new connection, discarding any message the old one left half received. */
    void reset() {
        partial.setLength(0);
        subscriptionId = null;
    }

    /** Decode an update, or {@code null} if {@code data} does not complete one. */
    E decode(CharSequence data, boolean last) throws JsonProcessingException {
        partial.append(data);
        if (!last) {
            return null;
        }
        final String message = partial.toString();
        partial.setLength(0);
        final JsonNode node = MAPPER.readTree(message);
        if ("subscribed".equals(node.path("type").asText())) {
            subscriptionId = node.path("requestId").asText(null);
            return null;
        }
        return MAPPER.treeToValue(node, eventType);
    }

    boolean isSnapshot(String requestId) {
        return subscriptionId != null && subscriptionId.equals(requestId);
    }
}
