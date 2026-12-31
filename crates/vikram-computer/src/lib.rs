use thiserror::Error;

pub use accessibility::{
    ClickIdentityVerdict, Element, ElementIdentity, ElementIdentitySnapshot,
    ElementIdentityVerifier, ElementResolver, ElementTable,
};
pub use browser::{
    BrowserCommand, BrowserController, InstantCommand, InstantCommands, UrlValidator,
    execute_instant, is_safe_url,
};
pub use capture::{
    CACHE_SAFE_SCREENSHOT_BUDGET_BYTES, COMPACT_413_SCREENSHOT_BUDGET_BYTES, CachedScreenshot,
    CapturedFrame, Capturer, CapturerRegistry, ChangeGate, FrameRing, InMemoryCapturer,
    ScreenCapture, ScreenshotBudget, ScreenshotEncoding, compress_png_to_jpeg_native,
};
pub use input::{
    HUMAN_MOTION_MIN_DISPLACEMENT_PX, HUMAN_MOTION_MIN_SAMPLES, InputExecutor, KeyNormalization,
    MotionClassification, PointerMotionDetector, PointerSample,
};
pub use orchestrator::{ComputerUseSession, DryRunCapturer, Frame};
pub use safety::{SafetyGate, Verdict};
pub use vikram_events;

#[derive(Debug, Error)]
pub enum ComputerError {
    #[error("capture failed: {0}")]
    Capture(String),
    #[error("input failed: {0}")]
    Input(String),
    #[error("safety blocked: {0}")]
    Safety(String),
    #[error("accessibility error: {0}")]
    Accessibility(String),
    #[error("browser error: {0}")]
    Browser(String),
}

pub mod accessibility;
pub mod browser;
pub mod capture;
pub mod input;
pub mod orchestrator;
pub mod perception;
pub mod safety;
pub use perception::{BasicPerceiver, PerceptionPipeline, PerceptionResult, ScreenPerceiver};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_gate_detects_change() {
        let mut g = capture::ChangeGate::new(1);
        let f1 = capture::CapturedFrame::new(10, 10, vec![1, 2, 3]);
        let f2 = capture::CapturedFrame::new(10, 10, vec![9, 9, 9]);
        assert!(g.changed(&f1));
        assert!(g.changed(&f2));
    }

    #[test]
    fn change_gate_no_change_below_threshold() {
        let mut g = capture::ChangeGate::new(1000);
        let f1 = capture::CapturedFrame::new(10, 10, vec![1, 2, 3]);
        let f2 = capture::CapturedFrame::new(10, 10, vec![1, 2, 4]);
        assert!(g.changed(&f1));
        // hash diff small; threshold huge -> not changed
        assert!(!g.changed(&f2));
    }

    #[test]
    fn element_table() {
        let mut t = accessibility::ElementTable::new();
        t.insert(accessibility::Element {
            id: "1".into(),
            role: "button".into(),
            name: "OK".into(),
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        });
        assert_eq!(t.find_by_role("button").len(), 1);
        assert!(t.find_by_name("OK").is_some());
    }

    #[test]
    fn key_normalization() {
        assert_eq!(input::KeyNormalization::normalize("enter"), "Enter");
        assert_eq!(input::KeyNormalization::normalize("a"), "A");
        assert_eq!(input::KeyNormalization::normalize("ArrowUp"), "ArrowUp");
    }

    #[test]
    fn safety_verdicts() {
        let g = safety::SafetyGate::new();
        assert_eq!(g.evaluate("click button"), safety::Verdict::Safe);
        assert_eq!(g.evaluate("delete file"), safety::Verdict::Ask);
        assert_eq!(g.evaluate("rm -rf /"), safety::Verdict::Block);
        assert!(g.check("rm -rf /").is_err());
    }

    #[test]
    fn safety_new_methods() {
        let mut g = safety::SafetyGate::new();
        assert_eq!(g.check_read("foo.txt"), safety::Verdict::Safe);
        assert_eq!(g.check_url("http://x"), safety::Verdict::Ask);
        assert_eq!(g.check_url("javascript:alert(1)"), safety::Verdict::Block);
        assert!(g.is_risky_click(1, 1, "Delete now"));
        g.kill_switch = true;
        assert_eq!(g.check_command("ls"), safety::Verdict::Block);
    }

    #[test]
    fn capture_new() {
        assert_eq!(capture::ChangeGate::fit_size(200, 100, 100, 100), (100, 50));
        assert_eq!(capture::ChangeGate::downscale(&[1, 2, 3, 4], 2), vec![1, 3]);
        assert_eq!(capture::ChangeGate::diff_score(&[1, 2], &[1, 3]), 1);
        let mut r = capture::FrameRing::new(2);
        r.push(capture::CapturedFrame::new(1, 1, vec![1]));
        r.push(capture::CapturedFrame::new(1, 1, vec![2]));
        r.push(capture::CapturedFrame::new(1, 1, vec![3]));
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn accessibility_parse() {
        let t = accessibility::ElementTable::parse(
            r#"[{"id":"1","role":"button","name":"OK","x":0,"y":0,"width":10,"height":10}]"#,
        );
        assert_eq!(t.elements.len(), 1);
        assert_eq!(accessibility::MAX_ELEMENTS, 1000);
    }

    #[test]
    fn browser_instant() {
        let mut c = browser::InstantCommands::new();
        c.run(browser::BrowserCommand::Navigate(
            "https://example.com".into(),
        ))
        .unwrap();
        assert_eq!(c.history.len(), 1);
        let undone = c.undo_last();
        assert!(undone.is_some());
        assert!(c.history.is_empty());
    }
}
