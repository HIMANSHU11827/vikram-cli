use crate::ComputerError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Safe,
    Ask,
    Block,
}

pub struct SafetyGate {
    pub blocked_keywords: Vec<String>,
    pub ask_keywords: Vec<String>,
    pub kill_switch: bool,
}

impl SafetyGate {
    pub fn new() -> Self {
        Self {
            blocked_keywords: vec!["rm -rf".into(), "format".into(), "mkfs".into()],
            ask_keywords: vec!["delete".into(), "send".into(), "sudo".into()],
            kill_switch: false,
        }
    }
    pub fn evaluate(&self, action: &str) -> Verdict {
        if self.kill_switch {
            return Verdict::Block;
        }
        let lower = action.to_lowercase();
        for k in &self.blocked_keywords {
            if lower.contains(k) {
                return Verdict::Block;
            }
        }
        for k in &self.ask_keywords {
            if lower.contains(k) {
                return Verdict::Ask;
            }
        }
        Verdict::Safe
    }
    pub fn check(&self, action: &str) -> Result<Verdict, ComputerError> {
        let v = self.evaluate(action);
        if v == Verdict::Block {
            return Err(ComputerError::Safety(action.to_string()));
        }
        Ok(v)
    }
    pub fn check_read(&self, path: &str) -> Verdict {
        if self.kill_switch {
            return Verdict::Block;
        }
        let lower = path.to_lowercase();
        if lower.contains("..") || lower.contains("/etc/") || lower.contains("secret") {
            Verdict::Ask
        } else {
            Verdict::Safe
        }
    }
    pub fn check_write(&self, path: &str) -> Verdict {
        if self.kill_switch {
            return Verdict::Block;
        }
        let lower = path.to_lowercase();
        if lower.contains("/system") || lower.contains("passwd") {
            Verdict::Block
        } else if lower.contains("..") {
            Verdict::Ask
        } else {
            Verdict::Safe
        }
    }
    pub fn check_command(&self, cmd: &str) -> Verdict {
        if self.kill_switch {
            return Verdict::Block;
        }
        // secret detection in shell expansion
        let lower = cmd.to_lowercase();
        for k in &self.blocked_keywords {
            if lower.contains(k) {
                return Verdict::Block;
            }
        }
        for k in &self.ask_keywords {
            if lower.contains(k) {
                return Verdict::Ask;
            }
        }
        // detect secrets in $VAR or ${VAR} expansion
        if cmd.contains("$(") || cmd.contains("`") {
            return Verdict::Ask;
        }
        let secret_patterns = ["password", "token", "api_key", "secret"];
        for p in secret_patterns {
            if lower.contains(p) {
                return Verdict::Ask;
            }
        }
        Verdict::Safe
    }
    pub fn check_open(&self, target: &str) -> Verdict {
        if self.kill_switch {
            return Verdict::Block;
        }
        if target.starts_with("file://") {
            Verdict::Ask
        } else {
            Verdict::Safe
        }
    }
    pub fn check_url(&self, url: &str) -> Verdict {
        if self.kill_switch {
            return Verdict::Block;
        }
        let lower = url.to_lowercase();
        if lower.starts_with("http://") {
            Verdict::Ask
        } else if lower.contains("javascript:") {
            Verdict::Block
        } else {
            Verdict::Safe
        }
    }
    pub fn is_risky_click(&self, x: i32, y: i32, label: &str) -> bool {
        if self.kill_switch {
            return true;
        }
        let l = label.to_lowercase();
        l.contains("delete") || l.contains("pay") || l.contains("confirm") || (x < 0 || y < 0)
    }
}
impl Default for SafetyGate {
    fn default() -> Self {
        Self::new()
    }
}
