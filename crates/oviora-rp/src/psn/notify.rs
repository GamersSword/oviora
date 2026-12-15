//! The PSN push notifications of a holepunch session (`NotificationQueue` in holepunch.c): the relay
//! task appends, the connect steps wait for a type and take what they handled. Like the C queue, a
//! notification nobody asked for stays queued and is found by a later wait for its type.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use tokio::sync::Notify;

pub const SESSION_CREATED: u32 = 1 << 0;
pub const MEMBER_CREATED: u32 = 1 << 1;
pub const MEMBER_DELETED: u32 = 1 << 2;
pub const CUSTOM_DATA1_UPDATED: u32 = 1 << 3;
pub const SESSION_MESSAGE_CREATED: u32 = 1 << 4;
pub const SESSION_DELETED: u32 = 1 << 5;

/// One push notification: its type bit and the JSON as received.
#[derive(Debug, Clone)]
pub struct Notification {
    pub id: u64,
    pub kind: u32,
    pub json: serde_json::Value,
}

/// Why a wait ended without a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitError {
    Timeout,
    Canceled,
}

#[derive(Default)]
struct Inner {
    queue: VecDeque<Notification>,
    next_id: u64,
    canceled: bool,
}

#[derive(Default)]
pub struct NotificationQueue {
    inner: Mutex<Inner>,
    changed: Notify,
}

impl NotificationQueue {
    pub fn push(&self, kind: u32, json: serde_json::Value) {
        {
            let mut i = self.inner.lock().unwrap();
            let id = i.next_id;
            i.next_id += 1;
            i.queue.push_back(Notification { id, kind, json });
        }
        self.changed.notify_waiters();
    }

    /// `chiaki_holepunch_main_thread_cancel`: the current (or next) wait returns Canceled, once.
    pub fn cancel(&self) {
        self.inner.lock().unwrap().canceled = true;
        self.changed.notify_waiters();
    }

    /// The first queued notification of one of `types` (oldest first), waiting up to `timeout` for one
    /// to arrive. It stays queued until [`Self::clear`].
    pub async fn wait(&self, types: u32, timeout: Duration) -> Result<Notification, WaitError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut i = self.inner.lock().unwrap();
                if let Some(n) = i.queue.iter().find(|n| n.kind & types != 0) {
                    return Ok(n.clone());
                }
                if i.canceled {
                    i.canceled = false;
                    return Err(WaitError::Canceled);
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(WaitError::Timeout);
            }
        }
    }

    /// Removes a notification (handled).
    pub fn clear(&self, id: u64) {
        self.inner.lock().unwrap().queue.retain(|n| n.id != id);
    }

    /// Takes a pending cancel (the C code checks `main_should_stop` between steps).
    pub fn take_cancel(&self) -> bool {
        std::mem::take(&mut self.inner.lock().unwrap().canceled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn unwanted_ones_stay_queued() {
        let q = NotificationQueue::default();
        q.push(MEMBER_CREATED, json!({"a": 1}));
        q.push(SESSION_CREATED, json!({"b": 2}));
        let n = q.wait(SESSION_CREATED, Duration::from_secs(1)).await.unwrap();
        assert_eq!(n.json, json!({"b": 2}));
        q.clear(n.id);
        let m = q.wait(MEMBER_CREATED | SESSION_CREATED, Duration::from_secs(1)).await.unwrap();
        assert_eq!(m.kind, MEMBER_CREATED);
        q.clear(m.id);
        assert_eq!(q.wait(SESSION_CREATED, Duration::from_secs(1)).await.unwrap_err(), WaitError::Timeout);
        q.cancel();
        assert_eq!(q.wait(SESSION_CREATED, Duration::from_secs(1)).await.unwrap_err(), WaitError::Canceled);
    }
}
