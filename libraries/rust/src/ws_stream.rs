//! Decoding of the one-directional WebSocket subscription stream.

use crate::{CacheUpdateEvent, CounterUpdateEvent};
use serde::de::DeserializeOwned;
use serde::Deserialize;

/// The acknowledgement the server sends once per connection, before any update.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubscriptionAck {
    r#type: String,
    request_id: String,
}

pub(crate) trait StreamEvent: DeserializeOwned {
    fn request_id(&self) -> &str;
    fn set_snapshot(&mut self, snapshot: bool);
}

impl StreamEvent for CacheUpdateEvent {
    fn request_id(&self) -> &str {
        &self.request_id
    }
    fn set_snapshot(&mut self, snapshot: bool) {
        self.snapshot = snapshot;
    }
}

impl StreamEvent for CounterUpdateEvent {
    fn request_id(&self) -> &str {
        &self.request_id
    }
    fn set_snapshot(&mut self, snapshot: bool) {
        self.snapshot = snapshot;
    }
}

/// Decodes one connection's frames, telling snapshot entries from live updates: the server stamps
/// snapshot entries with the subscription's own request id, which the acknowledgement announces, and
/// live updates with the id of the request that caused them. Use a new decoder for each connection.
#[derive(Default)]
pub(crate) struct StreamDecoder {
    subscription_id: Option<String>,
}

impl StreamDecoder {
    /// Decode an update, or `None` for any other frame.
    pub(crate) fn decode<E: StreamEvent>(&mut self, text: &str) -> Option<E> {
        if let Ok(mut event) = serde_json::from_str::<E>(text) {
            let snapshot = self.subscription_id.as_deref() == Some(event.request_id());
            event.set_snapshot(snapshot);
            return Some(event);
        }
        if let Ok(ack) = serde_json::from_str::<SubscriptionAck>(text) {
            if ack.r#type == "subscribed" {
                self.subscription_id = Some(ack.request_id);
            }
        }
        None
    }
}
