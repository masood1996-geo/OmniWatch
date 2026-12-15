//! SSE hub with a bounded replay ring so `Last-Event-ID` reconnects actually receive
//! the missed frames (the TypeScript version only re-sent the last sweep summary).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

pub const RING_CAPACITY: usize = 200;
pub const BROADCAST_CAPACITY: usize = 256;

#[derive(Debug, Clone)]
pub struct SseMessage {
    pub id: u64,
    pub data: String,
}

pub struct SseHub {
    tx: broadcast::Sender<Arc<SseMessage>>,
    ring: Mutex<VecDeque<Arc<SseMessage>>>,
    next_id: AtomicU64,
    clients: AtomicUsize,
    max_clients: usize,
}

pub struct SseClientGuard {
    hub: Arc<SseHub>,
}

impl Drop for SseClientGuard {
    fn drop(&mut self) {
        self.hub.clients.fetch_sub(1, Ordering::SeqCst);
    }
}

impl SseHub {
    pub fn new(max_clients: usize) -> Arc<Self> {
        let (tx, _rx) = broadcast::channel(BROADCAST_CAPACITY);
        Arc::new(Self {
            tx,
            ring: Mutex::new(VecDeque::with_capacity(RING_CAPACITY)),
            next_id: AtomicU64::new(0),
            clients: AtomicUsize::new(0),
            max_clients: max_clients.max(1),
        })
    }

    /// Broadcast a JSON payload and return its monotonic SSE id.
    pub fn broadcast(&self, value: &serde_json::Value) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let message = Arc::new(SseMessage {
            id,
            data: serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string()),
        });
        {
            let mut ring = self.ring.lock().unwrap_or_else(|p| p.into_inner());
            if ring.len() >= RING_CAPACITY {
                ring.pop_front();
            }
            ring.push_back(message.clone());
        }
        let _ = self.tx.send(message);
        id
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<SseMessage>> {
        self.tx.subscribe()
    }

    pub fn replay_after(&self, last_id: Option<u64>) -> Vec<Arc<SseMessage>> {
        let ring = self.ring.lock().unwrap_or_else(|p| p.into_inner());
        ring.iter()
            .filter(|m| last_id.map(|last| m.id > last).unwrap_or(true))
            .cloned()
            .collect()
    }

    pub fn try_acquire_client(self: &Arc<Self>) -> Option<SseClientGuard> {
        let current = self.clients.fetch_add(1, Ordering::SeqCst);
        if current >= self.max_clients {
            self.clients.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(SseClientGuard {
            hub: Arc::clone(self),
        })
    }

    pub fn client_count(&self) -> usize {
        self.clients.load(Ordering::SeqCst)
    }

    pub fn last_id(&self) -> u64 {
        self.next_id.load(Ordering::SeqCst)
    }
}

pub fn sse_frame(message: &SseMessage) -> String {
    format!("id: {}\ndata: {}\n\n", message.id, message.data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_returns_only_newer_messages() {
        let hub = SseHub::new(2);
        let id1 = hub.broadcast(&serde_json::json!({"n": 1}));
        let id2 = hub.broadcast(&serde_json::json!({"n": 2}));
        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
        assert_eq!(hub.replay_after(None).len(), 2);
        assert_eq!(hub.replay_after(Some(1)).len(), 1);
        assert_eq!(hub.replay_after(Some(2)).len(), 0);
        assert!(sse_frame(&hub.replay_after(None)[0]).starts_with("id: 1\ndata: {"));
    }

    #[test]
    fn client_cap_is_enforced() {
        let hub = SseHub::new(2);
        let c1 = hub.try_acquire_client();
        let c2 = hub.try_acquire_client();
        assert!(c1.is_some() && c2.is_some());
        assert!(hub.try_acquire_client().is_none());
        assert_eq!(hub.client_count(), 2);
        drop(c1);
        assert_eq!(hub.client_count(), 1);
        assert!(hub.try_acquire_client().is_some());
    }

    #[test]
    fn ring_is_bounded() {
        let hub = SseHub::new(1);
        for i in 0..(RING_CAPACITY + 10) {
            hub.broadcast(&serde_json::json!({"n": i}));
        }
        let replay = hub.replay_after(None);
        assert_eq!(replay.len(), RING_CAPACITY);
        assert_eq!(replay[0].id, 11);
    }
}
