use std::collections::HashSet;

use serde::{Deserialize, Serialize};

pub const MAX_ELEMENTS: usize = 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Element {
    pub id: String,
    pub role: String,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Element {
    pub fn bounds(&self) -> (i32, i32, u32, u32) {
        (self.x, self.y, self.width, self.height)
    }
    pub fn contains_point(&self, px: i32, py: i32) -> bool {
        px >= self.x
            && py >= self.y
            && px < self.x + self.width as i32
            && py < self.y + self.height as i32
    }
    pub fn center(&self) -> (i32, i32) {
        (
            self.x + self.width as i32 / 2,
            self.y + self.height as i32 / 2,
        )
    }
}

pub struct ElementResolver;

impl ElementResolver {
    pub fn resolve(ref_str: &str, table: &ElementTable) -> Option<Element> {
        let s = ref_str.trim();
        if let Some(num) = s.strip_prefix('#') {
            if let Ok(n) = num.trim().parse::<usize>() {
                if n >= 1 && n <= table.elements.len() {
                    return Some(table.elements[n - 1].clone());
                }
                // also match by id
                return table.elements.iter().find(|e| e.id == num.trim()).cloned();
            }
        }
        let lower = s.to_lowercase();
        table
            .elements
            .iter()
            .find(|e| {
                e.name.to_lowercase().contains(&lower) || e.role.to_lowercase().contains(&lower)
            })
            .cloned()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ElementTable {
    pub elements: Vec<Element>,
}

impl ElementTable {
    pub fn new() -> Self {
        Self {
            elements: Vec::new(),
        }
    }
    pub fn insert(&mut self, el: Element) {
        if self.elements.len() < MAX_ELEMENTS {
            self.elements.push(el);
        }
    }
    pub fn find_by_role(&self, role: &str) -> Vec<&Element> {
        self.elements.iter().filter(|e| e.role == role).collect()
    }
    pub fn find_by_name(&self, name: &str) -> Option<&Element> {
        self.elements.iter().find(|e| e.name == name)
    }
    pub fn visible_elements(&self) -> Vec<&Element> {
        self.elements.iter().collect()
    }
    pub fn count(&self) -> usize {
        self.elements.len()
    }
    pub fn parse(input: &str) -> Self {
        // Try JSON array of objects first
        if let Ok(v) = serde_json::from_str::<Vec<Element>>(input) {
            let mut t = Self::new();
            for el in v {
                t.insert(el);
            }
            return t;
        }
        // Fallback: lines "id|role|name|x|y|w|h"
        let mut t = Self::new();
        for line in input.lines() {
            let parts: Vec<&str> = line.split('|').collect();
            if parts.len() >= 7 {
                if let (Ok(x), Ok(y), Ok(w), Ok(h)) = (
                    parts[3].parse(),
                    parts[4].parse(),
                    parts[5].parse(),
                    parts[6].parse(),
                ) {
                    t.insert(Element {
                        id: parts[0].into(),
                        role: parts[1].into(),
                        name: parts[2].into(),
                        x,
                        y,
                        width: w,
                        height: h,
                    });
                }
            }
        }
        t
    }
}

/// Normalized role + name/label identity of a UI element, stripped of transient
/// state/attribute noise so pre/post-click checks detect popup or button swaps.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ElementIdentity {
    pub role: String,
    pub name: String,
}

impl ElementIdentity {
    /// Extracts a normalized [`ElementIdentity`] from an [`Element`].
    pub fn from_element(el: &Element) -> Self {
        Self::from_role_name(&el.role, &el.name)
    }

    /// Builds a normalized [`ElementIdentity`] from raw `role` and `name` strings.
    pub fn from_role_name(role: &str, name: &str) -> Self {
        let norm_role = role
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let head = name
            .split(", Value: ")
            .next()
            .unwrap_or(name)
            .split(" Value: ")
            .next()
            .unwrap_or(name)
            .split(" Selected text: ")
            .next()
            .unwrap_or(name);
        let norm_name = head
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        Self {
            role: norm_role,
            name: norm_name,
        }
    }

    /// Returns `true` when both role and normalized name match.
    pub fn matches(&self, other: &Self) -> bool {
        self.role == other.role && self.name == other.name
    }
}

/// Pre-click snapshot of the target element's identity and bounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElementIdentitySnapshot {
    pub target_id: String,
    pub identity: ElementIdentity,
    pub bounds: (i32, i32, u32, u32),
}

/// Result of verifying an element's identity before and after a click or before dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ClickIdentityVerdict {
    Matched,
    Missing {
        expected: ElementIdentity,
    },
    Swapped {
        expected: ElementIdentity,
        actual: ElementIdentity,
    },
}

impl ClickIdentityVerdict {
    /// Returns `true` if the element identity matched.
    pub fn is_match(&self) -> bool {
        matches!(self, Self::Matched)
    }
}

/// Helper for pre/post-click element identity verification to catch popup or button swaps
/// before continuing multi-step UI plans.
#[derive(Debug, Default, Clone, Copy)]
pub struct ElementIdentityVerifier;

impl ElementIdentityVerifier {
    /// Captures a pre-click [`ElementIdentitySnapshot`] for `el`.
    pub fn snapshot(el: &Element) -> ElementIdentitySnapshot {
        ElementIdentitySnapshot {
            target_id: el.id.clone(),
            identity: ElementIdentity::from_element(el),
            bounds: el.bounds(),
        }
    }

    /// Verifies `before` against an optional post-click/pre-dispatch [`Element`].
    pub fn verify_element(
        before: &ElementIdentitySnapshot,
        after: Option<&Element>,
    ) -> ClickIdentityVerdict {
        let Some(el) = after else {
            return ClickIdentityVerdict::Missing {
                expected: before.identity.clone(),
            };
        };
        let actual = ElementIdentity::from_element(el);
        if before.identity.matches(&actual) {
            ClickIdentityVerdict::Matched
        } else {
            ClickIdentityVerdict::Swapped {
                expected: before.identity.clone(),
                actual,
            }
        }
    }

    /// Verifies `before` against an [`ElementTable`] at `(px, py)` (falling back to `target_id`
    /// lookup if no element contains `(px, py)`).
    pub fn verify_at_point(
        before: &ElementIdentitySnapshot,
        table: &ElementTable,
        px: i32,
        py: i32,
    ) -> ClickIdentityVerdict {
        let at_point = table
            .elements
            .iter()
            .rev()
            .find(|el| el.contains_point(px, py))
            .or_else(|| table.elements.iter().find(|el| el.id == before.target_id));
        Self::verify_element(before, at_point)
    }
}

pub const SAME_CONTROL_MIN_IOU: f64 = 0.6;
pub const SAME_CONTROL_MIN_JACCARD: f64 = 0.7;
pub const WINDOW_CORNER_MARGIN_W: i32 = 72;
pub const WINDOW_CORNER_MARGIN_H: i32 = 36;

/// Axis-aligned bounding box for a UI control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ControlBox {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl ControlBox {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn from_element(el: &Element) -> Self {
        Self {
            x: el.x,
            y: el.y,
            w: el.width.min(i32::MAX as u32) as i32,
            h: el.height.min(i32::MAX as u32) as i32,
        }
    }

    pub fn center(&self) -> (i32, i32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }

    pub fn area(&self) -> i64 {
        if self.w <= 0 || self.h <= 0 {
            0
        } else {
            self.w as i64 * self.h as i64
        }
    }
}

/// Computes Intersection-over-Union (IoU) for two [`ControlBox`] rectangles.
pub fn box_iou(a: &ControlBox, b: &ControlBox) -> f64 {
    let area_a = a.area();
    let area_b = b.area();
    if area_a <= 0 || area_b <= 0 {
        return 0.0;
    }
    let ax1 = a.x as i64;
    let ay1 = a.y as i64;
    let ax2 = ax1 + a.w as i64;
    let ay2 = ay1 + a.h as i64;

    let bx1 = b.x as i64;
    let by1 = b.y as i64;
    let bx2 = bx1 + b.w as i64;
    let by2 = by1 + b.h as i64;

    let ix1 = ax1.max(bx1);
    let iy1 = ay1.max(by1);
    let ix2 = ax2.min(bx2);
    let iy2 = ay2.min(by2);

    let iw = (ix2 - ix1).max(0);
    let ih = (iy2 - iy1).max(0);
    let inter = iw * ih;
    if inter == 0 {
        return 0.0;
    }
    let union = area_a + area_b - inter;
    if union <= 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}

/// Replaces ASCII digits with `#`, collapses whitespace, and lowercases row text so
/// live clocks/counters do not cause false-positive SameControl failures.
pub fn normalize_row_text(text: &str) -> String {
    let masked: String = text
        .chars()
        .map(|c| if c.is_ascii_digit() { '#' } else { c })
        .collect();
    masked
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Computes Jaccard token similarity (`|A ∩ B| / |A ∪ B|`) over lowercased alphanumeric tokens.
pub fn jaccard_token_similarity(a: &str, b: &str) -> f64 {
    let tokens_a: HashSet<String> = a
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    let tokens_b: HashSet<String> = b
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();

    if tokens_a.is_empty() && tokens_b.is_empty() {
        return 1.0;
    }
    if tokens_a.is_empty() || tokens_b.is_empty() {
        return 0.0;
    }
    let inter = tokens_a.intersection(&tokens_b).count();
    let union = tokens_a.union(&tokens_b).count();
    inter as f64 / union as f64
}

/// Returns `true` when the control's click center lies inside the top-left or top-right
/// `72x36` OS window-button corner exclusion zone.
pub fn is_in_window_corner_zone(box_rect: &ControlBox, screen_w: i32, screen_h: i32) -> bool {
    if screen_w <= 0 || screen_h <= 0 {
        return false;
    }
    let (cx, cy) = box_rect.center();
    if cy < 0 || cy >= WINDOW_CORNER_MARGIN_H {
        return false;
    }
    let in_top_left = cx >= 0 && cx < WINDOW_CORNER_MARGIN_W;
    let right_start = (screen_w - WINDOW_CORNER_MARGIN_W).max(0);
    let in_top_right = cx >= right_start && cx < screen_w;
    in_top_left || in_top_right
}

/// Full pre/post-action snapshot used by [`SameControlGuard`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlSnapshot {
    pub identity: ElementIdentity,
    pub box_rect: ControlBox,
    pub row_text: String,
    pub window_text: String,
    pub screen_w: i32,
    pub screen_h: i32,
}

/// Verdict produced by [`SameControlGuard::verify`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SameControlVerdict {
    Matched,
    Failed { reason: String },
}

impl SameControlVerdict {
    pub fn is_match(&self) -> bool {
        matches!(self, Self::Matched)
    }
}

/// 5-Invariant SameControl lock guard preventing drift onto wrong controls, popped modals,
/// or OS window-control corners.
#[derive(Debug, Default, Clone, Copy)]
pub struct SameControlGuard;

impl SameControlGuard {
    pub fn verify(before: &ControlSnapshot, after: &ControlSnapshot) -> SameControlVerdict {
        // Invariant 5: OS window-button corner exclusion (72x36 top-left / top-right)
        if is_in_window_corner_zone(&after.box_rect, after.screen_w, after.screen_h) {
            return SameControlVerdict::Failed {
                reason: "target lies inside OS window-button corner exclusion zone (72x36)".into(),
            };
        }

        // Invariant 1: Bounding-box IoU >= 0.6
        let iou = box_iou(&before.box_rect, &after.box_rect);
        if iou < SAME_CONTROL_MIN_IOU {
            return SameControlVerdict::Failed {
                reason: format!("bounding box IoU {iou:.3} < {SAME_CONTROL_MIN_IOU:.2}"),
            };
        }

        // Invariant 2: Exact normalized ElementIdentity (role + name) match
        if !before.identity.matches(&after.identity) {
            return SameControlVerdict::Failed {
                reason: format!(
                    "identity mismatch: expected ({}, {}), got ({}, {})",
                    before.identity.role,
                    before.identity.name,
                    after.identity.role,
                    after.identity.name
                ),
            };
        }

        // Invariant 3: Digit-stripped normalized neighbor row match
        if !before.row_text.trim().is_empty() || !after.row_text.trim().is_empty() {
            let norm_before = normalize_row_text(&before.row_text);
            let norm_after = normalize_row_text(&after.row_text);
            if norm_before != norm_after {
                return SameControlVerdict::Failed {
                    reason: format!(
                        "neighbor row mismatch: expected '{norm_before}', got '{norm_after}'"
                    ),
                };
            }
        }

        // Invariant 4: Window text Jaccard token similarity >= 0.7 (when window text is present)
        if !before.window_text.trim().is_empty() || !after.window_text.trim().is_empty() {
            let sim = jaccard_token_similarity(&before.window_text, &after.window_text);
            if sim < SAME_CONTROL_MIN_JACCARD {
                return SameControlVerdict::Failed {
                    reason: format!("window text Jaccard {sim:.3} < {SAME_CONTROL_MIN_JACCARD:.2}"),
                };
            }
        }

        SameControlVerdict::Matched
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolver_numeric() {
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
        let e = ElementResolver::resolve("#1", &t).unwrap();
        assert_eq!(e.name, "OK");
    }
    #[test]
    fn bounds_helpers() {
        let e = Element {
            id: "1".into(),
            role: "button".into(),
            name: "OK".into(),
            x: 5,
            y: 5,
            width: 10,
            height: 10,
        };
        assert!(e.contains_point(6, 6));
        assert!(!e.contains_point(0, 0));
        assert_eq!(e.center(), (10, 10));
    }
    #[test]
    fn visible_and_count() {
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
        assert_eq!(t.visible_elements().len(), 1);
        assert_eq!(t.count(), 1);
    }

    #[test]
    fn element_identity_verifier_detects_match_missing_and_swap() {
        let btn_beta = Element {
            id: "1".into(),
            role: "button".into(),
            name: "Beta, Value: ready".into(),
            x: 100,
            y: 200,
            width: 80,
            height: 30,
        };
        let snap = ElementIdentityVerifier::snapshot(&btn_beta);

        // Same role + name (even if transient Value suffix changed) -> Matched
        let mut table_same = ElementTable::new();
        table_same.insert(Element {
            id: "1".into(),
            role: "Button".into(),
            name: "beta, Value: active".into(),
            x: 100,
            y: 200,
            width: 80,
            height: 30,
        });
        assert!(ElementIdentityVerifier::verify_at_point(&snap, &table_same, 120, 210).is_match());

        // Popup/button swap at same coordinates -> Swapped
        let mut table_swapped = ElementTable::new();
        table_swapped.insert(Element {
            id: "1".into(),
            role: "button".into(),
            name: "Pay +30".into(),
            x: 100,
            y: 200,
            width: 80,
            height: 30,
        });
        assert!(matches!(
            ElementIdentityVerifier::verify_at_point(&snap, &table_swapped, 120, 210),
            ClickIdentityVerdict::Swapped { .. }
        ));

        // Element disappeared -> Missing
        let table_empty = ElementTable::new();
        assert!(matches!(
            ElementIdentityVerifier::verify_at_point(&snap, &table_empty, 120, 210),
            ClickIdentityVerdict::Missing { .. }
        ));
    }

    fn base_control_snapshot() -> ControlSnapshot {
        ControlSnapshot {
            identity: ElementIdentity::from_role_name("button", "Submit Order"),
            box_rect: ControlBox::new(400, 300, 120, 40),
            row_text: "Order #1042 | 12:30:05 | Ready".into(),
            window_text: "Checkout Confirm Payment Summary Total Cart".into(),
            screen_w: 1280,
            screen_h: 720,
        }
    }

    #[test]
    fn same_control_guard_iou_pass_and_fail() {
        let before = base_control_snapshot();

        // Small 2px jitter -> IoU >> 0.6 -> Matched
        let mut jittered = base_control_snapshot();
        jittered.box_rect = ControlBox::new(402, 301, 120, 40);
        assert!(box_iou(&before.box_rect, &jittered.box_rect) >= SAME_CONTROL_MIN_IOU);
        assert_eq!(
            SameControlGuard::verify(&before, &jittered),
            SameControlVerdict::Matched
        );

        // Shifted far away -> IoU < 0.6 -> Failed
        let mut shifted = base_control_snapshot();
        shifted.box_rect = ControlBox::new(500, 300, 120, 40);
        assert!(box_iou(&before.box_rect, &shifted.box_rect) < SAME_CONTROL_MIN_IOU);
        assert!(matches!(
            SameControlGuard::verify(&before, &shifted),
            SameControlVerdict::Failed { .. }
        ));
    }

    #[test]
    fn same_control_guard_identity_mismatch_fails() {
        let before = base_control_snapshot();
        let mut swapped = base_control_snapshot();
        swapped.identity = ElementIdentity::from_role_name("button", "Cancel Order");
        assert!(matches!(
            SameControlGuard::verify(&before, &swapped),
            SameControlVerdict::Failed { .. }
        ));
    }

    #[test]
    fn same_control_guard_digit_normalized_row_pass_and_mismatch_fail() {
        let before = base_control_snapshot();

        // Digits (order id, clock) changed -> still matches after '#' normalization
        let mut clock_ticked = base_control_snapshot();
        clock_ticked.row_text = "Order #9981 | 12:31:59 | Ready".into();
        assert_eq!(
            SameControlGuard::verify(&before, &clock_ticked),
            SameControlVerdict::Matched
        );

        // Non-digit row text changed -> fails
        let mut row_changed = base_control_snapshot();
        row_changed.row_text = "Order #9981 | 12:31:59 | Cancelled".into();
        assert!(matches!(
            SameControlGuard::verify(&before, &row_changed),
            SameControlVerdict::Failed { .. }
        ));
    }

    #[test]
    fn same_control_guard_window_jaccard_drift_fails() {
        let before = base_control_snapshot();

        // Minor 1-word addition keeps Jaccard >= 0.7 -> Matched
        let mut minor_change = base_control_snapshot();
        minor_change.window_text = "Checkout Confirm Payment Summary Total Cart Now".into();
        assert!(
            jaccard_token_similarity(&before.window_text, &minor_change.window_text)
                >= SAME_CONTROL_MIN_JACCARD
        );
        assert_eq!(
            SameControlGuard::verify(&before, &minor_change),
            SameControlVerdict::Matched
        );

        // Popup/dialog replaced window text -> Jaccard < 0.7 -> Failed
        let mut drifted = base_control_snapshot();
        drifted.window_text = "System Update Restart Required Immediately".into();
        assert!(
            jaccard_token_similarity(&before.window_text, &drifted.window_text)
                < SAME_CONTROL_MIN_JACCARD
        );
        assert!(matches!(
            SameControlGuard::verify(&before, &drifted),
            SameControlVerdict::Failed { .. }
        ));
    }

    #[test]
    fn same_control_guard_window_corner_exclusion() {
        // Top-left 72x36 corner
        let mut tl = base_control_snapshot();
        tl.box_rect = ControlBox::new(10, 6, 24, 24);
        assert!(is_in_window_corner_zone(
            &tl.box_rect,
            tl.screen_w,
            tl.screen_h
        ));
        assert!(matches!(
            SameControlGuard::verify(&tl, &tl),
            SameControlVerdict::Failed { .. }
        ));

        // Top-right 72x36 corner (1280 - 72 = 1208)
        let mut tr = base_control_snapshot();
        tr.box_rect = ControlBox::new(1240, 6, 24, 24);
        assert!(is_in_window_corner_zone(
            &tr.box_rect,
            tr.screen_w,
            tr.screen_h
        ));
        assert!(matches!(
            SameControlGuard::verify(&tr, &tr),
            SameControlVerdict::Failed { .. }
        ));

        // Wide top bar control whose center is outside the 72px corner margins -> allowed
        let mut top_center = base_control_snapshot();
        top_center.box_rect = ControlBox::new(200, 6, 400, 24);
        assert!(!is_in_window_corner_zone(
            &top_center.box_rect,
            top_center.screen_w,
            top_center.screen_h
        ));
        assert_eq!(
            SameControlGuard::verify(&top_center, &top_center),
            SameControlVerdict::Matched
        );
    }
}
