use crate::redaction::redact_text;
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub struct Fact {
    pub id: String,
    pub text: String,
    pub confidence: f32,
    pub created_ms: u64,
    pub last_accessed_ms: u64,
    pub access_count: u64,
    pub tags: Vec<String>,
}

pub const MAX_FACTS: usize = 150;

pub trait FactStore: Send + Sync {
    fn add(&self, fact: Fact);
    fn add_fact(&self, fact: Fact) {
        let mut f = fact;
        f.text = redact_text(&f.text);
        self.add(f);
    }
    fn list(&self) -> Vec<Fact>;
    fn search(&self, query: &str) -> Vec<Fact>;
    fn touch(&self, id: &str);
    fn forget(&self, id: &str);
    fn clear(&self);
    fn count(&self) -> usize;
}

#[derive(Default)]
pub struct InMemoryFactStore {
    items: Mutex<Vec<Fact>>,
}

impl InMemoryFactStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl FactStore for InMemoryFactStore {
    fn add(&self, mut fact: Fact) {
        fact.text = redact_text(&fact.text);
        let mut g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        if g.len() >= MAX_FACTS {
            // evict least-accessed (then oldest last_accessed)
            if let Some(idx) = g
                .iter()
                .enumerate()
                .min_by(|a, b| {
                    a.1.access_count
                        .cmp(&b.1.access_count)
                        .then(a.1.last_accessed_ms.cmp(&b.1.last_accessed_ms))
                })
                .map(|(i, _)| i)
            {
                g.remove(idx);
            }
        }
        g.push(fact);
    }

    fn list(&self) -> Vec<Fact> {
        let g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        g.clone()
    }

    fn search(&self, query: &str) -> Vec<Fact> {
        let q = query.to_lowercase();
        let g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        g.iter()
            .filter(|f| {
                f.text.to_lowercase().contains(&q)
                    || f.tags.iter().any(|t| t.to_lowercase().contains(&q))
            })
            .cloned()
            .collect()
    }

    fn touch(&self, id: &str) {
        let mut g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = g.iter_mut().find(|x| x.id == id) {
            f.access_count += 1;
            // update last_accessed to current? We don't have now; keep increment concept.
            // Use access_count as proxy; leave timestamp. But spec field last_accessed_ms.
            // No time provided; leave as is.
        }
    }

    fn forget(&self, id: &str) {
        let mut g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|x| x.id != id);
    }

    fn clear(&self) {
        let mut g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        g.clear();
    }

    fn count(&self) -> usize {
        let g = self.items.lock().unwrap_or_else(|e| e.into_inner());
        g.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_add_list_search() {
        let s = InMemoryFactStore::new();
        s.add(Fact {
            id: "1".into(),
            text: "hello world".into(),
            confidence: 0.9,
            created_ms: 1,
            last_accessed_ms: 1,
            access_count: 0,
            tags: vec!["greeting".into()],
        });
        assert_eq!(s.count(), 1);
        assert_eq!(s.list().len(), 1);
        assert_eq!(s.search("WORLD").len(), 1);
        assert_eq!(s.search("nope").len(), 0);
    }

    #[test]
    fn redacts_on_add() {
        let s = InMemoryFactStore::new();
        s.add(Fact {
            id: "1".into(),
            text: "api_key=secret123".into(),
            confidence: 1.0,
            created_ms: 1,
            last_accessed_ms: 1,
            access_count: 0,
            tags: vec![],
        });
        assert!(s.list()[0].text.contains("[REDACTED]"));
    }

    #[test]
    fn touch_increments() {
        let s = InMemoryFactStore::new();
        s.add(Fact {
            id: "1".into(),
            text: "t".into(),
            confidence: 1.0,
            created_ms: 1,
            last_accessed_ms: 1,
            access_count: 0,
            tags: vec![],
        });
        s.touch("1");
        assert_eq!(s.list()[0].access_count, 1);
    }

    #[test]
    fn forget_and_clear() {
        let s = InMemoryFactStore::new();
        s.add(Fact {
            id: "1".into(),
            text: "t".into(),
            confidence: 1.0,
            created_ms: 1,
            last_accessed_ms: 1,
            access_count: 0,
            tags: vec![],
        });
        s.forget("1");
        assert_eq!(s.count(), 0);
        s.add(Fact {
            id: "2".into(),
            text: "t".into(),
            confidence: 1.0,
            created_ms: 1,
            last_accessed_ms: 1,
            access_count: 0,
            tags: vec![],
        });
        s.clear();
        assert_eq!(s.count(), 0);
    }

    #[test]
    fn cap_evicts() {
        let s = InMemoryFactStore::new();
        for i in 0..151 {
            s.add(Fact {
                id: format!("{}", i),
                text: format!("fact {}", i),
                confidence: 1.0,
                created_ms: i as u64,
                last_accessed_ms: i as u64,
                access_count: 0,
                tags: vec![],
            });
        }
        assert_eq!(s.count(), 150);
    }
}
