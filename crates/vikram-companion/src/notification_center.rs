use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use vikram_events::EventBus;

use crate::notifications::Notification;

/// Maximum number of notifications kept in the queue.
pub const MAX_CAPACITY: usize = 100;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct NotificationCenter {
    #[serde(default)]
    queue: Vec<Notification>,
}

impl NotificationCenter {
    pub fn new() -> Self {
        Self { queue: Vec::new() }
    }

    /// Load a persisted notification queue, bounding it to [`MAX_CAPACITY`].
    /// A missing or unreadable file yields an empty center.
    pub fn load(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::new();
        };
        let Ok(mut center) = serde_json::from_str::<Self>(&raw) else {
            return Self::new();
        };
        if center.queue.len() > MAX_CAPACITY {
            let overflow = center.queue.len() - MAX_CAPACITY;
            center.queue.drain(..overflow);
        }
        center
    }

    /// Persist the bounded queue as JSON, creating parent directories.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_vec_pretty(self)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        crate::write_json_atomic(path, &json)
    }

    /// Push a notification. Deduplicates by title (replaces body if title exists).
    /// Enforces max capacity of 100 by dropping the oldest entry when full.
    pub fn push(&mut self, notification: Notification) {
        if let Some(idx) = self
            .queue
            .iter()
            .position(|n| n.title == notification.title)
        {
            self.queue[idx] = notification;
            return;
        }
        if self.queue.len() >= MAX_CAPACITY {
            self.queue.remove(0);
        }
        self.queue.push(notification);
    }

    /// Pop the oldest notification.
    pub fn pop(&mut self) -> Option<Notification> {
        if self.queue.is_empty() {
            None
        } else {
            Some(self.queue.remove(0))
        }
    }

    pub fn list(&self) -> &[Notification] {
        &self.queue
    }

    pub fn clear(&mut self) {
        self.queue.clear();
    }

    pub fn count(&self) -> usize {
        self.queue.len()
    }

    /// Publish each queued notification via the EventBus, then clear the queue.
    pub fn deliver_all(&mut self, bus: &EventBus) {
        for n in self.queue.clone() {
            n.publish(bus);
        }
        self.queue.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_events::EventBus;

    fn n(title: &str, body: &str) -> Notification {
        Notification {
            title: title.to_string(),
            body: body.to_string(),
        }
    }

    #[test]
    fn push_and_count() {
        let mut c = NotificationCenter::new();
        c.push(n("a", "1"));
        c.push(n("b", "2"));
        assert_eq!(c.count(), 2);
    }

    #[test]
    fn dedup_by_title() {
        let mut c = NotificationCenter::new();
        c.push(n("a", "1"));
        c.push(n("a", "2"));
        assert_eq!(c.count(), 1);
        assert_eq!(c.list()[0].body, "2");
    }

    #[test]
    fn pop_fifo() {
        let mut c = NotificationCenter::new();
        c.push(n("a", "1"));
        c.push(n("b", "2"));
        let p = c.pop().unwrap();
        assert_eq!(p.title, "a");
        assert_eq!(c.count(), 1);
    }

    #[test]
    fn clear() {
        let mut c = NotificationCenter::new();
        c.push(n("a", "1"));
        c.clear();
        assert_eq!(c.count(), 0);
    }

    #[test]
    fn capacity() {
        let mut c = NotificationCenter::new();
        for i in 0..150 {
            c.push(n(&format!("t{}", i), "b"));
        }
        assert_eq!(c.count(), 100);
    }

    #[test]
    fn deliver_all_publishes_and_clears() {
        let mut c = NotificationCenter::new();
        c.push(n("a", "1"));
        c.push(n("b", "2"));
        let bus = EventBus::new(16);
        let mut rx = bus.subscribe();
        c.deliver_all(&bus);
        // receive two
        let mut got = 0;
        // non-blocking try_recv
        while rx.try_recv().is_ok() {
            got += 1;
        }
        assert_eq!(got, 2);
        assert_eq!(c.count(), 0);
    }

    #[test]
    fn load_and_save_round_trip_with_bounds() {
        let dir = std::env::temp_dir().join(format!(
            "vikram-notification-center-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("companion").join("notifications.json");
        let mut c = NotificationCenter::new();
        for i in 0..(MAX_CAPACITY + 5) {
            c.push(n(&format!("t{i}"), "body"));
        }
        c.save(&path).unwrap();
        let loaded = NotificationCenter::load(&path);
        assert_eq!(loaded.count(), MAX_CAPACITY);
        assert_eq!(loaded.list()[0].title, "t5");

        assert_eq!(
            NotificationCenter::load(&dir.join("missing.json")).count(),
            0
        );
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(NotificationCenter::load(&path).count(), 0);
    }
}
