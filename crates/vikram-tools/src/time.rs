//! Pure-std UTC date/time utilities and the `time.now` tool.

use async_trait::async_trait;
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};

/// Decomposed UTC calendar components.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UtcComponents {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub weekday: &'static str,
}

const WEEKDAYS: [&str; 7] = [
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
];

/// Converts Unix epoch seconds to UTC calendar components using Howard Hinnant's
/// Euclidean civil-from-days algorithm.
pub fn utc_components_from_unix_secs(unix_secs: i64) -> UtcComponents {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);

    let hour = (secs_of_day / 3_600) as u32;
    let minute = ((secs_of_day % 3_600) / 60) as u32;
    let second = (secs_of_day % 60) as u32;
    let weekday = WEEKDAYS[days.rem_euclid(7) as usize];

    // Shift epoch from 1970-01-01 to 0000-03-01.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };

    UtcComponents {
        year,
        month: m as u32,
        day: d as u32,
        hour,
        minute,
        second,
        weekday,
    }
}

fn unix_now() -> (u64, u64) {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (dur.as_secs(), dur.as_millis() as u64)
}

/// Returns current UTC date formatted as `YYYY-MM-DD`.
pub fn current_utc_date() -> String {
    let (secs, _) = unix_now();
    let c = utc_components_from_unix_secs(secs as i64);
    format!("{:04}-{:02}-{:02}", c.year, c.month, c.day)
}

/// Returns current UTC timestamp formatted as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn current_utc_iso8601() -> String {
    let (secs, _) = unix_now();
    let c = utc_components_from_unix_secs(secs as i64);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        c.year, c.month, c.day, c.hour, c.minute, c.second
    )
}

/// Reports the current UTC date, timestamp, weekday, and Unix epoch (`time.now`).
#[derive(Debug, Default, Clone, Copy)]
pub struct TimeNowTool;

#[async_trait]
impl Tool for TimeNowTool {
    fn name(&self) -> &str {
        "time.now"
    }

    fn description(&self) -> &str {
        "Report the current UTC date, ISO-8601 timestamp, weekday, and Unix seconds/milliseconds. Use when the task depends on the actual date or time, such as timestamps, schedules, or date-sensitive assumptions; it reports UTC only, so do not use it to infer the user's local timezone."
    }

    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, _input: &Value) -> Option<String> {
        None
    }

    async fn execute(&self, _input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let (unix_secs, unix_ms) = unix_now();
        let c = utc_components_from_unix_secs(unix_secs as i64);
        let out = json!({
            "utc_iso": format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                c.year, c.month, c.day, c.hour, c.minute, c.second
            ),
            "utc_date": format!("{:04}-{:02}-{:02}", c.year, c.month, c.day),
            "weekday": c.weekday,
            "unix_secs": unix_secs,
            "unix_ms": unix_ms,
        });
        Ok(ToolOutput::ok(
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::utc_components_from_unix_secs;

    #[test]
    fn epoch_and_known_dates_convert_accurately() {
        let epoch = utc_components_from_unix_secs(0);
        assert_eq!(epoch.year, 1970);
        assert_eq!(epoch.month, 1);
        assert_eq!(epoch.day, 1);
        assert_eq!(epoch.weekday, "Thursday");

        // 2024-02-29T12:34:56Z (leap day, Thursday) = 1709210096
        let leap = utc_components_from_unix_secs(1_709_210_096);
        assert_eq!(leap.year, 2024);
        assert_eq!(leap.month, 2);
        assert_eq!(leap.day, 29);
        assert_eq!(leap.hour, 12);
        assert_eq!(leap.minute, 34);
        assert_eq!(leap.second, 56);
        assert_eq!(leap.weekday, "Thursday");
    }
}
