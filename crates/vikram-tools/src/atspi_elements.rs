//! Linux AT-SPI2 accessibility-tree perception and element lookup helpers.
//!
//! Provides a bounded, read-only snapshot of visible UI elements for model
//! consumption (similar to OpenUltron's desktop UIA/Android accessibility
//! snapshots) plus pure lookup/formatting/lookup helpers that are unit-testable
//! without an accessibility bus.

use atspi::proxy::accessible::ObjectRefExt;
use atspi::proxy::component::ComponentProxy;
use atspi::{AccessibilityConnection, CoordType, ObjectRefOwned, State, StateSet};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt;
use std::time::Duration;

/// Maximum number of accessibility nodes visited per snapshot traversal.
pub const MAX_TREE_NODES: usize = 400;
/// Maximum number of numbered items returned to the model.
pub const MAX_ITEMS_CAP: usize = 120;
/// Maximum total characters in the formatted model text.
pub const MAX_TOTAL_TEXT_CHARS: usize = 9000;
/// Default maximum traversal depth beneath each application root.
pub const DEFAULT_MAX_DEPTH: usize = 15;
/// Default timeout for a complete AT-SPI snapshot query.
pub const DEFAULT_FETCH_TIMEOUT_MS: u64 = 2000;
/// Maximum age of an element snapshot before clicks using its ids are rejected.
pub const ELEMENT_SNAPSHOT_MAX_AGE_MS: u64 = 30_000;
/// Maximum characters retained for a single element name.
pub const MAX_ELEMENT_NAME_CHARS: usize = 160;

/// One numbered visible UI element from an accessibility snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElementInfo {
    /// 1-based numbered id from the last `computer.elements` output.
    pub id: u32,
    /// Accessibility role name (e.g. `push button`, `entry`, `link`).
    pub role: String,
    /// Accessible name/label.
    pub name: String,
    /// Owning application name.
    #[serde(default)]
    pub app: String,
    /// Owning application accessibility role.
    #[serde(default)]
    pub app_role: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub enabled: bool,
    pub focused: bool,
}

impl ElementInfo {
    /// Computes the screen-space center point of this element.
    pub fn center(&self) -> (i32, i32) {
        center_coords(self.x, self.y, self.w, self.h)
    }

    /// JSON form emitted in `computer.elements` output.
    pub fn to_json(&self) -> Value {
        let (cx, cy) = self.center();
        json!({
            "id": self.id,
            "role": self.role,
            "name": self.name,
            "app": self.app,
            "app_role": self.app_role,
            "x": self.x,
            "y": self.y,
            "w": self.w,
            "h": self.h,
            "center": [cx, cy],
            "enabled": self.enabled,
            "focused": self.focused,
        })
    }
}

/// Bounded accessibility snapshot returned by [`fetch_elements_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElementSnapshot {
    /// Primary active/focused application name, when determined.
    pub app: Option<String>,
    /// Applications represented by the returned elements.
    pub apps: Vec<String>,
    /// Numbered visible elements (at most [`MAX_ITEMS_CAP`]).
    pub elements: Vec<ElementInfo>,
    /// Number of accessibility tree nodes visited while collecting.
    pub total_nodes: usize,
    /// Whether node/item capping or truncation occurred.
    pub truncated: bool,
}

impl ElementSnapshot {
    /// Serializes the snapshot for tool output, including capped model text.
    pub fn to_json(&self) -> Value {
        json!({
            "app": self.app,
            "apps": self.apps,
            "elements": self.elements.iter().map(ElementInfo::to_json).collect::<Vec<_>>(),
            "count": self.elements.len(),
            "total_nodes": self.total_nodes,
            "truncated": self.truncated,
            "text": format_elements_for_model(self),
        })
    }
}

/// Snapshot plus wall-clock capture timestamp for click staleness checks.
#[derive(Debug, Clone)]
pub struct CachedElementSnapshot {
    pub snapshot: ElementSnapshot,
    pub captured_at_ms: u64,
}

/// Options controlling accessibility tree traversal.
#[derive(Debug, Clone)]
pub struct FetchOptions {
    pub max_nodes: usize,
    pub max_items: usize,
    pub max_depth: usize,
    pub timeout_ms: u64,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            max_nodes: MAX_TREE_NODES,
            max_items: MAX_ITEMS_CAP,
            max_depth: DEFAULT_MAX_DEPTH,
            timeout_ms: DEFAULT_FETCH_TIMEOUT_MS,
        }
    }
}

/// Errors produced while reading the AT-SPI accessibility tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElementError {
    BusUnavailable { detail: String },
    Timeout { timeout_ms: u64 },
    Atspi { detail: String },
}

impl fmt::Display for ElementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BusUnavailable { detail } => write!(
                f,
                "AT-SPI accessibility bus unavailable; ensure at-spi2-core is installed/running (org.a11y.Bus on the session bus): {detail}"
            ),
            Self::Timeout { timeout_ms } => {
                write!(
                    f,
                    "AT-SPI accessibility query timed out after {timeout_ms} ms"
                )
            }
            Self::Atspi { detail } => write!(f, "AT-SPI accessibility query failed: {detail}"),
        }
    }
}

impl std::error::Error for ElementError {}

/// Errors produced while resolving a cached snapshot element for a click.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElementResolveError {
    NoSnapshot,
    Stale {
        age_ms: u64,
        max_age_ms: u64,
    },
    NotFound {
        query: String,
    },
    Ambiguous {
        query: String,
        matches: Vec<ElementInfo>,
    },
}

impl fmt::Display for ElementResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSnapshot => write!(
                f,
                "no accessibility elements snapshot cached; call computer.elements first"
            ),
            Self::Stale { age_ms, max_age_ms } => write!(
                f,
                "accessibility elements snapshot is stale ({age_ms} ms old, max {max_age_ms} ms); call computer.elements again before clicking"
            ),
            Self::NotFound { query } => write!(
                f,
                "element {query} was not found in the last computer.elements snapshot; call computer.elements again to refresh ids"
            ),
            Self::Ambiguous { query, matches } => {
                write!(f, "ambiguous element label {query}: matches ")?;
                for (idx, el) in matches.iter().enumerate() {
                    if idx > 0 {
                        f.write_str("; ")?;
                    }
                    write!(f, "#{} {} \"{}\"", el.id, el.role, el.name)?;
                }
                f.write_str("; pass a specific element_id from computer.elements instead")
            }
        }
    }
}

impl std::error::Error for ElementResolveError {}

/// Result of looking up an element by accessible name.
#[derive(Debug)]
pub enum LookupOutcome<'a> {
    Found(&'a ElementInfo),
    Ambiguous(Vec<&'a ElementInfo>),
    NotFound,
}

/// Pure lookup by numbered id.
pub fn lookup_by_id(snapshot: &ElementSnapshot, id: u32) -> Option<&ElementInfo> {
    snapshot.elements.iter().find(|el| el.id == id)
}

/// Pure lookup by name: exact case-sensitive matches first, then
/// case-insensitive matches. Multiple matches at the same precedence are
/// reported as ambiguous rather than picking one silently.
pub fn lookup_by_name<'a>(snapshot: &'a ElementSnapshot, query: &str) -> LookupOutcome<'a> {
    let needle = query.trim();
    if needle.is_empty() {
        return LookupOutcome::NotFound;
    }
    let exact: Vec<&ElementInfo> = snapshot
        .elements
        .iter()
        .filter(|el| el.name.trim() == needle)
        .collect();
    match exact.len() {
        1 => return LookupOutcome::Found(exact[0]),
        n if n > 1 => return LookupOutcome::Ambiguous(exact),
        _ => {}
    }

    let needle_lower = needle.to_lowercase();
    let case_insensitive: Vec<&ElementInfo> = snapshot
        .elements
        .iter()
        .filter(|el| el.name.trim().to_lowercase() == needle_lower)
        .collect();
    match case_insensitive.len() {
        1 => LookupOutcome::Found(case_insensitive[0]),
        n if n > 1 => LookupOutcome::Ambiguous(case_insensitive),
        _ => LookupOutcome::NotFound,
    }
}

/// Parses an element id provided as either a positive integer or a string such
/// as `"3"` or `"#3"`.
pub fn parse_element_id_str(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    let without_hash = trimmed.strip_prefix('#').unwrap_or(trimmed).trim();
    let num: u32 = without_hash.parse().ok()?;
    (num > 0).then_some(num)
}

/// Resolves a click target from a cached snapshot, rejecting stale snapshots.
pub fn resolve_snapshot_element(
    cached: Option<&CachedElementSnapshot>,
    now_ms: u64,
    element_id: Option<u32>,
    name_query: Option<&str>,
) -> Result<ElementInfo, ElementResolveError> {
    let Some(cached) = cached else {
        return Err(ElementResolveError::NoSnapshot);
    };
    let age_ms = now_ms.saturating_sub(cached.captured_at_ms);
    if age_ms > ELEMENT_SNAPSHOT_MAX_AGE_MS {
        return Err(ElementResolveError::Stale {
            age_ms,
            max_age_ms: ELEMENT_SNAPSHOT_MAX_AGE_MS,
        });
    }
    if let Some(id) = element_id {
        return lookup_by_id(&cached.snapshot, id).cloned().ok_or_else(|| {
            ElementResolveError::NotFound {
                query: format!("#{id}"),
            }
        });
    }
    if let Some(query) = name_query.map(str::trim).filter(|q| !q.is_empty()) {
        return match lookup_by_name(&cached.snapshot, query) {
            LookupOutcome::Found(el) => Ok(el.clone()),
            LookupOutcome::Ambiguous(matches) => Err(ElementResolveError::Ambiguous {
                query: query.to_owned(),
                matches: matches.into_iter().cloned().collect(),
            }),
            LookupOutcome::NotFound => Err(ElementResolveError::NotFound {
                query: format!("\"{query}\""),
            }),
        };
    }
    Err(ElementResolveError::NotFound {
        query: "<none>".to_owned(),
    })
}

/// Computes the center point of a rectangle: `(x + w / 2, y + h / 2)`.
pub fn center_coords(x: i32, y: i32, w: i32, h: i32) -> (i32, i32) {
    (x.saturating_add(w / 2), y.saturating_add(h / 2))
}

/// Collapses all whitespace runs into single spaces and trims the result.
pub fn collapse_whitespace(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Truncates `raw` to at most `max_chars` Unicode scalar values, appending an
/// ellipsis when truncation occurs.
pub fn truncate_chars(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if raw.chars().count() <= max_chars {
        return raw.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out: String = raw.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// Appends an element after de-duplicating consecutive identical labels from
/// the same application (keeping the later/deeper control).
pub fn push_element_deduped(elements: &mut Vec<ElementInfo>, candidate: ElementInfo) {
    if !candidate.name.is_empty()
        && let Some(last) = elements.last_mut()
        && last.app == candidate.app
        && last.name == candidate.name
    {
        *last = candidate;
    } else {
        elements.push(candidate);
    }
}

/// Returns `true` when a role is typically clickable/interactive even without
/// an accessible name (e.g. icon buttons).
pub fn is_interactive_role(role: &str) -> bool {
    let role = role.trim().to_ascii_lowercase();
    const INTERACTIVE: &[&str] = &[
        "button",
        "push button",
        "toggle button",
        "link",
        "menu item",
        "check menu item",
        "radio menu item",
        "check box",
        "radio button",
        "tab",
        "entry",
        "text",
        "password text",
        "combo box",
        "list item",
        "tree item",
        "slider",
        "spin button",
        "switch",
        "heading",
        "tool bar",
        "page tab",
    ];
    INTERACTIVE.iter().any(|needle| role.contains(needle))
}

/// Formats one element as a compact line for model consumption.
pub fn format_element_line(el: &ElementInfo) -> String {
    let (cx, cy) = el.center();
    let mut line = format!("#{} {} \"{}\" @({}, {})", el.id, el.role, el.name, cx, cy);
    if !el.app.is_empty() {
        line.push_str(&format!(" app={}", el.app));
    }
    if !el.enabled {
        line.push_str(" disabled");
    }
    if el.focused {
        line.push_str(" focused");
    }
    line
}

/// Formats elements into bounded model text (at most `max_chars` characters).
pub fn format_elements_text(elements: &[ElementInfo], max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut truncated = false;
    for el in elements {
        let line = format_element_line(el);
        let line = truncate_chars(&line, max_chars);
        let sep = usize::from(!out.is_empty());
        let needed = sep + line.chars().count();
        if out.chars().count() + needed > max_chars {
            truncated = true;
            break;
        }
        if sep == 1 {
            out.push('\n');
        }
        out.push_str(&line);
    }
    if truncated {
        let suffix = "\n… (remaining items truncated)";
        let suffix_chars = suffix.chars().count();
        if max_chars <= suffix_chars {
            return truncate_chars(suffix.trim_start(), max_chars);
        }
        let limit = max_chars - suffix_chars;
        if out.chars().count() > limit {
            out = truncate_chars(&out, limit);
        }
        out.push_str(suffix);
    }
    out
}

/// Formats a whole snapshot into capped model text.
pub fn format_elements_for_model(snapshot: &ElementSnapshot) -> String {
    format_elements_text(&snapshot.elements, MAX_TOTAL_TEXT_CHARS)
}

/// Case-insensitive substring match used by `computer.elements` filtering.
pub fn matches_query(el: &ElementInfo, query: &str) -> bool {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    el.name.to_lowercase().contains(&q)
        || el.role.to_lowercase().contains(&q)
        || el.app.to_lowercase().contains(&q)
        || el.id.to_string() == q
        || format!("#{}", el.id) == q
}

/// Filters and caps a snapshot view for output, renumbering ids 1..N so the
/// cached snapshot stays consistent with the ids shown to the model.
pub fn prepare_snapshot_view(
    snapshot: &ElementSnapshot,
    max_items: usize,
    query: Option<&str>,
) -> ElementSnapshot {
    let cap = max_items.clamp(1, MAX_ITEMS_CAP);
    let query = query.map(str::trim).filter(|q| !q.is_empty());
    let mut elements: Vec<ElementInfo> = snapshot
        .elements
        .iter()
        .filter(|el| query.is_none_or(|q| matches_query(el, q)))
        .cloned()
        .collect();
    let mut truncated = snapshot.truncated;
    if elements.len() > cap {
        elements.truncate(cap);
        truncated = true;
    }
    for (idx, el) in elements.iter_mut().enumerate() {
        el.id = (idx + 1) as u32;
    }
    let mut apps: Vec<String> = Vec::new();
    for el in &elements {
        if !el.app.is_empty() && !apps.contains(&el.app) {
            apps.push(el.app.clone());
        }
    }
    let app = if let Some(primary) = &snapshot.app
        && apps.iter().any(|a| a == primary)
    {
        Some(primary.clone())
    } else {
        apps.first().cloned()
    };
    ElementSnapshot {
        app,
        apps,
        elements,
        total_nodes: snapshot.total_nodes,
        truncated,
    }
}

struct AppRoot {
    object: ObjectRefOwned,
    name: String,
    role: String,
    active: bool,
}

struct CollectState {
    elements: Vec<ElementInfo>,
    total_nodes: usize,
    truncated: bool,
    focused_app: Option<String>,
    visited_app_names: Vec<String>,
}

/// Fetches a bounded AT-SPI2 element snapshot, timing out gracefully.
pub async fn fetch_elements_snapshot(
    options: &FetchOptions,
) -> Result<ElementSnapshot, ElementError> {
    let timeout_ms = options.timeout_ms.max(1);
    match tokio::time::timeout(Duration::from_millis(timeout_ms), fetch_inner(options)).await {
        Ok(result) => result,
        Err(_) => Err(ElementError::Timeout { timeout_ms }),
    }
}

fn atspi_error(err: impl fmt::Display) -> ElementError {
    ElementError::Atspi {
        detail: err.to_string(),
    }
}

async fn fetch_inner(options: &FetchOptions) -> Result<ElementSnapshot, ElementError> {
    let connection =
        AccessibilityConnection::new()
            .await
            .map_err(|err| ElementError::BusUnavailable {
                detail: err.to_string(),
            })?;
    let root = connection
        .root_accessible_on_registry()
        .await
        .map_err(atspi_error)?;
    let app_refs = root.get_children().await.map_err(atspi_error)?;

    let mut roots: Vec<AppRoot> = Vec::new();
    for app_ref in app_refs {
        if app_ref.is_null() {
            continue;
        }
        let Ok(proxy) = app_ref.as_accessible_proxy(connection.connection()).await else {
            continue;
        };
        let name = collapse_whitespace(&proxy.name().await.unwrap_or_default());
        let role = match proxy.get_role().await {
            Ok(role) => role.name().to_owned(),
            Err(_) => proxy
                .get_role_name()
                .await
                .map(|r| collapse_whitespace(&r))
                .unwrap_or_else(|_| "application".to_owned()),
        };
        let state = proxy
            .get_state()
            .await
            .unwrap_or_else(|_| StateSet::empty());
        let active = state.contains(State::Active) || state.contains(State::Focused);
        roots.push(AppRoot {
            object: app_ref,
            name,
            role,
            active,
        });
    }

    if roots.is_empty() {
        return Ok(ElementSnapshot {
            app: None,
            apps: Vec::new(),
            elements: Vec::new(),
            total_nodes: 0,
            truncated: false,
        });
    }

    let active_indices: Vec<usize> = roots
        .iter()
        .enumerate()
        .filter_map(|(idx, root)| root.active.then_some(idx))
        .collect();
    let all_indices: Vec<usize> = (0..roots.len()).collect();

    let mut state = collect_roots(&connection, &roots, &active_indices, options).await;
    let used_active_subset = !active_indices.is_empty() && active_indices.len() < roots.len();
    if state.elements.is_empty() && used_active_subset {
        state = collect_roots(&connection, &roots, &all_indices, options).await;
    }
    if state.elements.is_empty()
        && !active_indices.is_empty()
        && active_indices.len() == roots.len()
    {
        // Already traversed all roots via the active set.
    }

    // Prefer the focused application when one was observed during traversal.
    if let Some(focused_app) = state.focused_app.clone() {
        let filtered: Vec<ElementInfo> = state
            .elements
            .iter()
            .filter(|el| el.app == focused_app)
            .cloned()
            .collect();
        if !filtered.is_empty() {
            state.elements = filtered;
        }
    }

    let mut apps: Vec<String> = Vec::new();
    for el in &state.elements {
        if !el.app.is_empty() && !apps.contains(&el.app) {
            apps.push(el.app.clone());
        }
    }
    if apps.is_empty() {
        for root in &roots {
            if !root.name.is_empty() && !apps.contains(&root.name) {
                apps.push(root.name.clone());
            }
        }
    }
    for (idx, el) in state.elements.iter_mut().enumerate() {
        el.id = (idx + 1) as u32;
    }
    let app = state
        .focused_app
        .filter(|name| apps.iter().any(|a| a == name))
        .or_else(|| {
            if apps.len() == 1 {
                Some(apps[0].clone())
            } else {
                apps.first().cloned()
            }
        });

    Ok(ElementSnapshot {
        app,
        apps,
        elements: state.elements,
        total_nodes: state.total_nodes,
        truncated: state.truncated,
    })
}

async fn collect_roots(
    connection: &AccessibilityConnection,
    roots: &[AppRoot],
    indices: &[usize],
    options: &FetchOptions,
) -> CollectState {
    let max_nodes = options.max_nodes.min(MAX_TREE_NODES);
    let max_items = options.max_items.clamp(1, MAX_ITEMS_CAP);
    let max_depth = options.max_depth;

    let mut state = CollectState {
        elements: Vec::new(),
        total_nodes: 0,
        truncated: false,
        focused_app: None,
        visited_app_names: Vec::new(),
    };

    'apps: for &idx in indices {
        let Some(app) = roots.get(idx) else {
            continue;
        };
        if !app.name.is_empty() && !state.visited_app_names.contains(&app.name) {
            state.visited_app_names.push(app.name.clone());
        }
        let mut stack: Vec<(ObjectRefOwned, usize)> = vec![(app.object.clone(), 0)];
        while let Some((obj_ref, depth)) = stack.pop() {
            if state.total_nodes >= max_nodes {
                state.truncated = true;
                break 'apps;
            }
            if obj_ref.is_null() {
                continue;
            }
            state.total_nodes += 1;
            let Ok(proxy) = obj_ref.as_accessible_proxy(connection.connection()).await else {
                continue;
            };

            if depth < max_depth {
                if let Ok(children) = proxy.get_children().await {
                    for child in children.into_iter().rev() {
                        if !child.is_null() {
                            stack.push((child, depth + 1));
                        }
                    }
                }
            }

            let state_set = proxy.get_state().await;
            let (states, state_known) = match state_set {
                Ok(states) => (states, true),
                Err(_) => (StateSet::empty(), false),
            };
            if state_known && states.contains(State::Defunct) {
                continue;
            }
            let focused = state_known && states.contains(State::Focused);
            if focused && state.focused_app.is_none() {
                state.focused_app = Some(app.name.clone());
            }

            let raw_name = proxy.name().await.unwrap_or_default();
            let name = truncate_chars(&collapse_whitespace(&raw_name), MAX_ELEMENT_NAME_CHARS);
            let role = match proxy.get_role().await {
                Ok(role) => role.name().to_owned(),
                Err(_) => proxy
                    .get_role_name()
                    .await
                    .map(|r| collapse_whitespace(&r).to_ascii_lowercase())
                    .unwrap_or_else(|_| "unknown".to_owned()),
            };
            let interactive = is_interactive_role(&role);
            if name.is_empty() && !focused && !interactive {
                continue;
            }
            if state_known && !states.contains(State::Showing) && !states.contains(State::Visible) {
                continue;
            }

            let destination = proxy.inner().destination().clone();
            let path = proxy.inner().path().clone();
            let Ok(component) = ComponentProxy::builder(connection.connection())
                .destination(destination)
                .and_then(|builder| builder.path(path))
                .map(|builder| builder.build())
            else {
                continue;
            };
            let Ok(component) = component.await else {
                continue;
            };
            let Ok((x, y, w, h)) = component.get_extents(CoordType::Screen).await else {
                continue;
            };
            if w <= 0 || h <= 0 {
                continue;
            }

            let enabled = !state_known || states.contains(State::Enabled);
            let candidate = ElementInfo {
                id: 0,
                role,
                name,
                app: app.name.clone(),
                app_role: app.role.clone(),
                x,
                y,
                w,
                h,
                enabled,
                focused,
            };
            let would_dedupe = !candidate.name.is_empty()
                && state
                    .elements
                    .last()
                    .is_some_and(|last| last.app == candidate.app && last.name == candidate.name);
            if !would_dedupe && state.elements.len() >= max_items {
                state.truncated = true;
                break 'apps;
            }
            push_element_deduped(&mut state.elements, candidate);
        }
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_element(
        id: u32,
        role: &str,
        name: &str,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> ElementInfo {
        ElementInfo {
            id,
            role: role.to_owned(),
            name: name.to_owned(),
            app: "Firefox".to_owned(),
            app_role: "application".to_owned(),
            x,
            y,
            w,
            h,
            enabled: true,
            focused: false,
        }
    }

    fn sample_snapshot() -> ElementSnapshot {
        ElementSnapshot {
            app: Some("Firefox".to_owned()),
            apps: vec!["Firefox".to_owned()],
            elements: vec![
                sample_element(1, "push button", "Save", 10, 20, 100, 40),
                sample_element(2, "link", "Documentation", 200, 300, 80, 20),
                sample_element(3, "push button", "Cancel", 150, 20, 100, 40),
            ],
            total_nodes: 12,
            truncated: false,
        }
    }

    #[test]
    fn element_center_coordinates_use_half_rectangle() {
        assert_eq!(center_coords(10, 20, 100, 40), (60, 40));
        assert_eq!(center_coords(0, 0, 1, 1), (0, 0));
        assert_eq!(center_coords(-10, -20, 11, 21), (-5, -10));
        let el = sample_element(1, "push button", "Save", 10, 20, 100, 40);
        assert_eq!(el.center(), (60, 40));
    }

    #[test]
    fn element_json_includes_center_and_metadata() {
        let json = sample_element(4, "push button", "OK", 10, 20, 100, 40).to_json();
        assert_eq!(json["id"], 4);
        assert_eq!(json["role"], "push button");
        assert_eq!(json["name"], "OK");
        assert_eq!(json["center"], json!([60, 40]));
        assert_eq!(json["enabled"], true);
        assert_eq!(json["focused"], false);
    }

    #[test]
    fn lookup_by_id_and_name_prefers_exact_then_case_insensitive() {
        let mut snap = sample_snapshot();
        snap.elements
            .push(sample_element(4, "push button", "save", 0, 0, 10, 10));
        assert_eq!(lookup_by_id(&snap, 2).unwrap().name, "Documentation");

        let mut snap = sample_snapshot();
        snap.elements
            .push(sample_element(4, "push button", "save", 0, 0, 10, 10));
        match lookup_by_name(&snap, "Save") {
            LookupOutcome::Found(el) => assert_eq!(el.id, 1),
            other => panic!("expected exact match, got {other:?}"),
        }
        match lookup_by_name(&snap, "SAVE") {
            // exact case-insensitive matches both "Save" and "save"
            LookupOutcome::Ambiguous(matches) => assert_eq!(matches.len(), 2),
            other => panic!("expected ambiguous case-insensitive match, got {other:?}"),
        }

        let mut unique = sample_snapshot();
        unique
            .elements
            .push(sample_element(4, "push button", "save", 0, 0, 10, 10));
        unique.elements.retain(|el| el.name != "Save");
        match lookup_by_name(&unique, "SAVE") {
            LookupOutcome::Found(el) => assert_eq!(el.name, "save"),
            other => panic!("expected case-insensitive match, got {other:?}"),
        }
        assert!(matches!(
            lookup_by_name(&snap, "Missing"),
            LookupOutcome::NotFound
        ));
    }

    #[test]
    fn ambiguous_exact_lookup_is_reported() {
        let mut snap = sample_snapshot();
        snap.elements
            .push(sample_element(4, "link", "Save", 0, 0, 10, 10));
        match lookup_by_name(&snap, "Save") {
            LookupOutcome::Ambiguous(matches) => {
                assert_eq!(matches.len(), 2);
                assert_eq!(matches[0].id, 1);
                assert_eq!(matches[1].id, 4);
            }
            other => panic!("expected ambiguous, got {other:?}"),
        }
    }

    #[test]
    fn parse_element_id_accepts_numbers_and_hash_strings() {
        assert_eq!(parse_element_id_str("12"), Some(12));
        assert_eq!(parse_element_id_str(" #7 "), Some(7));
        assert_eq!(parse_element_id_str("0"), None);
        assert_eq!(parse_element_id_str("#-2"), None);
        assert_eq!(parse_element_id_str("abc"), None);
        assert_eq!(parse_element_id_str(""), None);
    }

    #[test]
    fn dedupe_adjacent_same_labels_keeps_later_control() {
        let mut elements = Vec::new();
        push_element_deduped(
            &mut elements,
            sample_element(0, "list item", "Results", 0, 0, 100, 20),
        );
        let mut link = sample_element(0, "link", "Results", 5, 5, 50, 20);
        link.focused = true;
        push_element_deduped(&mut elements, link);
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0].role, "link");
        assert!(elements[0].focused);

        // Empty names are never collapsed.
        push_element_deduped(&mut elements, sample_element(0, "button", "", 0, 0, 10, 10));
        push_element_deduped(
            &mut elements,
            sample_element(0, "button", "", 20, 0, 10, 10),
        );
        assert_eq!(elements.len(), 3);
    }

    #[test]
    fn formatting_caps_total_text_and_marks_truncation() {
        let mut elements = Vec::new();
        for i in 1..=5 {
            elements.push(sample_element(
                i,
                "push button",
                &format!("Button number {i}"),
                0,
                i as i32 * 10,
                100,
                20,
            ));
        }
        let full = format_elements_text(&elements, MAX_TOTAL_TEXT_CHARS);
        assert!(full.contains("#1 push button \"Button number 1\""));
        assert!(full.contains("@(50, 20)"));

        let tiny = format_elements_text(&elements, 70);
        assert!(tiny.chars().count() <= 70, "len={}", tiny.chars().count());
        assert!(tiny.contains("truncated"));
    }

    #[test]
    fn snapshot_prepare_filters_caps_and_renumbers() {
        let snap = sample_snapshot();
        let filtered = prepare_snapshot_view(&snap, 10, Some("button"));
        assert_eq!(filtered.elements.len(), 2);
        assert_eq!(filtered.elements[0].id, 1);
        assert_eq!(filtered.elements[1].id, 2);
        assert_eq!(filtered.elements[0].name, "Save");
        assert_eq!(filtered.elements[1].name, "Cancel");

        let capped = prepare_snapshot_view(&snap, 2, None);
        assert_eq!(capped.elements.len(), 2);
        assert!(capped.truncated);
        assert_eq!(capped.elements[0].id, 1);
        assert_eq!(capped.elements[1].id, 2);
    }

    #[test]
    fn resolve_snapshot_element_handles_ids_names_and_staleness() {
        let snapshot = sample_snapshot();
        let cached = CachedElementSnapshot {
            snapshot: snapshot.clone(),
            captured_at_ms: 1_000,
        };
        let by_id = resolve_snapshot_element(Some(&cached), 2_000, Some(2), None).unwrap();
        assert_eq!(by_id.name, "Documentation");
        let by_name = resolve_snapshot_element(Some(&cached), 2_000, None, Some("save")).unwrap();
        assert_eq!(by_name.id, 1);

        let stale = resolve_snapshot_element(
            Some(&cached),
            1_000 + ELEMENT_SNAPSHOT_MAX_AGE_MS + 1,
            Some(1),
            None,
        )
        .unwrap_err();
        assert!(matches!(stale, ElementResolveError::Stale { .. }));
        assert!(stale.to_string().contains("computer.elements"));

        // Boundary: exactly max age is still accepted.
        assert!(
            resolve_snapshot_element(
                Some(&cached),
                1_000 + ELEMENT_SNAPSHOT_MAX_AGE_MS,
                Some(1),
                None
            )
            .is_ok()
        );

        assert!(matches!(
            resolve_snapshot_element(None, 2_000, Some(1), None),
            Err(ElementResolveError::NoSnapshot)
        ));
        assert!(matches!(
            resolve_snapshot_element(Some(&cached), 2_000, Some(99), None),
            Err(ElementResolveError::NotFound { .. })
        ));
    }

    #[test]
    fn interactive_roles_are_recognized() {
        assert!(is_interactive_role("push button"));
        assert!(is_interactive_role("link"));
        assert!(is_interactive_role("entry"));
        assert!(!is_interactive_role("filler"));
        assert!(!is_interactive_role("panel"));
    }

    #[test]
    fn fetch_options_defaults_match_bounds() {
        let opts = FetchOptions::default();
        assert_eq!(opts.max_nodes, 400);
        assert_eq!(opts.max_items, 120);
        assert_eq!(opts.max_depth, 15);
        assert_eq!(opts.timeout_ms, 2000);
        assert_eq!(MAX_TOTAL_TEXT_CHARS, 9000);
    }

    #[tokio::test]
    #[ignore = "requires a live AT-SPI2 accessibility bus and running desktop applications"]
    async fn live_atspi_fetch_snapshot_smoke() {
        match fetch_elements_snapshot(&FetchOptions::default()).await {
            Ok(snapshot) => {
                assert!(snapshot.elements.len() <= MAX_ITEMS_CAP);
                assert!(snapshot.total_nodes <= MAX_TREE_NODES);
                assert!(
                    format_elements_for_model(&snapshot).chars().count() <= MAX_TOTAL_TEXT_CHARS
                );
            }
            Err(ElementError::BusUnavailable { detail }) => {
                eprintln!("skipping live AT-SPI smoke: bus unavailable ({detail})");
            }
            Err(other) => panic!("unexpected AT-SPI error: {other}"),
        }
    }
}
