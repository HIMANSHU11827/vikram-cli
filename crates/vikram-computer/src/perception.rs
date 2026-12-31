use crate::Frame;
use crate::accessibility::{Element, ElementTable};

#[derive(Debug, Clone)]
pub struct PerceptionResult {
    pub elements: Vec<Element>,
    pub text: String,
    pub change_score: f32,
}

impl PerceptionResult {
    pub fn diff_score(&self, other: &PerceptionResult) -> f32 {
        let el_diff = (self.elements.len() as i32 - other.elements.len() as i32).abs() as f32;
        let text_diff = if self.text == other.text { 0.0 } else { 1.0 };
        el_diff + text_diff
    }
}

pub trait ScreenPerceiver {
    fn perceive(&self, frame: &Frame) -> PerceptionResult;
}

#[derive(Debug, Default, Clone)]
pub struct BasicPerceiver {
    pub table: ElementTable,
}

impl BasicPerceiver {
    pub fn new(table: ElementTable) -> Self {
        Self { table }
    }
}

impl ScreenPerceiver for BasicPerceiver {
    fn perceive(&self, _frame: &Frame) -> PerceptionResult {
        PerceptionResult {
            elements: self.table.elements.clone(),
            text: String::new(),
            change_score: 0.0,
        }
    }
}

pub struct PerceptionPipeline {
    pub perceiver: Box<dyn ScreenPerceiver>,
    pub last: Option<PerceptionResult>,
}

impl PerceptionPipeline {
    pub fn new(perceiver: Box<dyn ScreenPerceiver>) -> Self {
        Self {
            perceiver,
            last: None,
        }
    }

    pub fn diff_score(&self, a: &PerceptionResult, b: &PerceptionResult) -> f32 {
        a.diff_score(b)
    }

    pub fn run(&mut self, frame: &Frame) -> PerceptionResult {
        let mut result = self.perceiver.perceive(frame);
        if let Some(last) = &self.last {
            result.change_score = last.diff_score(&result);
        } else {
            result.change_score = 0.0;
        }
        self.last = Some(result.clone());
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accessibility::ElementTable;
    use crate::capture::CapturedFrame;

    #[test]
    fn basic_perceiver_returns_elements() {
        let mut t = ElementTable::new();
        t.insert(Element {
            id: "1".into(),
            role: "button".into(),
            name: "OK".into(),
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        });
        let p = BasicPerceiver::new(t);
        let f = CapturedFrame::new(1, 1, vec![]);
        let r = p.perceive(&f);
        assert_eq!(r.elements.len(), 1);
        assert!(r.text.is_empty());
        assert_eq!(r.change_score, 0.0);
    }

    #[test]
    fn pipeline_stores_last_and_diff() {
        let mut t = ElementTable::new();
        t.insert(Element {
            id: "1".into(),
            role: "button".into(),
            name: "OK".into(),
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        });
        let p = Box::new(BasicPerceiver::new(t));
        let mut pipe = PerceptionPipeline::new(p);
        let f = CapturedFrame::new(1, 1, vec![]);
        let r1 = pipe.run(&f);
        assert_eq!(r1.change_score, 0.0);
        assert!(pipe.last.is_some());
        // modify? perceiver static; diff 0
        let r2 = pipe.run(&f);
        assert_eq!(r2.change_score, 0.0);
    }
}
