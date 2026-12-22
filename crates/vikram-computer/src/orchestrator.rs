use crate::ComputerError;
use crate::accessibility::ElementTable;
use crate::capture::{CapturedFrame, Capturer, ChangeGate};
use crate::input::{DryRunExecutor, InputExecutor};
use crate::safety::{SafetyGate, Verdict};
use std::sync::Mutex;

pub type Frame = CapturedFrame;

pub struct ComputerUseSession {
    pub safety: SafetyGate,
    pub capturer: Box<dyn Capturer>,
    pub elements: ElementTable,
    pub dry_run: bool,
    pub executor: Box<dyn InputExecutor>,
    pub frame_hold: ChangeGate,
    last_frame: Mutex<Option<CapturedFrame>>,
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
        }
    }

    pub fn capture_frame(&self) -> Frame {
        self.capturer.capture().unwrap_or_else(|_| CapturedFrame::new(0, 0, vec![]))
    }

    pub fn perceive(&self) -> Vec<crate::accessibility::Element> {
        self.elements.elements.clone()
    }

    pub fn act(&mut self, command: &str) -> Result<String, String> {
        let v = self.safety.evaluate(command);
        if v == Verdict::Block || v == Verdict::Ask {
            return Err(format!("denied: {:?}", v));
        }
        // safety gate check explicit
        if self.safety.check(command).is_err() {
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
            Some(b) => self.frame_hold.changed(&b) || self.frame_hold.changed(&after),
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
        Self { counter: Mutex::new(0), frames: vec![CapturedFrame::new(1, 1, vec![1])] }
    }
}

impl Default for DryRunCapturer {
    fn default() -> Self { Self::new() }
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

    #[test]
    fn capture_and_perceive() {
        let capt = Box::new(DryRunCapturer::new());
        let mut table = ElementTable::new();
        table.insert(Element { id: "1".into(), role: "button".into(), name: "OK".into(), x: 0, y: 0, width: 10, height: 10 });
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
        table.insert(Element { id: "1".into(), role: "button".into(), name: "OK".into(), x: 0, y: 0, width: 10, height: 10 });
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
