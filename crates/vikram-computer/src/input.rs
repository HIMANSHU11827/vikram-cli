use crate::ComputerError;
use std::collections::HashSet;
use std::sync::Mutex;

pub trait InputExecutor: Send + Sync {
    fn type_text(&self, text: &str) -> Result<(), ComputerError>;
    fn press_key(&self, key: &str) -> Result<(), ComputerError>;
    fn click(&self, x: i32, y: i32) -> Result<(), ComputerError>;
    fn move_mouse(&self, x: i32, y: i32) -> Result<(), ComputerError>;
    fn scroll(&self, dx: i32, dy: i32) -> Result<(), ComputerError>;
    fn release_all(&self) -> Result<(), ComputerError>;
}

pub struct KeyNormalization;
impl KeyNormalization {
    pub fn normalize(key: &str) -> String {
        normalize_key(key)
    }
}

pub fn normalize_key(key: &str) -> String {
    match key.to_lowercase().as_str() {
        "enter" | "return" => "Enter".into(),
        "escape" | "esc" => "Escape".into(),
        "tab" => "Tab".into(),
        "space" => "Space".into(),
        "backspace" => "Backspace".into(),
        "delete" | "del" => "Delete".into(),
        "up" | "arrowup" => "ArrowUp".into(),
        "down" | "arrowdown" => "ArrowDown".into(),
        "left" | "arrowleft" => "ArrowLeft".into(),
        "right" | "arrowright" => "ArrowRight".into(),
        other => {
            if other.len() == 1 { other.to_uppercase() } else { key.to_string() }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCombo {
    pub modifiers: Vec<String>,
    pub key: String,
}

pub fn parse_combo(combo: &str) -> KeyCombo {
    let parts: Vec<&str> = combo.split('+').map(|s| s.trim()).collect();
    if parts.is_empty() {
        return KeyCombo { modifiers: vec![], key: String::new() };
    }
    let (mods, key) = if parts.len() == 1 {
        (vec![], parts[0].to_string())
    } else {
        (parts[..parts.len()-1].iter().map(|s| s.to_lowercase()).collect(), parts[parts.len()-1].to_string())
    };
    KeyCombo { modifiers: mods, key: normalize_key(&key) }
}

pub fn flags(combo: &str) -> u32 {
    let c = parse_combo(combo);
    let mut f = 0u32;
    for m in &c.modifiers {
        match m.as_str() {
            "ctrl" | "control" => f |= 1,
            "shift" => f |= 2,
            "alt" => f |= 4,
            "meta" | "cmd" | "command" | "win" => f |= 8,
            _ => {}
        }
    }
    f
}

#[derive(Debug, Default)]
pub struct HeldState {
    held: HashSet<String>,
}

impl HeldState {
    pub fn new() -> Self { Self { held: HashSet::new() } }
    pub fn press(&mut self, key: &str) { self.held.insert(normalize_key(key)); }
    pub fn release(&mut self, key: &str) { self.held.remove(&normalize_key(key)); }
    pub fn is_held(&self, key: &str) -> bool { self.held.contains(&normalize_key(key)) }
    pub fn release_all(&mut self) { self.held.clear(); }
    pub fn held_keys(&self) -> Vec<String> { self.held.iter().cloned().collect() }
}

pub struct DryRunExecutor {
    pub log: Mutex<Vec<String>>,
}

impl DryRunExecutor {
    pub fn new() -> Self { Self { log: Mutex::new(Vec::new()) } }
    fn record(&self, s: String) { self.log.lock().unwrap().push(s); }
}

impl Default for DryRunExecutor {
    fn default() -> Self { Self::new() }
}

impl InputExecutor for DryRunExecutor {
    fn type_text(&self, text: &str) -> Result<(), ComputerError> { self.record(format!("type:{}", text)); Ok(()) }
    fn press_key(&self, key: &str) -> Result<(), ComputerError> { self.record(format!("key:{}", key)); Ok(()) }
    fn click(&self, x: i32, y: i32) -> Result<(), ComputerError> { self.record(format!("click:{},{}", x, y)); Ok(()) }
    fn move_mouse(&self, x: i32, y: i32) -> Result<(), ComputerError> { self.record(format!("move:{},{}", x, y)); Ok(()) }
    fn scroll(&self, dx: i32, dy: i32) -> Result<(), ComputerError> { self.record(format!("scroll:{},{}", dx, dy)); Ok(()) }
    fn release_all(&self) -> Result<(), ComputerError> { self.record("release_all".into()); Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn normalize() {
        assert_eq!(normalize_key("enter"), "Enter");
        assert_eq!(normalize_key("a"), "A");
    }
    #[test]
    fn combo_parse() {
        let c = parse_combo("ctrl+shift+t");
        assert_eq!(c.modifiers, vec!["ctrl","shift"]);
        assert_eq!(c.key, "T");
        assert_eq!(flags("ctrl+shift+t"), 3);
    }
    #[test]
    fn held() {
        let mut h = HeldState::new();
        h.press("a");
        assert!(h.is_held("a"));
        h.release_all();
        assert!(!h.is_held("a"));
    }
    #[test]
    fn dryrun() {
        let d = DryRunExecutor::new();
        d.click(1,2).unwrap();
        assert_eq!(d.log.lock().unwrap().len(), 1);
    }
}
