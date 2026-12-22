use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitmentKind {
    Reminder,
    Commitment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitmentState {
    Open,
    Done,
    Dropped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepeatRule {
    None,
    Daily,
    Weekdays,
    EveryHours(u32),
    Days(Vec<u8>),
}

#[derive(Debug, Clone)]
pub struct Commitment {
    pub id: String,
    pub kind: CommitmentKind,
    pub text: String,
    pub due_at: i64,
    pub repeat: RepeatRule,
    pub state: CommitmentState,
}

pub trait CommitmentStore: Send + Sync {
    fn add(&self, c: Commitment);
    fn update(&self, c: Commitment);
    fn get(&self, id: &str) -> Option<Commitment>;
    fn list_open(&self) -> Vec<Commitment>;
    fn take_due(&self, now_ms: i64) -> Vec<Commitment>;
    fn clear_finished(&self);
}

#[derive(Default)]
pub struct InMemoryCommitmentStore {
    items: Mutex<Vec<Commitment>>,
}

impl InMemoryCommitmentStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl CommitmentStore for InMemoryCommitmentStore {
    fn add(&self, c: Commitment) {
        let mut g = self.items.lock().unwrap();
        g.push(c);
    }
    fn update(&self, c: Commitment) {
        let mut g = self.items.lock().unwrap();
        if let Some(x) = g.iter_mut().find(|x| x.id == c.id) {
            *x = c;
        }
    }
    fn get(&self, id: &str) -> Option<Commitment> {
        let g = self.items.lock().unwrap();
        g.iter().find(|x| x.id == id).cloned()
    }
    fn list_open(&self) -> Vec<Commitment> {
        let g = self.items.lock().unwrap();
        g.iter().filter(|x| x.state == CommitmentState::Open).cloned().collect()
    }
    fn take_due(&self, now_ms: i64) -> Vec<Commitment> {
        let mut g = self.items.lock().unwrap();
        let mut out = Vec::new();
        for c in g.iter_mut() {
            if c.state == CommitmentState::Open && c.due_at <= now_ms {
                out.push(c.clone());
            }
        }
        out
    }
    fn clear_finished(&self) {
        let mut g = self.items.lock().unwrap();
        g.retain(|x| x.state == CommitmentState::Open);
    }
}

pub fn parse_due(text: &str, now_ms: i64) -> Option<i64> {
    let t = text.trim();
    // relative "in 90s", "in 5m", "in 2h"
    if let Some(rest) = t.strip_prefix("in ") {
        let rest = rest.trim();
        // parse number + unit
        let mut num_str = String::new();
        let mut unit = String::new();
        for ch in rest.chars() {
            if ch.is_ascii_digit() {
                num_str.push(ch);
            } else {
                unit.push(ch);
            }
        }
        if let Ok(n) = num_str.parse::<i64>() {
            let unit = unit.trim();
            let ms = match unit {
                "s" | "sec" | "secs" | "second" | "seconds" => n * 1000,
                "m" | "min" | "mins" | "minute" | "minutes" => n * 60_000,
                "h" | "hr" | "hrs" | "hour" | "hours" => n * 3_600_000,
                "d" | "day" | "days" => n * 86_400_000,
                _ => return None,
            };
            return Some(now_ms + ms);
        }
    }
    // absolute ms (numeric)
    if let Ok(n) = t.parse::<i64>() {
        return Some(n);
    }
    None
}

pub fn parse_repeat(text: &str) -> RepeatRule {
    let t = text.to_lowercase();
    if t.contains("daily") {
        return RepeatRule::Daily;
    }
    if t.contains("weekday") {
        return RepeatRule::Weekdays;
    }
    // "every 2 hours"
    if t.contains("every") && t.contains("hour") {
        // extract number
        let mut num = String::new();
        for ch in t.chars() {
            if ch.is_ascii_digit() {
                num.push(ch);
            } else if !num.is_empty() {
                break;
            }
        }
        let n = num.parse::<u32>().unwrap_or(1).max(1);
        return RepeatRule::EveryHours(n);
    }
    // days list like "days 1,3,5" (0=Sunday)
    if t.contains("days") {
        let mut nums = Vec::new();
        let mut cur = String::new();
        for ch in t.chars() {
            if ch.is_ascii_digit() {
                cur.push(ch);
            } else {
                if !cur.is_empty() {
                    if let Ok(n) = cur.parse::<u8>() {
                        nums.push(n);
                    }
                    cur.clear();
                }
            }
        }
        if !cur.is_empty() {
            if let Ok(n) = cur.parse::<u8>() {
                nums.push(n);
            }
        }
        if !nums.is_empty() {
            return RepeatRule::Days(nums);
        }
    }
    RepeatRule::None
}

pub fn next_occurrence(repeat: &RepeatRule, from_ms: i64) -> Option<i64> {
    match repeat {
        RepeatRule::None => None,
        RepeatRule::Daily => Some(from_ms + 86_400_000),
        RepeatRule::Weekdays => {
            // advance day by day until weekday (Mon-Fri). from_ms is ms; assume 1 day steps
            let mut t = from_ms + 86_400_000;
            // determine weekday via (days since epoch). Use simple: day index
            for _ in 0..7 {
                let day = (t / 86_400_000) as i64;
                // 1970-01-01 is Thursday (4). weekday 0=Sun..6=Sat
                let wd = ((day + 4) % 7) as i64;
                if wd != 0 && wd != 6 {
                    return Some(t);
                }
                t += 86_400_000;
            }
            None
        }
        RepeatRule::EveryHours(h) => Some(from_ms + (*h as i64) * 3_600_000),
        RepeatRule::Days(days) => {
            // find next day in list within next 7 days
            for i in 1..=7i64 {
                let t = from_ms + i * 86_400_000;
                let day = (t / 86_400_000) as i64;
                let wd = ((day + 4) % 7) as u8;
                if days.contains(&wd) {
                    return Some(t);
                }
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_due_relative() {
        assert_eq!(parse_due("in 90s", 1000), Some(91000));
        assert_eq!(parse_due("in 5m", 0), Some(300000));
        assert_eq!(parse_due("in 2h", 0), Some(7200000));
    }

    #[test]
    fn parse_due_absolute() {
        assert_eq!(parse_due("12345", 0), Some(12345));
    }

    #[test]
    fn parse_repeat_rules() {
        assert_eq!(parse_repeat("daily reminder"), RepeatRule::Daily);
        assert_eq!(parse_repeat("weekdays"), RepeatRule::Weekdays);
        assert_eq!(parse_repeat("every 2 hours"), RepeatRule::EveryHours(2));
        assert_eq!(parse_repeat("days 1,3,5"), RepeatRule::Days(vec![1,3,5]));
    }

    #[test]
    fn next_occurrence_daily() {
        assert_eq!(next_occurrence(&RepeatRule::Daily, 0), Some(86400000));
    }

    #[test]
    fn store_basic() {
        let s = InMemoryCommitmentStore::new();
        let c = Commitment { id: "1".into(), kind: CommitmentKind::Reminder, text: "t".into(), due_at: 100, repeat: RepeatRule::None, state: CommitmentState::Open };
        s.add(c.clone());
        assert!(s.get("1").is_some());
        assert_eq!(s.list_open().len(), 1);
        let due = s.take_due(200);
        assert_eq!(due.len(), 1);
        let mut c2 = c.clone();
        c2.state = CommitmentState::Done;
        s.update(c2);
        s.clear_finished();
        assert!(s.get("1").is_none());
    }
}
