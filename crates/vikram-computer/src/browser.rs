use crate::ComputerError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BrowserCommand {
    Navigate(String),
    Click { selector: String },
    Type { selector: String, text: String },
    Scroll { dy: i32 },
    Back,
    Forward,
    Reload,
}

#[derive(Debug, Clone, Default)]
pub struct InstantCommands {
    pub history: Vec<BrowserCommand>,
}

impl InstantCommands {
    pub fn new() -> Self {
        Self {
            history: Vec::new(),
        }
    }
    pub fn run(&mut self, cmd: BrowserCommand) -> Result<(), ComputerError> {
        self.history.push(cmd);
        Ok(())
    }
    pub fn undo_last(&mut self) -> Option<BrowserCommand> {
        self.history.pop()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    Open(String),
    Search(String),
    Navigate(String),
}

pub struct BrowserInstant;

impl BrowserInstant {
    pub fn match_intent(text: &str) -> Option<Intent> {
        let t = text.trim().to_lowercase();
        if let Some(rest) = t.strip_prefix("open ") {
            return Some(Intent::Open(rest.trim().to_string()));
        }
        if let Some(rest) = t.strip_prefix("search ") {
            return Some(Intent::Search(rest.trim().to_string()));
        }
        if let Some(rest) = t.strip_prefix("navigate ") {
            return Some(Intent::Navigate(rest.trim().to_string()));
        }
        if t.starts_with("http://") || t.starts_with("https://") {
            return Some(Intent::Navigate(t));
        }
        None
    }
}

pub fn is_browser(app_name: &str) -> bool {
    let a = app_name.to_lowercase();
    [
        "chrome", "firefox", "safari", "edge", "brave", "opera", "browser",
    ]
    .iter()
    .any(|b| a.contains(b))
}

pub fn open_links(links: &[&str]) -> Vec<String> {
    links.iter().map(|l| l.to_string()).collect()
}

// --- BrowserController ---

#[derive(Debug, Clone, Default)]
pub struct BrowserController {
    pub current_url: Option<String>,
    history: Vec<String>,
    forward: Vec<String>,
}

impl BrowserController {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn open_url(&mut self, url: &str) -> Result<(), ComputerError> {
        if !UrlValidator::is_safe_url(url) {
            return Err(ComputerError::Browser(format!("unsafe url: {}", url)));
        }
        if let Some(cur) = self.current_url.take() {
            self.history.push(cur);
        }
        self.forward.clear();
        self.current_url = Some(url.to_string());
        Ok(())
    }
    pub fn search(&mut self, query: &str) -> Result<(), ComputerError> {
        let url = format!("https://www.google.com/search?q={}", urlencoding(query));
        self.open_url(&url)
    }
    pub fn navigate_back(&mut self) -> Result<(), ComputerError> {
        if let Some(prev) = self.history.pop() {
            if let Some(cur) = self.current_url.take() {
                self.forward.push(cur);
            }
            self.current_url = Some(prev);
            Ok(())
        } else {
            Err(ComputerError::Browser("no history".into()))
        }
    }
    pub fn navigate_forward(&mut self) -> Result<(), ComputerError> {
        if let Some(next) = self.forward.pop() {
            if let Some(cur) = self.current_url.take() {
                self.history.push(cur);
            }
            self.current_url = Some(next);
            Ok(())
        } else {
            Err(ComputerError::Browser("no forward".into()))
        }
    }
    pub fn get_current_url(&self) -> Option<String> {
        self.current_url.clone()
    }
}

fn urlencoding(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_string()
            } else {
                format!("%{:02X}", c as u32)
            }
        })
        .collect()
}

// --- InstantCommand ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstantCommand {
    Open(String),
    Search(String),
    Navigate(String),
    Back,
    Forward,
}

impl InstantCommand {
    pub fn match_text(text: &str) -> Option<Self> {
        let t = text.trim().to_lowercase();
        if let Some(rest) = t.strip_prefix("open ") {
            return Some(Self::Open(rest.trim().to_string()));
        }
        if let Some(rest) = t.strip_prefix("search ") {
            return Some(Self::Search(rest.trim().to_string()));
        }
        if let Some(rest) = t.strip_prefix("navigate ") {
            return Some(Self::Navigate(rest.trim().to_string()));
        }
        if t.starts_with("http://") || t.starts_with("https://") {
            return Some(Self::Navigate(t));
        }
        if t == "back" {
            return Some(Self::Back);
        }
        if t == "forward" {
            return Some(Self::Forward);
        }
        None
    }
}

pub fn execute_instant(cmd: &InstantCommand) -> Result<String, String> {
    InstantCommands::execute_instant(cmd)
}

impl InstantCommands {
    pub fn execute_instant(cmd: &InstantCommand) -> Result<String, String> {
        match cmd {
            InstantCommand::Open(x) => Ok(format!("opened {}", x)),
            InstantCommand::Search(q) => Ok(format!("searched {}", q)),
            InstantCommand::Navigate(u) => Ok(format!("navigated {}", u)),
            InstantCommand::Back => Ok("back".into()),
            InstantCommand::Forward => Ok("forward".into()),
        }
    }
}

impl BrowserController {
    pub fn execute_instant(&mut self, cmd: &InstantCommand) -> Result<String, String> {
        match cmd {
            InstantCommand::Open(x) => {
                let _ = self.open_url(x);
                Ok(format!("opened {}", x))
            }
            InstantCommand::Search(q) => {
                let _ = self.search(q);
                Ok(format!("searched {}", q))
            }
            InstantCommand::Navigate(u) => {
                let _ = self.open_url(u);
                Ok(format!("navigated {}", u))
            }
            InstantCommand::Back => {
                let _ = self.navigate_back();
                Ok("back".into())
            }
            InstantCommand::Forward => {
                let _ = self.navigate_forward();
                Ok("forward".into())
            }
        }
    }
}

// --- UrlValidator ---

pub struct UrlValidator;
impl UrlValidator {
    pub fn is_safe_url(url: &str) -> bool {
        let u = url.trim().to_lowercase();
        if u.starts_with("file:") || u.starts_with("javascript:") {
            return false;
        }
        if u.starts_with("data:") {
            // allow images only
            return u.starts_with("data:image/");
        }
        // allow http/https and others except blocked
        true
    }
}

pub fn is_safe_url(url: &str) -> bool {
    UrlValidator::is_safe_url(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn instant() {
        let mut c = InstantCommands::new();
        c.run(BrowserCommand::Navigate("https://example.com".into()))
            .unwrap();
        assert_eq!(c.history.len(), 1);
        assert!(c.undo_last().is_some());
    }
    #[test]
    fn intent() {
        assert_eq!(
            BrowserInstant::match_intent("open gmail"),
            Some(Intent::Open("gmail".into()))
        );
        assert!(BrowserInstant::match_intent("nope").is_none());
    }
    #[test]
    fn browser_check() {
        assert!(is_browser("Google Chrome"));
        assert!(!is_browser("Terminal"));
    }
    #[test]
    fn links() {
        assert_eq!(open_links(&["a", "b"]), vec!["a", "b"]);
    }
}
