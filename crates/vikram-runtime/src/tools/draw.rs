use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use vikram_contracts::{ActionKind, PermissionRequest, SideEffect, Trust, VikramError};

use crate::tools::*;

const MIN_POINTS: usize = 2;
const MAX_POINTS: usize = 64;
const MAX_COORD: f64 = 10_000.0;
const MAX_LABEL_CHARS: usize = 80;

/// How long a `wait_for_click` draw holds the turn for the user's click.
const WAIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Poll cadence for the click response file while waiting.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The click-wait queue under `$VIKRAM_HOME/companion/`: this tool writes the request, the
/// companion controller (same process only) writes the response. The file names are the whole
/// protocol; `vikram-cli`'s companion controller reads and writes the same two names.
const REQUEST_FILE: &str = "draw-request.json";
const RESPONSE_FILE: &str = "draw-response.json";

/// `draw` — instruction marks on the user's screen. The surface renders the marks from the
/// call's arguments. With `wait_for_click` the call blocks (tools run on `spawn_blocking`, so
/// the runtime's async threads are not held) polling the response file in
/// `$VIKRAM_HOME/companion/`; the companion controller thread answers it from the overlay's
/// click. There is no channel in `ToolContext` for this — only the cancel token — so the file
/// queue is the seam. Without a companion controller listening in this process the wait
/// always times out: a plain TUI run has no one to answer.
pub(crate) struct Draw;

impl Tool for Draw {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "draw".into(),
            description: "Draw instruction marks on the user's screen. `points` is an ordered \
                          polyline of [x, y] pairs in global logical screen pixels, and the \
                          marks appear on the user's overlay exactly at those pixels, joined \
                          in the order given — use it to point at a button, field or region \
                          while walking the user through a task. An optional `label` (at most \
                          80 characters) is shown beside the marks. You cannot see your own \
                          marks: they are for the user, and by default nothing about them \
                          comes back to you, so never rely on a later screenshot or reply to \
                          confirm them. Set `wait_for_click: true` only when this step needs \
                          the user to click near the marks before you continue: the call then \
                          waits up to 30 seconds for a click on the companion overlay near \
                          the marks and returns the clicked point in global logical pixels, \
                          or a timeout message if nobody clicked. Waiting only works while a \
                          companion controller is listening in this process (`vikram \
                          companion`); without one it always times out after 30 seconds."
                .into(),
            schema: json!({
                "type": "object",
                "properties": {
                    "points": {
                        "type": "array",
                        "description": "ordered [x, y] pairs in global logical screen pixels, 2 to 64 points",
                        "items": {
                            "type": "array",
                            "description": "one [x, y] point in global logical screen pixels",
                            "items": {"type": "number", "description": "one coordinate; finite, at most 10000 in magnitude"},
                            "minItems": 2,
                            "maxItems": 2
                        },
                        "minItems": 2,
                        "maxItems": 64
                    },
                    "label": {
                        "type": "string",
                        "description": "short text shown beside the marks (at most 80 characters)",
                        "maxLength": 80
                    },
                    "wait_for_click": {
                        "type": "boolean",
                        "description": "when true, wait up to 30 seconds for the user to click near the marks and return the clicked point; set only when this step needs that click"
                    }
                },
                "required": ["points"],
                "additionalProperties": false
            }),
        }
    }

    fn permission(&self, args: &Value) -> Result<PermissionRequest, VikramError> {
        // Like `tools.search`, the shape is readable without parsing the points: gating must
        // not fail on the malformed calls `run` exists to refuse with a correctable error.
        let count = args
            .get("points")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        Ok(PermissionRequest::new(
            ActionKind::Read,
            "draw",
            format!("{count} points"),
            SideEffect::None,
            Trust::Model,
        ))
    }

    fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, VikramError> {
        let points = validate_points(args)?;
        let label = validate_label(args)?;
        if !validate_wait(args)? {
            return Ok(ToolOutput {
                content: format!("drew {} points", points.len()),
                ok: true,
            });
        }
        let dir = queue_dir();
        let id = new_request_id();
        if let Err(error) = write_draw_request(
            &dir,
            &id,
            &points,
            label.as_deref(),
            deadline_ms(WAIT_TIMEOUT),
        ) {
            return Ok(ToolOutput {
                content: format!(
                    "drew {} points; could not wait for a click ({error}); no click was received",
                    points.len()
                ),
                ok: true,
            });
        }
        let clicked = await_click(&dir, &id, WAIT_TIMEOUT, POLL_INTERVAL, ctx.cancel.as_ref());
        Ok(ToolOutput {
            content: format!(
                "drew {} points; {}",
                points.len(),
                click_result_text(clicked)
            ),
            ok: true,
        })
    }
}

fn validate_points(args: &Value) -> Result<Vec<(f64, f64)>, VikramError> {
    let raw = arg_array(args, "points")?;
    if !(MIN_POINTS..=MAX_POINTS).contains(&raw.len()) {
        return Err(VikramError::ToolInput(format!(
            "argument `points` holds {} points; send between {MIN_POINTS} and {MAX_POINTS} \
             ordered [x, y] pairs in global logical screen pixels",
            raw.len()
        )));
    }
    let mut points = Vec::with_capacity(raw.len());
    for (index, point) in raw.iter().enumerate() {
        let Some(pair) = point.as_array() else {
            return Err(VikramError::ToolInput(format!(
                "point {index}: must be an [x, y] pair of numbers, not {}",
                json_kind(point)
            )));
        };
        if pair.len() != 2 {
            return Err(VikramError::ToolInput(format!(
                "point {index}: must hold exactly two coordinates as an [x, y] pair, not {} \
                 values",
                pair.len()
            )));
        }
        let x = coord_value(index, "x", &pair[0])?;
        let y = coord_value(index, "y", &pair[1])?;
        points.push((x, y));
    }
    Ok(points)
}

fn coord_value(index: usize, axis: &str, value: &Value) -> Result<f64, VikramError> {
    let coord = value.as_f64().ok_or_else(|| {
        VikramError::ToolInput(format!(
            "point {index}: {axis} coordinate must be a number, not {}",
            json_kind(value)
        ))
    })?;
    bounded_coord(index, axis, coord)
}

fn bounded_coord(index: usize, axis: &str, coord: f64) -> Result<f64, VikramError> {
    if !coord.is_finite() {
        return Err(VikramError::ToolInput(format!(
            "point {index}: {axis} coordinate must be a finite number, not {coord}"
        )));
    }
    if coord.abs() > MAX_COORD {
        return Err(VikramError::ToolInput(format!(
            "point {index}: {axis} coordinate {coord} is out of bounds; coordinates are \
             global logical screen pixels with magnitude at most 10000"
        )));
    }
    Ok(coord)
}

fn validate_label(args: &Value) -> Result<Option<String>, VikramError> {
    match args.get("label") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let chars = text.chars().count();
            if chars > MAX_LABEL_CHARS {
                Err(VikramError::ToolInput(format!(
                    "argument `label` holds {chars} characters; the limit is \
                     {MAX_LABEL_CHARS} — shorten it to a few words"
                )))
            } else {
                Ok(Some(text.clone()))
            }
        }
        Some(other) => Err(VikramError::ToolInput(format!(
            "argument `label` must be a string, not {}",
            json_kind(other)
        ))),
    }
}

fn validate_wait(args: &Value) -> Result<bool, VikramError> {
    match args.get("wait_for_click") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(wait)) => Ok(*wait),
        Some(other) => Err(VikramError::ToolInput(format!(
            "argument `wait_for_click` must be a boolean, not {}",
            json_kind(other)
        ))),
    }
}

/// What a finished wait reports: the clicked global point, or the timeout. A timeout is a
/// successful return, not an error — the user may simply not have clicked.
fn click_result_text(clicked: Option<(f64, f64)>) -> String {
    match clicked {
        Some((x, y)) => {
            format!("the user clicked at ({x:.0}, {y:.0}) in global logical screen pixels")
        }
        None => "no click arrived within 30 seconds (timed out, or no companion controller \
                 is listening)"
            .into(),
    }
}

/// Whether a response file answers the request now waiting. Ids are per-request, so a stale
/// response left by a crashed run can never satisfy a later wait.
fn draw_response_matches(request_id: &str, response_id: &str) -> bool {
    !request_id.is_empty() && request_id == response_id
}

/// The clicked point in a response file's text, when it answers `request_id`: matching id and
/// finite numeric coordinates, else `None` (the poll simply keeps waiting).
fn parse_click_response(text: &str, request_id: &str) -> Option<(f64, f64)> {
    let value: Value = serde_json::from_str(text).ok()?;
    let id = value.get("id")?.as_str()?;
    if !draw_response_matches(request_id, id) {
        return None;
    }
    let x = value.get("x")?.as_f64()?;
    let y = value.get("y")?.as_f64()?;
    (x.is_finite() && y.is_finite()).then_some((x, y))
}

fn queue_dir() -> PathBuf {
    crate::config::vikram_home().join("companion")
}

fn new_request_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("draw-{}-{nanos}", std::process::id())
}

fn deadline_ms(timeout: Duration) -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .saturating_add(timeout)
        .as_millis() as u64
}

/// Write the wait request for the companion controller: temp file, then rename, so a reader
/// never sees a half-written request. This overwrites any stale request from a crashed run.
fn write_draw_request(
    dir: &Path,
    id: &str,
    points: &[(f64, f64)],
    label: Option<&str>,
    deadline_ms: u64,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let body = json!({
        "id": id,
        "points": points.iter().map(|(x, y)| json!([x, y])).collect::<Vec<_>>(),
        "label": label,
        "deadline_ms": deadline_ms,
    });
    let text = serde_json::to_string(&body).map_err(std::io::Error::other)?;
    let tmp = dir.join(format!("{REQUEST_FILE}.tmp.{id}"));
    std::fs::write(&tmp, format!("{text}\n"))?;
    std::fs::rename(&tmp, dir.join(REQUEST_FILE))
}

/// Poll the response file until a matching answer lands, the deadline passes, or the turn is
/// cancelled. A response written before the first poll still counts — the click cannot
/// precede the request on a real run, but a pre-written matching file is how this is tested.
fn await_click(
    dir: &Path,
    request_id: &str,
    timeout: Duration,
    poll: Duration,
    cancel: Option<&vikram_contracts::CancellationToken>,
) -> Option<(f64, f64)> {
    let started = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(dir.join(RESPONSE_FILE))
            && let Some(clicked) = parse_click_response(&text, request_id)
        {
            return Some(clicked);
        }
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            return None;
        }
        if cancel.is_some_and(|token| token.is_cancelled()) {
            return None;
        }
        std::thread::sleep(poll.min(timeout - elapsed));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ToolFamily, family_of, gate_for};

    fn run(args: Value) -> Result<ToolOutput, VikramError> {
        let ctx = ToolContext::default();
        Draw.run(&args, &ctx)
    }

    fn assert_tool_input(args: Value, needle: &str) {
        let err = run(args).expect_err("malformed draw call must be refused");
        assert!(
            matches!(err, VikramError::ToolInput(_)),
            "a malformed call is the model's mistake to correct, not a system error: {err:?}"
        );
        assert!(
            err.to_string().contains(needle),
            "error should name {needle:?}: {err}"
        );
    }

    #[test]
    fn draw_is_registered_with_its_contract_in_the_catalogue() {
        let registry = ToolRegistry::with_builtins_ignoring_home();
        let tool = registry.get("draw").expect("draw is registered");
        let spec = tool.spec();

        assert_eq!(spec.name, "draw");
        assert_eq!(spec.schema["required"], json!(["points"]));
        assert_eq!(spec.schema["properties"]["points"]["type"], "array");
        assert_eq!(spec.schema["properties"]["points"]["minItems"], 2);
        assert_eq!(spec.schema["properties"]["points"]["maxItems"], 64);
        assert_eq!(spec.schema["properties"]["label"]["type"], "string");
        assert_eq!(spec.schema["properties"]["label"]["maxLength"], 80);
        assert_eq!(
            spec.schema["properties"]["wait_for_click"]["type"], "boolean",
            "the walkthrough wait is opt-in per call"
        );
        assert!(
            !spec.schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|required| required == "wait_for_click"),
            "waiting stays optional: the bare draw call must not block"
        );
        let description = spec.description.to_lowercase();
        assert!(
            description.contains("global logical"),
            "the description says which pixels: {}",
            spec.description
        );
        assert!(
            description.contains("cannot see your own marks"),
            "the description warns the marks are not visible to the model: {}",
            spec.description
        );
        assert!(
            description.contains("wait_for_click"),
            "the description names the opt-in walkthrough wait: {}",
            spec.description
        );
        assert!(
            description.contains("30 seconds"),
            "the description states how long a wait can hold the turn: {}",
            spec.description
        );
    }

    #[test]
    fn draw_declares_a_read_permission_with_no_side_effect() {
        let permission = Draw
            .permission(&json!({"points": [[10, 20], [30, 40]]}))
            .unwrap();
        assert_eq!(permission.action, ActionKind::Read);
        assert_eq!(permission.verb, "draw");
        assert_eq!(permission.side_effect, SideEffect::None);
        assert_eq!(permission.originating_trust, Trust::Model);
        // Lenient on shape, like `tools.search`: the registry-wide permission-shape test
        // probes every tool with a generic sample, and gating never needs the points parsed.
        assert!(Draw.permission(&json!({})).is_ok());
    }

    #[test]
    fn draw_is_classified_as_a_read_only_desktop_tool() {
        assert_eq!(family_of("draw"), Some(ToolFamily::Desktop));
        assert_eq!(
            gate_for("draw"),
            Some(ToolGate {
                action: ActionKind::Read,
                destructive: false,
                interactive: false,
            })
        );
    }

    #[test]
    fn valid_points_draw_and_summarise() {
        let out = run(json!({
            "points": [[0, 0], [100, 0], [100, 50], [50, 80], [0, 50]]
        }))
        .unwrap();
        assert!(out.ok, "{}", out.content);
        assert_eq!(out.content, "drew 5 points");

        let out = run(json!({
            "points": [[10, 10], [20, 20]],
            "label": "click here"
        }))
        .unwrap();
        assert!(out.ok, "{}", out.content);
        assert_eq!(out.content, "drew 2 points");

        let sixty_four = (0..64)
            .map(|index| json!([index, index]))
            .collect::<Vec<_>>();
        let out = run(json!({"points": sixty_four})).unwrap();
        assert!(out.ok, "{}", out.content);
        assert_eq!(out.content, "drew 64 points");

        // The bounds themselves, negatives and fractional logical pixels included.
        let out = run(json!({"points": [[-10000, -10000], [10000, 0.5], [0.25, 10000]]})).unwrap();
        assert!(out.ok, "{}", out.content);
    }

    #[test]
    fn draw_rejects_too_few_and_too_many_points() {
        assert_tool_input(json!({"points": []}), "points");
        assert_tool_input(json!({"points": [[0, 0]]}), "points");
        let sixty_five = (0..65)
            .map(|index| json!([index, index]))
            .collect::<Vec<_>>();
        assert_tool_input(json!({"points": sixty_five}), "64");
    }

    #[test]
    fn draw_rejects_out_of_bounds_and_non_finite_coordinates() {
        assert_tool_input(json!({"points": [[0, 0], [10001, 0]]}), "10000");
        assert_tool_input(json!({"points": [[0, 0], [0, -10000.5]]}), "10000");
        assert_tool_input(json!({"points": [[0, 0], [1_000_000_000, 0]]}), "10000");
    }

    #[test]
    fn bounded_coord_refuses_non_finite_values() {
        // JSON cannot carry NaN or infinity, so the finiteness check is exercised directly.
        for coord in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = bounded_coord(0, "x", coord).expect_err("non-finite must be refused");
            assert!(
                matches!(err, VikramError::ToolInput(_)),
                "non-finite is the model's mistake: {err:?}"
            );
            assert!(err.to_string().contains("finite"), "{err}");
        }
        assert_eq!(bounded_coord(0, "y", -10000.0).unwrap(), -10000.0);
        assert_eq!(bounded_coord(0, "y", 0.5).unwrap(), 0.5);
    }

    #[test]
    fn draw_rejects_malformed_point_shapes() {
        for args in [
            json!({}),
            json!({"points": "0,0 10,10"}),
            json!({"points": {"x": 0, "y": 0}}),
            json!({"points": null}),
            json!({"points": [[0, 0], {"x": 1, "y": 2}]}),
            json!({"points": [[0, 0], [1]]}),
            json!({"points": [[0, 0], [1, 2, 3]]}),
            json!({"points": [[0, 0], 5]}),
            json!({"points": [[0, 0], "1,2"]}),
            json!({"points": [[0, 0], ["10", 2]]}),
            json!({"points": [[0, 0], [true, 2]]}),
            json!({"points": [[0, 0], [null, 2]]}),
            json!({"points": [[0, 0], [[1], 2]]}),
        ] {
            let err = Draw
                .run(&args, &ToolContext::default())
                .expect_err("malformed shape");
            assert!(
                matches!(err, VikramError::ToolInput(_)),
                "{args}: expected a tool-input error, got {err:?}"
            );
        }
        assert_tool_input(json!({"points": [[0, 0], [1]]}), "[x, y]");
        assert_tool_input(json!({"points": [[0, 0], ["10", 2]]}), "x");
    }

    #[test]
    fn click_result_text_names_the_point_or_the_timeout() {
        let clicked = click_result_text(Some((640.0, 480.0)));
        assert!(clicked.contains("640"), "the clicked x is named: {clicked}");
        assert!(clicked.contains("480"), "the clicked y is named: {clicked}");
        assert!(
            clicked.contains("clicked"),
            "it says a click arrived: {clicked}"
        );
        let timed_out = click_result_text(None);
        assert!(
            timed_out.contains("30 seconds"),
            "the timeout says how long it waited: {timed_out}"
        );
        assert!(
            !timed_out.contains("clicked at"),
            "a timeout must not invent a point: {timed_out}"
        );
    }

    #[test]
    fn a_click_response_matches_only_the_request_it_answers() {
        assert!(draw_response_matches("draw-1-2", "draw-1-2"));
        assert!(
            !draw_response_matches("draw-1-2", "draw-1-3"),
            "another request's answer"
        );
        assert!(
            !draw_response_matches("draw-1-2", ""),
            "an answer with no id"
        );
        assert_eq!(
            parse_click_response(r#"{"id":"draw-1-2","x":640.0,"y":480.5}"#, "draw-1-2"),
            Some((640.0, 480.5))
        );
        for (text, why) in [
            (
                r#"{"id":"draw-9-9","x":640.0,"y":480.0}"#,
                "a stale id from a crashed run",
            ),
            (r#"{"x":640.0,"y":480.0}"#, "no id at all"),
            (
                r#"{"id":"draw-1-2","x":"640","y":480.0}"#,
                "a string coordinate",
            ),
            (r#"{"id":"draw-1-2","x":640.0}"#, "a missing coordinate"),
            ("not json", "unreadable"),
            ("", "empty"),
        ] {
            assert_eq!(
                parse_click_response(text, "draw-1-2"),
                None,
                "{why}: {text}"
            );
        }
    }

    #[test]
    fn wait_for_click_defaults_off_and_refuses_non_booleans() {
        let points = json!([[0, 0], [10, 10]]);
        // Absent and explicit-false both keep the immediate return (false is exercised through
        // validation only here: a true call would wait, so it is never run end to end in a test).
        let out = run(json!({"points": points.clone(), "wait_for_click": false})).unwrap();
        assert_eq!(out.content, "drew 2 points");
        assert!(!validate_wait(&json!({})).unwrap());
        assert!(!validate_wait(&json!({"wait_for_click": null})).unwrap());
        assert!(validate_wait(&json!({"wait_for_click": true})).unwrap());
        for bad in [
            json!({"points": points.clone(), "wait_for_click": "yes"}),
            json!({"points": points.clone(), "wait_for_click": 1}),
            json!({"points": points, "wait_for_click": []}),
        ] {
            assert_tool_input(bad, "wait_for_click");
        }
    }

    /// A unique temp directory for the file queue, removed when the test ends.
    struct QueueDir(std::path::PathBuf);

    impl QueueDir {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "vikram-draw-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("a temp dir");
            Self(dir)
        }
    }

    impl Drop for QueueDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_draw_request_is_written_for_the_controller_to_answer() {
        let dir = QueueDir::new();
        write_draw_request(
            &dir.0,
            "draw-7-42",
            &[(640.0, 480.0), (700.0, 480.0)],
            Some("click here"),
            1_700_000_000_000,
        )
        .unwrap();
        let text = std::fs::read_to_string(dir.0.join(super::REQUEST_FILE)).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["id"], "draw-7-42");
        assert_eq!(value["points"], json!([[640.0, 480.0], [700.0, 480.0]]));
        assert_eq!(value["label"], "click here");
        assert_eq!(value["deadline_ms"], 1_700_000_000_000u64);
        assert!(
            !dir.0.join("draw-request.json.tmp.draw-7-42").exists(),
            "the temp file was renamed into place, not left behind"
        );
    }

    #[test]
    fn awaiting_a_click_reads_a_matching_response_already_on_disk() {
        let dir = QueueDir::new();
        std::fs::write(
            dir.0.join(super::RESPONSE_FILE),
            r#"{"id":"draw-7-42","x":640.0,"y":480.0}"#,
        )
        .unwrap();
        let clicked = await_click(
            &dir.0,
            "draw-7-42",
            std::time::Duration::from_secs(2),
            std::time::Duration::from_millis(5),
            None,
        );
        assert_eq!(clicked, Some((640.0, 480.0)));
    }

    #[test]
    fn awaiting_a_click_ignores_a_stale_response_until_the_timeout() {
        let dir = QueueDir::new();
        std::fs::write(
            dir.0.join(super::RESPONSE_FILE),
            r#"{"id":"draw-stale","x":1.0,"y":2.0}"#,
        )
        .unwrap();
        let started = std::time::Instant::now();
        let clicked = await_click(
            &dir.0,
            "draw-7-42",
            std::time::Duration::from_millis(120),
            std::time::Duration::from_millis(5),
            None,
        );
        assert_eq!(
            clicked, None,
            "a crashed run's answer must not satisfy a later wait"
        );
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(120),
            "it waited for its own answer rather than leaving early"
        );
    }

    #[test]
    fn draw_rejects_an_overlong_or_non_string_label() {
        let points = json!([[0, 0], [10, 10]]);
        let eighty = "é".repeat(80);
        assert!(
            run(json!({"points": points.clone(), "label": eighty}))
                .unwrap()
                .ok,
            "80 characters is the limit and must pass"
        );
        assert_tool_input(
            json!({"points": points.clone(), "label": "x".repeat(81)}),
            "80",
        );
        // Counted in characters, not bytes: 81 two-byte characters is over the limit.
        assert_tool_input(json!({"points": points, "label": "é".repeat(81)}), "80");
        assert_tool_input(json!({"points": [[0, 0], [10, 10]], "label": 42}), "label");
    }
}
