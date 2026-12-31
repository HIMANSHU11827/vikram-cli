use crate::ComputerError;
use crate::accessibility::{
    ClickIdentityVerdict, ElementIdentitySnapshot, ElementIdentityVerifier, ElementTable,
};
use crate::capture::{CapturedFrame, Capturer, ChangeGate};
use crate::input::InputExecutor;
use crate::safety::{SafetyGate, Verdict};
use std::sync::Mutex;

pub type Frame = CapturedFrame;

/// Where the computer-use session is about to act, published before the safety
/// gate has decided so the user sees the pointer target while a risky step is
/// still being evaluated (Freefall's show-target-before-the-gate rule).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetPreview {
    pub label: String,
    pub x: i32,
    pub y: i32,
}

/// Result of an action together with its settle-verify outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActOutcome {
    pub action: String,
    pub verified: bool,
    pub settle_attempts: u32,
}

pub struct ComputerUseSession {
    pub safety: SafetyGate,
    pub capturer: Box<dyn Capturer>,
    pub elements: ElementTable,
    pub dry_run: bool,
    pub executor: Box<dyn InputExecutor>,
    pub frame_hold: ChangeGate,
    last_frame: Mutex<Option<CapturedFrame>>,
    pending_preview: Mutex<Option<TargetPreview>>,
    pub settle_steps: u32,
}

impl ComputerUseSession {
    pub fn new(
        safety: SafetyGate,
        capturer: Box<dyn Capturer>,
        elements: ElementTable,
        dry_run: bool,
        executor: Box<dyn InputExecutor>,
    ) -> Self {
        Self {
            safety,
            capturer,
            elements,
            dry_run,
            executor,
            frame_hold: ChangeGate::new(1),
            last_frame: Mutex::new(None),
            pending_preview: Mutex::new(None),
            settle_steps: 3,
        }
    }

    /// Resolve a command's target element without acting, for pointer preview.
    pub fn preview_target(&self, command: &str) -> Option<TargetPreview> {
        let cmd = command.trim();
        let rest = cmd.strip_prefix("click ")?;
        let id = rest.trim().trim_start_matches('#');
        let el = self
            .elements
            .elements
            .iter()
            .find(|e| e.id == id)
            .or_else(|| {
                id.parse::<usize>()
                    .ok()
                    .and_then(|n| self.elements.elements.get(n.saturating_sub(1)))
            })?;
        let (x, y) = el.center();
        Some(TargetPreview {
            label: format!("#{} {}", el.id, el.name),
            x,
            y,
        })
    }

    pub fn pending_preview(&self) -> Option<TargetPreview> {
        self.pending_preview.lock().unwrap().clone()
    }

    pub fn capture_frame(&self) -> Frame {
        self.capturer
            .capture()
            .unwrap_or_else(|_| CapturedFrame::new(0, 0, vec![]))
    }

    pub fn perceive(&self) -> Vec<crate::accessibility::Element> {
        self.elements.elements.clone()
    }

    /// Captures a pre-click identity snapshot for element `id` (or 1-based `#N` index).
    pub fn snapshot_element_identity(&self, target: &str) -> Option<ElementIdentitySnapshot> {
        let id = target.trim().trim_start_matches('#');
        let el = self
            .elements
            .elements
            .iter()
            .find(|e| e.id == id)
            .or_else(|| {
                id.parse::<usize>()
                    .ok()
                    .and_then(|n| self.elements.elements.get(n.saturating_sub(1)))
            })?;
        Some(ElementIdentityVerifier::snapshot(el))
    }

    /// Verifies that the element at `(px, py)` (or matching `before.target_id`) still has the
    /// same role and name/label after a click or UI settle, catching popup/button swaps.
    pub fn verify_click_identity(
        &self,
        before: &ElementIdentitySnapshot,
        px: i32,
        py: i32,
    ) -> ClickIdentityVerdict {
        ElementIdentityVerifier::verify_at_point(before, &self.elements, px, py)
    }

    pub fn act(&mut self, command: &str) -> Result<String, String> {
        // Publish the pointer target before the safety gate evaluates.
        let preview = self.preview_target(command);
        *self.pending_preview.lock().unwrap() = preview.clone();
        // The gate judges the resolved target too, so a harmless-looking
        // command aimed at a destructive control still prompts.
        let gate_input = match &preview {
            Some(p) => format!("{command} {}", p.label),
            None => command.to_owned(),
        };
        let v = self.safety.evaluate(&gate_input);
        if v == Verdict::Block || v == Verdict::Ask {
            return Err(format!("denied: {:?}", v));
        }
        // safety gate check explicit
        if self.safety.check(&gate_input).is_err() {
            return Err("safety blocked".into());
        }
        // parse + execute
        let cmd = command.trim();
        if let Some(rest) = cmd.strip_prefix("click ") {
            let id = rest.trim().trim_start_matches('#');
            if let Some(el) = self.elements.elements.iter().find(|e| e.id == id) {
                let cx = el.x + (el.width as i32 / 2);
                let cy = el.y + (el.height as i32 / 2);
                self.executor.click(cx, cy).map_err(|e| e.to_string())?;
                return Ok(format!("clicked #{}", id));
            }
            // click #N by index
            if let Ok(n) = id.parse::<usize>() {
                if let Some(el) = self.elements.elements.get(n.saturating_sub(1)) {
                    let cx = el.x + (el.width as i32 / 2);
                    let cy = el.y + (el.height as i32 / 2);
                    self.executor.click(cx, cy).map_err(|e| e.to_string())?;
                    return Ok(format!("clicked #{}", n));
                }
            }
            return Err("element not found".into());
        }
        if let Some(rest) = cmd.strip_prefix("type ") {
            self.executor.type_text(rest).map_err(|e| e.to_string())?;
            return Ok(format!("typed"));
        }
        if let Some(rest) = cmd.strip_prefix("press ") {
            let key = crate::input::normalize_key(rest.trim());
            self.executor.press_key(&key).map_err(|e| e.to_string())?;
            return Ok(format!("pressed {}", key));
        }
        if cmd == "scroll" || cmd.starts_with("scroll ") {
            self.executor.scroll(0, 100).map_err(|e| e.to_string())?;
            return Ok("scrolled".into());
        }
        Err("unknown command".into())
    }

    /// Act, then settle-verify: capture the baseline before acting and poll
    /// the change gate up to `settle_steps` captures until the screen changed.
    /// A refused action does not capture or verify at all.
    pub fn act_and_verify(&mut self, command: &str) -> Result<ActOutcome, String> {
        if self.last_frame.lock().unwrap().is_none() {
            let baseline = self.capture_frame();
            *self.last_frame.lock().unwrap() = Some(baseline);
        }
        let action = self.act(command)?;
        let mut attempts = 0;
        let mut verified = false;
        for _ in 0..self.settle_steps.max(1) {
            attempts += 1;
            if self.verify_action() {
                verified = true;
                break;
            }
        }
        Ok(ActOutcome {
            action,
            verified,
            settle_attempts: attempts,
        })
    }

    pub fn verify_action(&mut self) -> bool {
        let before = self.last_frame.lock().unwrap().clone();
        let after = self.capture_frame();
        *self.last_frame.lock().unwrap() = Some(after.clone());
        match before {
            None => {
                // store first
                *self.last_frame.lock().unwrap() = Some(after);
                true
            }
            Some(b) => {
                self.frame_hold.last_hash = Some(after.hash);
                b.hash.abs_diff(after.hash) >= self.frame_hold.threshold
            }
        }
    }
}

// DryRunCapturer for tests
pub struct DryRunCapturer {
    pub counter: Mutex<u64>,
    pub frames: Vec<CapturedFrame>,
}

impl DryRunCapturer {
    pub fn new() -> Self {
        Self {
            counter: Mutex::new(0),
            frames: vec![CapturedFrame::new(1, 1, vec![1])],
        }
    }
}

impl Default for DryRunCapturer {
    fn default() -> Self {
        Self::new()
    }
}

impl Capturer for DryRunCapturer {
    fn capture(&self) -> Result<CapturedFrame, ComputerError> {
        let mut c = self.counter.lock().unwrap();
        *c += 1;
        let v = *c as u8;
        Ok(CapturedFrame::new(1, 1, vec![v]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accessibility::Element;
    use crate::input::DryRunExecutor;

    #[test]
    fn capture_and_perceive() {
        let capt = Box::new(DryRunCapturer::new());
        let mut table = ElementTable::new();
        table.insert(Element {
            id: "1".into(),
            role: "button".into(),
            name: "OK".into(),
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        });
        let exec = Box::new(DryRunExecutor::new());
        let mut sess = ComputerUseSession::new(SafetyGate::new(), capt, table, true, exec);
        let f = sess.capture_frame();
        assert_eq!(f.width, 1);
        let els = sess.perceive();
        assert_eq!(els.len(), 1);
    }

    #[test]
    fn act_click() {
        let capt = Box::new(DryRunCapturer::new());
        let mut table = ElementTable::new();
        table.insert(Element {
            id: "1".into(),
            role: "button".into(),
            name: "OK".into(),
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        });
        let exec = Box::new(DryRunExecutor::new());
        let mut sess = ComputerUseSession::new(SafetyGate::new(), capt, table, true, exec);
        let r = sess.act("click #1");
        assert!(r.is_ok());
    }

    #[test]
    fn act_blocked() {
        let capt = Box::new(DryRunCapturer::new());
        let table = ElementTable::new();
        let exec = Box::new(DryRunExecutor::new());
        let mut sess = ComputerUseSession::new(SafetyGate::new(), capt, table, true, exec);
        let r = sess.act("rm -rf /");
        assert!(r.is_err());
    }

    struct StaticCapturer;
    impl Capturer for StaticCapturer {
        fn capture(&self) -> Result<CapturedFrame, ComputerError> {
            Ok(CapturedFrame::new(1, 1, vec![7]))
        }
    }

    #[test]
    fn act_and_verify_reports_change_on_first_settle_capture() {
        let capt = Box::new(DryRunCapturer::new());
        let mut table = ElementTable::new();
        table.insert(Element {
            id: "1".into(),
            role: "button".into(),
            name: "OK".into(),
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        });
        let exec = Box::new(DryRunExecutor::new());
        let mut sess = ComputerUseSession::new(SafetyGate::new(), capt, table, true, exec);
        let out = sess.act_and_verify("click #1").unwrap();
        assert_eq!(out.action, "clicked #1");
        assert!(out.verified, "changed screen must verify");
        assert_eq!(out.settle_attempts, 1);
    }

    #[test]
    fn act_and_verify_reports_unverified_when_screen_never_changes() {
        let capt = Box::new(StaticCapturer);
        let mut table = ElementTable::new();
        table.insert(Element {
            id: "1".into(),
            role: "button".into(),
            name: "OK".into(),
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        });
        let exec = Box::new(DryRunExecutor::new());
        let mut sess = ComputerUseSession::new(SafetyGate::new(), capt, table, true, exec);
        sess.settle_steps = 2;
        let out = sess.act_and_verify("click #1").unwrap();
        assert!(!out.verified);
        assert_eq!(out.settle_attempts, 2, "bounded settle budget");
    }

    #[test]
    fn act_and_verify_refused_action_returns_error_without_verifying() {
        let capt = Box::new(StaticCapturer);
        let exec = Box::new(DryRunExecutor::new());
        let mut sess =
            ComputerUseSession::new(SafetyGate::new(), capt, ElementTable::new(), true, exec);
        let err = sess.act_and_verify("rm -rf /").unwrap_err();
        assert!(err.starts_with("denied"));
    }

    #[test]
    fn preview_target_resolves_by_id_and_index() {
        let capt = Box::new(DryRunCapturer::new());
        let mut table = ElementTable::new();
        table.insert(Element {
            id: "7".into(),
            role: "button".into(),
            name: "OK".into(),
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        });
        let exec = Box::new(DryRunExecutor::new());
        let sess = ComputerUseSession::new(SafetyGate::new(), capt, table, true, exec);
        let by_id = sess.preview_target("click #7").unwrap();
        assert_eq!((by_id.x, by_id.y), (5, 5));
        let by_index = sess.preview_target("click #1").unwrap();
        assert_eq!((by_index.x, by_index.y), (5, 5));
        assert!(sess.preview_target("type hello").is_none());
    }

    #[test]
    fn preview_is_available_even_when_gate_asks() {
        let capt = Box::new(DryRunCapturer::new());
        let mut table = ElementTable::new();
        table.insert(Element {
            id: "9".into(),
            role: "button".into(),
            name: "Delete all".into(),
            x: 2,
            y: 4,
            width: 10,
            height: 10,
        });
        let exec = Box::new(DryRunExecutor::new());
        let mut sess = ComputerUseSession::new(SafetyGate::new(), capt, table, true, exec);
        let r = sess.act("click #9");
        // "delete" triggers Ask, so the action is denied…
        assert!(r.is_err());
        // …but the pointer target was already published for the UI.
        let p = sess.pending_preview().unwrap();
        assert_eq!((p.x, p.y), (7, 9));
        assert!(p.label.contains("Delete all"));
    }

    #[test]
    fn act_type_press_scroll() {
        let capt = Box::new(DryRunCapturer::new());
        let table = ElementTable::new();
        let exec = Box::new(DryRunExecutor::new());
        let mut sess = ComputerUseSession::new(SafetyGate::new(), capt, table, true, exec);
        assert!(sess.act("type hello").is_ok());
        assert!(sess.act("press enter").is_ok());
        assert!(sess.act("scroll").is_ok());
    }

    #[test]
    fn verify_action() {
        let capt = Box::new(DryRunCapturer::new());
        let table = ElementTable::new();
        let exec = Box::new(DryRunExecutor::new());
        let mut sess = ComputerUseSession::new(SafetyGate::new(), capt, table, true, exec);
        let _ = sess.capture_frame();
        // store initial
        *sess.last_frame.lock().unwrap() = Some(sess.capture_frame());
        let v = sess.verify_action();
        // frames differ due counter
        assert!(v);
    }
}
