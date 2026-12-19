//! The daemon's local notification log, newest first, for the inbox view.

use std::path::Path;

use serde::Serialize;
use vikram_daemon::notify;

const MAX_NOTICES: usize = 500;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NoticeRow {
    pub stamp: String,
    pub name: String,
    pub status: String,
    pub summary: String,
}

/// Parse one log line: `"{stamp}  {name}  {status}  {summary}"`.
/// A malformed line is kept verbatim in `summary` rather than dropped.
pub fn parse_notice(line: &str) -> Option<NoticeRow> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.trim().is_empty() {
        return None;
    }
    let mut parts = line.splitn(4, "  ");
    let stamp = parts.next().unwrap_or_default();
    let name = parts.next();
    let status = parts.next();
    let summary = parts.next();
    match (name, status, summary) {
        (Some(name), Some(status), Some(summary)) if !stamp.trim().is_empty() => Some(NoticeRow {
            stamp: stamp.trim().to_string(),
            name: name.trim().to_string(),
            status: status.trim().to_string(),
            summary: summary.trim().to_string(),
        }),
        _ => Some(NoticeRow {
            stamp: String::new(),
            name: String::new(),
            status: String::new(),
            summary: line.trim().to_string(),
        }),
    }
}

pub fn list_notices_in(home: &Path) -> Result<Vec<NoticeRow>, String> {
    let path = notify::log_path(home);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("could not read {}: {error}", path.display())),
    };
    let rows = raw
        .lines()
        .rev()
        .filter_map(parse_notice)
        .take(MAX_NOTICES)
        .collect();
    Ok(rows)
}

pub fn clear_notices_in(home: &Path) -> Result<bool, String> {
    let path = notify::log_path(home);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("could not clear {}: {error}", path.display())),
    }
}

pub fn list_notices() -> Result<Vec<NoticeRow>, String> {
    list_notices_in(&vikram_runtime::config::vikram_home())
}

pub fn clear_notices() -> Result<bool, String> {
    clear_notices_in(&vikram_runtime::config::vikram_home())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vikram_daemon::notify::{Destination, Notice};
    use vikram_daemon::time::Millis;

    #[test]
    fn parses_the_daemon_line_format_and_keeps_malformed_lines() {
        let row = parse_notice("2026-12-19 07:30  nightly  ok  all checks passed").unwrap();
        assert_eq!(row.stamp, "2026-12-19 07:30");
        assert_eq!(row.name, "nightly");
        assert_eq!(row.status, "ok");
        assert_eq!(row.summary, "all checks passed");

        let quoted = parse_notice("2026-12-19 07:30  job  failed  a  b  c").unwrap();
        assert_eq!(quoted.summary, "a  b  c");

        let odd = parse_notice("just some text").unwrap();
        assert_eq!(odd.summary, "just some text");
        assert!(odd.stamp.is_empty());
        assert!(parse_notice("  ").is_none());
    }

    #[test]
    fn missing_log_is_empty_and_written_lines_list_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        assert!(list_notices_in(dir.path()).unwrap().is_empty());
        assert!(!clear_notices_in(dir.path()).unwrap());

        let notice = Notice {
            job: "j1".to_string(),
            name: "nightly".to_string(),
            status: "ok".to_string(),
            summary: "done".to_string(),
            session: None,
            at: 1_766_000_000_000 as Millis,
        };
        let path = notify::log_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let line = notice.line();
        std::fs::write(
            &path,
            format!("{line}\n2026-12-19 08:00  later  failed  oops\n"),
        )
        .unwrap();

        let rows = list_notices_in(dir.path()).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "later");
        assert_eq!(rows[0].status, "failed");
        assert_eq!(rows[1].name, "nightly");
        assert_eq!(rows[1].summary, "done");

        assert!(clear_notices_in(dir.path()).unwrap());
        assert!(list_notices_in(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn destination_local_appends_a_parseable_line() {
        let dir = tempfile::tempdir().unwrap();
        let notice = Notice {
            job: "j1".to_string(),
            name: "builder".to_string(),
            status: "ok".to_string(),
            summary: "built".to_string(),
            session: None,
            at: 1_766_000_000_000 as Millis,
        };
        futures_lite_block_on(notify::deliver(&Destination::Local, &notice, dir.path()));
        let rows = list_notices_in(dir.path()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "builder");
        assert_eq!(rows[0].status, "ok");
        assert_eq!(rows[0].summary, "built");
    }

    fn futures_lite_block_on<F: std::future::Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        loop {
            match future.as_mut().poll(&mut context) {
                std::task::Poll::Ready(output) => return output,
                std::task::Poll::Pending => std::thread::yield_now(),
            }
        }
    }
}
