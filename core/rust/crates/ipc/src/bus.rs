//! Bounded fan-out for protocol events.
//!
//! Publishing never blocks on a subscriber: each subscriber gets a bounded
//! channel, and a subscriber whose buffer is full is dropped (its connection is
//! closed so the client can reconnect with `last_seq` / a full snapshot).

use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Mutex;

use crate::protocol::Event;

pub struct EventBus {
    capacity: usize,
    subscribers: Mutex<Vec<SyncSender<Event>>>,
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        EventBus {
            capacity: capacity.max(1),
            subscribers: Mutex::new(Vec::new()),
        }
    }

    /// Registers a new subscriber and returns the receiving end of its bounded
    /// queue. The receiver is disconnected if the subscriber falls behind.
    pub fn subscribe(&self) -> Receiver<Event> {
        let (tx, rx) = mpsc::sync_channel(self.capacity);
        let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        subs.push(tx);
        rx
    }

    /// Publishes an event to every subscriber without blocking. Subscribers
    /// whose bounded queue is full or disconnected are removed.
    pub fn publish(&self, event: Event) {
        let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        if subs.is_empty() {
            return;
        }
        subs.retain(|tx| match tx.try_send(event.clone()) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(_)) | Err(mpsc::TrySendError::Disconnected(_)) => false,
        });
    }

    pub fn subscriber_count(&self) -> usize {
        self.subscribers.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ev(seq: u64) -> Event {
        Event::new(Some("s1".into()), seq, "test.event", json!({"seq": seq}))
    }

    #[test]
    fn publishes_in_order_to_all_subscribers() {
        let bus = EventBus::new(4);
        let a = bus.subscribe();
        let b = bus.subscribe();
        for seq in 1..=3 {
            bus.publish(ev(seq));
        }
        let got_a: Vec<u64> = a.try_iter().map(|e| e.sequence).collect();
        let got_b: Vec<u64> = b.try_iter().map(|e| e.sequence).collect();
        assert_eq!(got_a, vec![1, 2, 3]);
        assert_eq!(got_b, vec![1, 2, 3]);
        assert_eq!(bus.subscriber_count(), 2);
    }

    #[test]
    fn lagging_subscriber_is_dropped_without_blocking_publisher() {
        let bus = EventBus::new(2);
        let slow = bus.subscribe();
        let healthy = bus.subscribe();
        bus.publish(ev(1));
        // healthy keeps reading, slow does not
        assert_eq!(healthy.try_recv().unwrap().sequence, 1);
        bus.publish(ev(2));
        assert_eq!(healthy.try_recv().unwrap().sequence, 2);
        // slow buffer is now full; next publish removes it
        bus.publish(ev(3));
        assert_eq!(healthy.try_recv().unwrap().sequence, 3);
        // the dropped subscriber still sees the two events it had buffered,
        // then its channel is disconnected
        let slow_events: Vec<u64> = slow.try_iter().map(|e| e.sequence).collect();
        assert_eq!(slow_events, vec![1, 2]);
        assert!(matches!(slow.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
        // publisher never blocked and the slow subscriber is gone
        bus.publish(ev(4));
        assert_eq!(healthy.try_recv().unwrap().sequence, 4);
        assert!(bus.subscriber_count() <= 1);
    }
}
