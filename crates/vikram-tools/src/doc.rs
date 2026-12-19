//! Workspace-contained document extraction tool (`doc.read`) for `.pdf`, `.docx`, and `.xlsx`.

use crate::fs::{lexical_normalize, resolve_workspace_path};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use vikram_loop::{Tool, ToolContext, ToolEffectClass, ToolError, ToolOutput};
use vikram_sandbox::{Sandbox, SandboxProfile};

/// Maximum document file size accepted by `doc.read` (16 MiB).
pub const MAX_DOC_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum extracted text size before truncation (256 KiB).
pub const MAX_TEXT_BYTES: usize = 256 * 1024;
/// Maximum raw stdout bytes read from helper processes (`unzip` / `pdftotext`).
const MAX_HELPER_STDOUT_BYTES: usize = 32 * 1024 * 1024;
const HELPER_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocKind {
    Pdf,
    Docx,
    Xlsx,
}

impl DocKind {
    fn from_path(path: &Path) -> Option<Self> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())?
            .to_ascii_lowercase();
        match ext.as_str() {
            "pdf" => Some(Self::Pdf),
            "docx" => Some(Self::Docx),
            "xlsx" => Some(Self::Xlsx),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Docx => "docx",
            Self::Xlsx => "xlsx",
        }
    }
}

/// Reads extracted text from workspace `.pdf`, `.docx`, and `.xlsx` documents (`doc.read`).
///
/// The extractors are host programs, so each one runs under the runtime's confinement: a
/// profile that cannot be enforced refuses the read instead of running `pdftotext` on the host.
#[derive(Debug, Clone, Copy)]
pub struct DocReadTool {
    sandbox_profile: SandboxProfile,
}

impl DocReadTool {
    pub fn new(sandbox_profile: SandboxProfile) -> Self {
        Self { sandbox_profile }
    }
}

impl Default for DocReadTool {
    fn default() -> Self {
        Self::new(SandboxProfile::default())
    }
}

#[async_trait]
impl Tool for DocReadTool {
    fn name(&self) -> &str {
        "doc.read"
    }

    fn description(&self) -> &str {
        "Read extracted text from a workspace .pdf, .docx, or .xlsx document (PDF via pdftotext, DOCX/XLSX via unzip, optionally one named or 1-based xlsx sheet). Use for document contents that fs.read cannot decode; skip for plain text, code, or unsupported extensions. Limits: 16 MiB max file size, 256 KiB or max_chars of returned text with a truncation marker, 60s helper timeout, sandboxed extractors, and scanned PDFs with no text layer return an empty-text note."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to a .pdf, .docx, or .xlsx file inside the workspace"
                },
                "sheet": {
                    "type": "string",
                    "description": "Optional .xlsx sheet name or 1-based sheet index to extract"
                },
                "max_chars": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional maximum characters to return (also capped at 256 KiB)"
                }
            },
            "required": ["path"]
        })
    }

    fn effect_class(&self, _input: &Value) -> ToolEffectClass {
        ToolEffectClass::PureRead
    }

    fn conflict_key(&self, input: &Value) -> Option<String> {
        input.get("path").and_then(Value::as_str).map(|s| {
            lexical_normalize(Path::new(s))
                .to_string_lossy()
                .into_owned()
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let raw_path = input
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArguments("missing non-empty string field `path`".to_owned())
            })?;

        let sheet = match input.get("sheet") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "field `sheet` must be a string".to_owned(),
                ));
            }
        };

        let max_chars = match input.get("max_chars") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let n = v.as_u64().ok_or_else(|| {
                    ToolError::InvalidArguments(
                        "field `max_chars` must be a positive integer".to_owned(),
                    )
                })?;
                if n == 0 {
                    return Err(ToolError::InvalidArguments(
                        "field `max_chars` must be at least 1".to_owned(),
                    ));
                }
                Some(n as usize)
            }
        };

        let resolved = resolve_workspace_path(raw_path, &ctx.workspace_root)?;
        let kind = DocKind::from_path(&resolved).ok_or_else(|| {
            ToolError::InvalidArguments(format!(
                "unsupported document extension for `{raw_path}`; doc.read supports .pdf, .docx, and .xlsx"
            ))
        })?;

        if sheet.is_some() && kind != DocKind::Xlsx {
            return Err(ToolError::InvalidArguments(format!(
                "`sheet` is only supported for .xlsx files; `{raw_path}` is {}",
                kind.label()
            )));
        }

        let meta = tokio::fs::metadata(&resolved).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                ToolError::NotFound(format!("document `{raw_path}` does not exist"))
            } else {
                ToolError::ExecutionFailed(format!("cannot stat `{raw_path}`: {err}"))
            }
        })?;

        if !meta.is_file() {
            return Err(ToolError::InvalidArguments(format!(
                "path `{raw_path}` is not a regular file"
            )));
        }
        if meta.len() > MAX_DOC_BYTES {
            return Err(ToolError::InvalidArguments(format!(
                "document `{raw_path}` is {:.1} MiB, exceeding the {} MiB maximum",
                meta.len() as f64 / (1024.0 * 1024.0),
                MAX_DOC_BYTES / (1024 * 1024)
            )));
        }

        // One sandbox handle for the whole read: the extractors are host programs.
        let sandbox = Sandbox::detect_with_profile(
            self.sandbox_profile,
            self.sandbox_profile.wants_network(),
            Vec::new(),
        );
        let extracted = match kind {
            DocKind::Pdf => {
                extract_pdf_text(&resolved, &sandbox, &ctx.workspace_root, &ctx.cancel).await?
            }
            DocKind::Docx => {
                extract_docx_text(&resolved, &sandbox, &ctx.workspace_root, &ctx.cancel).await?
            }
            DocKind::Xlsx => {
                extract_xlsx_text(
                    &resolved,
                    sheet.as_deref(),
                    &sandbox,
                    &ctx.workspace_root,
                    &ctx.cancel,
                )
                .await?
            }
        };

        if extracted.trim().is_empty() {
            let note = match kind {
                DocKind::Pdf => format!(
                    "pdf `{raw_path}`: no text extracted (scanned PDFs without a text layer cannot be extracted by pdftotext)"
                ),
                other => format!("{} `{raw_path}`: no extractable text found", other.label()),
            };
            return Ok(ToolOutput::ok(note));
        }

        let bounded = bound_extracted_text(&extracted, MAX_TEXT_BYTES, max_chars);
        Ok(ToolOutput::ok(format!(
            "{} `{raw_path}`\n\n{bounded}",
            kind.label()
        )))
    }
}

fn missing_helper_hint(program: &str) -> String {
    let hint = if cfg!(target_os = "macos") {
        match program {
            "pdftotext" => "brew install poppler",
            "unzip" => "brew install unzip",
            _ => "install it and ensure it is on PATH",
        }
    } else if cfg!(target_os = "windows") {
        match program {
            "pdftotext" => "install poppler and keep pdftotext.exe on PATH",
            "unzip" => "install unzip and keep unzip.exe on PATH",
            _ => "install it and ensure it is on PATH",
        }
    } else {
        match program {
            "pdftotext" => "apt install poppler-utils (or pacman -S poppler)",
            "unzip" => "apt install unzip (or pacman -S unzip)",
            _ => "install it and ensure it is on PATH",
        }
    };
    format!("`{program}` is not installed; install it: {hint}")
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable_file(candidate))
}

fn require_helper(program: &str) -> Result<PathBuf, ToolError> {
    find_on_path(program).ok_or_else(|| ToolError::ExecutionFailed(missing_helper_hint(program)))
}

async fn run_helper_bytes(
    program: &str,
    args: &[OsString],
    sandbox: &Sandbox,
    ws_root: &Path,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }

    let bin = require_helper(program)?;
    if !sandbox.rules_for(ws_root).allows_read(&bin) {
        // Refuse before spawning: a doomed helper would surface as an extraction failure and
        // read like a broken document.
        return Err(ToolError::CapabilityDenied(format!(
            "`{program}` resolves to {}, which the `{}` sandbox hides; install it on a system \
             path (for example /usr/bin) or run with `--sandbox off`",
            bin.display(),
            sandbox.profile().as_str()
        )));
    }
    let mut std_cmd = std::process::Command::new(&bin);
    std_cmd.args(args);
    sandbox
        .wrap_command_enforced(&mut std_cmd, ws_root)
        .map_err(|err| ToolError::CapabilityDenied(format!("`{program}` refused: {err}")))?;
    sandbox.apply_scrubbed_env(&mut std_cmd, ws_root);
    // Stdio goes on after `wrap_command_enforced`: wrapping rebuilds the `Command` and stdio has
    // no getter, so anything configured first is dropped and the helper inherits the runtime's
    // descriptors — which silently yields an empty capture with a success status.
    std_cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut cmd = Command::from(std_cmd);
    cmd.kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ToolError::ExecutionFailed(missing_helper_hint(program))
        } else {
            ToolError::ExecutionFailed(format!("failed starting `{program}`: {err}"))
        }
    })?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut out) = stdout_pipe {
            let mut limited = (&mut out).take((MAX_HELPER_STDOUT_BYTES + 1) as u64);
            let _ = limited.read_to_end(&mut buf).await;
        }
        buf
    });

    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut err) = stderr_pipe {
            let mut limited = (&mut err).take(16 * 1024);
            let _ = limited.read_to_end(&mut buf).await;
        }
        buf
    });

    let status = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = child.start_kill();
            stdout_task.abort();
            stderr_task.abort();
            return Err(ToolError::Cancelled);
        }
        res = tokio::time::timeout(HELPER_TIMEOUT, child.wait()) => {
            match res {
                Ok(Ok(status)) => status,
                Ok(Err(err)) => {
                    stdout_task.abort();
                    stderr_task.abort();
                    return Err(ToolError::ExecutionFailed(format!("failed waiting for `{program}`: {err}")));
                }
                Err(_) => {
                    let _ = child.start_kill();
                    stdout_task.abort();
                    stderr_task.abort();
                    return Err(ToolError::ExecutionFailed(format!(
                        "`{program}` timed out after {}s",
                        HELPER_TIMEOUT.as_secs()
                    )));
                }
            }
        }
    };

    let stdout = stdout_task.await.unwrap_or_default();
    let stderr = stderr_task.await.unwrap_or_default();

    if !status.success() {
        let detail = String::from_utf8_lossy(&stderr).trim().to_owned();
        let msg = if detail.is_empty() {
            format!("`{program}` exited with status {}", status)
        } else {
            format!("`{program}` failed: {detail}")
        };
        return Err(ToolError::ExecutionFailed(msg));
    }

    if stdout.len() > MAX_HELPER_STDOUT_BYTES {
        return Err(ToolError::ExecutionFailed(format!(
            "`{program}` output exceeded {MAX_HELPER_STDOUT_BYTES} byte limit"
        )));
    }

    Ok(stdout)
}

async fn extract_pdf_text(
    path: &Path,
    sandbox: &Sandbox,
    ws_root: &Path,
    cancel: &CancellationToken,
) -> Result<String, ToolError> {
    let args = [
        OsString::from("-layout"),
        path.as_os_str().to_owned(),
        OsString::from("-"),
    ];
    let bytes = run_helper_bytes("pdftotext", &args, sandbox, ws_root, cancel).await?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok(text.replace('\u{c}', "\n\n"))
}

async fn unzip_entry(
    path: &Path,
    entry: &str,
    sandbox: &Sandbox,
    ws_root: &Path,
    cancel: &CancellationToken,
) -> Result<String, ToolError> {
    let args = [
        OsString::from("-p"),
        path.as_os_str().to_owned(),
        OsString::from(entry),
    ];
    let bytes = run_helper_bytes("unzip", &args, sandbox, ws_root, cancel).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

async fn unzip_list_entries(
    path: &Path,
    sandbox: &Sandbox,
    ws_root: &Path,
    cancel: &CancellationToken,
) -> Result<Vec<String>, ToolError> {
    let args = [OsString::from("-Z1"), path.as_os_str().to_owned()];
    let bytes = run_helper_bytes("unzip", &args, sandbox, ws_root, cancel).await?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

async fn extract_docx_text(
    path: &Path,
    sandbox: &Sandbox,
    ws_root: &Path,
    cancel: &CancellationToken,
) -> Result<String, ToolError> {
    let xml = unzip_entry(path, "word/document.xml", sandbox, ws_root, cancel).await?;
    Ok(docx_xml_to_text(&xml))
}

async fn extract_xlsx_text(
    path: &Path,
    sheet_filter: Option<&str>,
    sandbox: &Sandbox,
    ws_root: &Path,
    cancel: &CancellationToken,
) -> Result<String, ToolError> {
    let _ = require_helper("unzip")?;

    let entries = unzip_list_entries(path, sandbox, ws_root, cancel)
        .await
        .unwrap_or_default();
    let workbook = if entries.is_empty() || entries.iter().any(|e| e == "xl/workbook.xml") {
        unzip_entry(path, "xl/workbook.xml", sandbox, ws_root, cancel)
            .await
            .unwrap_or_default()
    } else {
        String::new()
    };
    let rels = if entries.is_empty() || entries.iter().any(|e| e == "xl/_rels/workbook.xml.rels") {
        unzip_entry(path, "xl/_rels/workbook.xml.rels", sandbox, ws_root, cancel)
            .await
            .unwrap_or_default()
    } else {
        String::new()
    };
    let shared_xml = if entries.is_empty() || entries.iter().any(|e| e == "xl/sharedStrings.xml") {
        unzip_entry(path, "xl/sharedStrings.xml", sandbox, ws_root, cancel)
            .await
            .unwrap_or_default()
    } else {
        String::new()
    };
    let shared = parse_shared_strings(&shared_xml);

    let targets = relationship_targets(&rels);
    let sheet_metas = sheet_entries(&workbook);

    let mut ordered_sheets: Vec<(String, String)> = Vec::new();
    if !sheet_metas.is_empty() {
        for (idx, meta) in sheet_metas.iter().enumerate() {
            let entry_path = worksheet_entry(meta, &targets, idx);
            ordered_sheets.push((meta.name.clone(), entry_path));
        }
    } else {
        let mut sheet_files: Vec<String> = entries
            .iter()
            .filter(|e| e.starts_with("xl/worksheets/sheet") && e.ends_with(".xml"))
            .cloned()
            .collect();
        sheet_files.sort_by_key(|name| sheet_file_order(name));
        if sheet_files.is_empty() {
            sheet_files.push("xl/worksheets/sheet1.xml".to_owned());
        }
        for (idx, entry_path) in sheet_files.into_iter().enumerate() {
            ordered_sheets.push((format!("Sheet{}", idx + 1), entry_path));
        }
    }

    let selected: Vec<(String, String)> = if let Some(filter) = sheet_filter {
        let needle = filter.trim();
        let matched: Vec<(String, String)> = ordered_sheets
            .iter()
            .enumerate()
            .filter(|(idx, (name, entry))| {
                name.eq_ignore_ascii_case(needle)
                    || (idx + 1).to_string() == needle
                    || entry
                        .rsplit('/')
                        .next()
                        .and_then(|f| f.strip_suffix(".xml"))
                        .is_some_and(|stem| stem.eq_ignore_ascii_case(needle))
            })
            .map(|(_, pair)| pair.clone())
            .collect();
        if matched.is_empty() {
            let available: Vec<&str> = ordered_sheets.iter().map(|(n, _)| n.as_str()).collect();
            return Err(ToolError::InvalidArguments(format!(
                "sheet `{needle}` not found; available sheets: {}",
                if available.is_empty() {
                    "(none)".to_owned()
                } else {
                    available.join(", ")
                }
            )));
        }
        matched
    } else {
        ordered_sheets
    };

    let mut sections = Vec::new();
    for (name, entry_path) in selected {
        let sheet_xml = match unzip_entry(path, &entry_path, sandbox, ws_root, cancel).await {
            Ok(xml) => xml,
            Err(_) if sheet_filter.is_none() => continue,
            Err(err) => return Err(err),
        };
        let table = format_xlsx_sheet_table(&sheet_xml, &shared);
        if table.is_empty() {
            sections.push(format!("## Sheet: {name}\n(empty sheet)"));
        } else {
            sections.push(format!("## Sheet: {name}\n{table}"));
        }
    }

    Ok(sections.join("\n\n"))
}

fn sheet_file_order(entry: &str) -> (usize, String) {
    let num = entry
        .rsplit('/')
        .next()
        .and_then(|f| f.strip_prefix("sheet"))
        .and_then(|f| f.strip_suffix(".xml"))
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(usize::MAX);
    (num, entry.to_owned())
}

/// Converts WordprocessingML (`word/document.xml`) into clean plain text with entity decoding.
pub fn docx_xml_to_text(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len() / 3);
    let mut rest = xml;
    while let Some(open) = rest.find('<') {
        if open > 0 {
            out.push_str(&decode_xml_entities(&rest[..open]));
        }
        let Some(close) = rest[open..].find('>') else {
            return collapse_whitespace(&out);
        };
        let tag = rest[open + 1..open + close].trim();
        let tag_name = tag.split_whitespace().next().unwrap_or("");
        match tag_name {
            "/w:p" | "/w:tr" => out.push_str("\n\n"),
            "/w:tc" | "w:tab" | "w:tab/" => out.push('\t'),
            "w:br" | "w:br/" | "w:cr" | "w:cr/" => out.push('\n'),
            _ => {}
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(&decode_xml_entities(rest));
    collapse_whitespace(&out)
}

/// Parses `xl/sharedStrings.xml` `<si>` entries in order.
pub fn parse_shared_strings(xml: &str) -> Vec<String> {
    let mut strings = Vec::new();
    let mut rest = xml;
    while let Some(found) = rest.find("<si") {
        let after = &rest[found + 3..];
        if !matches!(after.chars().next(), Some('>') | Some(' ') | Some('\t')) {
            rest = after;
            continue;
        }
        let Some(gt) = after.find('>') else {
            break;
        };
        let tag = &after[..gt];
        if tag.trim_end().ends_with('/') {
            strings.push(String::new());
            rest = &after[gt + 1..];
            continue;
        }
        let body = &after[gt + 1..];
        let Some(end) = body.find("</si>") else {
            break;
        };
        strings.push(extract_t_elements(&body[..end]));
        rest = &body[end + "</si>".len()..];
    }
    strings
}

/// Extracts tabular `(row, col) -> value` cells from a worksheet XML and formats them as TSV rows.
pub fn format_xlsx_sheet_table(sheet_xml: &str, shared_strings: &[String]) -> String {
    let cells = parse_sheet_cells(sheet_xml, shared_strings);
    if cells.is_empty() {
        return String::new();
    }

    let mut rows: BTreeMap<usize, BTreeMap<usize, String>> = BTreeMap::new();
    for ((row, col), value) in cells {
        let cleaned = value.replace(['\r', '\n', '\t'], " ");
        rows.entry(row).or_default().insert(col, cleaned);
    }

    let mut lines = Vec::with_capacity(rows.len());
    for cols in rows.values() {
        let max_col = cols.keys().copied().max().unwrap_or(0);
        if max_col == 0 {
            continue;
        }
        let mut line = String::new();
        for col in 1..=max_col {
            if col > 1 {
                line.push('\t');
            }
            if let Some(val) = cols.get(&col) {
                line.push_str(val);
            }
        }
        if !line.trim().is_empty() {
            lines.push(line);
        }
    }
    lines.join("\n")
}

/// Parses cell coordinates `(1-based row, 1-based col) -> decoded value` from worksheet XML.
pub fn parse_sheet_cells(xml: &str, shared: &[String]) -> HashMap<(usize, usize), String> {
    let mut cells = HashMap::new();
    let mut rest = xml;
    let mut current_row = 0usize;
    let mut current_col = 0usize;

    while let Some(lt) = rest.find('<') {
        let after_lt = &rest[lt + 1..];
        if let Some(after_row) = after_lt.strip_prefix("row")
            && matches!(after_row.chars().next(), Some('>') | Some(' '))
            && let Some(gt) = after_row.find('>')
        {
            let tag = &after_row[..gt];
            current_row = xml_attribute(tag, "r")
                .and_then(|r| r.trim().parse::<usize>().ok())
                .unwrap_or_else(|| current_row + 1);
            current_col = 0;
            rest = &after_row[gt + 1..];
            continue;
        }

        if let Some(after_c) = after_lt.strip_prefix('c')
            && matches!(after_c.chars().next(), Some('>') | Some(' '))
            && let Some(gt) = after_c.find('>')
        {
            let tag = &after_c[..gt];
            let body = &after_c[gt + 1..];
            let (inner, next) = if tag.trim_end().ends_with('/') {
                ("", body)
            } else {
                match body.find("</c>") {
                    Some(end) => (&body[..end], &body[end + "</c>".len()..]),
                    None => ("", ""),
                }
            };
            rest = next;

            let coord = if let Some((row, col)) = xml_attribute(tag, "r").and_then(|r| a1_cell(&r))
            {
                current_row = row;
                current_col = col;
                (row, col)
            } else {
                if current_row == 0 {
                    current_row = 1;
                }
                current_col += 1;
                (current_row, current_col)
            };

            let kind = xml_attribute(tag, "t").unwrap_or_default();
            let value = match kind.as_str() {
                "s" => xml_element_value(inner, "v")
                    .and_then(|idx| idx.trim().parse::<usize>().ok())
                    .and_then(|idx| shared.get(idx).cloned())
                    .unwrap_or_default(),
                "inlineStr" => extract_t_elements(inner),
                "b" => match xml_element_value(inner, "v").as_deref() {
                    Some("1") => "TRUE".to_owned(),
                    Some("0") => "FALSE".to_owned(),
                    _ => String::new(),
                },
                _ => xml_element_value(inner, "v")
                    .or_else(|| {
                        let t = extract_t_elements(inner);
                        (!t.is_empty()).then_some(t)
                    })
                    .unwrap_or_default(),
            };

            if !value.is_empty() {
                cells.insert(coord, value);
            }
            if rest.is_empty() {
                break;
            }
            continue;
        }

        rest = &after_lt[1.min(after_lt.len())..];
    }

    cells
}

fn extract_t_elements(xml: &str) -> String {
    let mut out = String::new();
    let mut rest = xml;
    while let Some(found) = rest.find("<t") {
        let after = &rest[found + 2..];
        if !matches!(after.chars().next(), Some('>') | Some(' ')) {
            rest = after;
            continue;
        }
        let Some(gt) = after.find('>') else {
            break;
        };
        if after[..gt].trim_end().ends_with('/') {
            rest = &after[gt + 1..];
            continue;
        }
        let body = &after[gt + 1..];
        let Some(end) = body.find("</t>") else {
            break;
        };
        out.push_str(&decode_xml_entities(&body[..end]));
        rest = &body[end + "</t>".len()..];
    }
    out
}

fn xml_element_value(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let mut rest = xml;
    while let Some(found) = rest.find(&open) {
        let after = &rest[found + open.len()..];
        if !matches!(after.chars().next(), Some('>') | Some(' ')) {
            rest = after;
            continue;
        }
        let gt = after.find('>')?;
        if after[..gt].trim_end().ends_with('/') {
            return Some(String::new());
        }
        let body = &after[gt + 1..];
        let end = body.find(&format!("</{tag}>"))?;
        return Some(decode_xml_entities(&body[..end]));
    }
    None
}

fn xml_attribute(tag: &str, key: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let needle = format!("{key}={quote}");
        if let Some(idx) = tag.find(&needle) {
            let start = idx + needle.len();
            if let Some(end) = tag[start..].find(quote) {
                return Some(decode_xml_entities(&tag[start..start + end]));
            }
        }
    }
    None
}

struct SheetEntry {
    name: String,
    rel_id: Option<String>,
}

fn sheet_entries(workbook: &str) -> Vec<SheetEntry> {
    let mut entries = Vec::new();
    let mut rest = workbook;
    while let Some(found) = rest.find("<sheet ") {
        let after = &rest[found + "<sheet ".len()..];
        let Some(gt) = after.find('>') else {
            break;
        };
        let tag = &after[..gt];
        if let Some(name) = xml_attribute(tag, "name").filter(|n| !n.trim().is_empty()) {
            entries.push(SheetEntry {
                name,
                rel_id: xml_attribute(tag, "r:id"),
            });
        }
        rest = &after[gt + 1..];
    }
    entries
}

fn relationship_targets(rels: &str) -> HashMap<String, String> {
    let mut targets = HashMap::new();
    let mut rest = rels;
    while let Some(found) = rest.find("<Relationship ") {
        let after = &rest[found + "<Relationship ".len()..];
        let Some(gt) = after.find('>') else {
            break;
        };
        let tag = &after[..gt];
        if let (Some(id), Some(target)) = (xml_attribute(tag, "Id"), xml_attribute(tag, "Target")) {
            targets.insert(id, target);
        }
        rest = &after[gt + 1..];
    }
    targets
}

fn worksheet_entry(sheet: &SheetEntry, targets: &HashMap<String, String>, index: usize) -> String {
    let target = sheet
        .rel_id
        .as_ref()
        .and_then(|id| targets.get(id))
        .cloned()
        .unwrap_or_else(|| format!("worksheets/sheet{}.xml", index + 1));
    if let Some(stripped) = target.strip_prefix('/') {
        stripped.to_owned()
    } else if target.starts_with("xl/") {
        target
    } else {
        format!("xl/{target}")
    }
}

fn a1_cell(text: &str) -> Option<(usize, usize)> {
    let mut row = 0usize;
    let mut col = 0usize;
    let mut digits = false;
    for ch in text.trim().chars() {
        match ch {
            '$' => {}
            'A'..='Z' => {
                if digits {
                    return None;
                }
                col = col
                    .checked_mul(26)?
                    .checked_add((ch as u8 - b'A' + 1) as usize)?;
            }
            'a'..='z' => {
                if digits {
                    return None;
                }
                col = col
                    .checked_mul(26)?
                    .checked_add((ch as u8 - b'a' + 1) as usize)?;
            }
            '0'..='9' => {
                digits = true;
                row = row
                    .checked_mul(10)?
                    .checked_add((ch as u8 - b'0') as usize)?;
            }
            _ => return None,
        }
    }
    (col > 0 && row > 0).then_some((row, col))
}

/// Decodes standard and numeric XML character entities.
pub fn decode_xml_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let Some(length) = rest[start..].find(';').filter(|len| *len <= 10) else {
            out.push('&');
            rest = &rest[start + 1..];
            continue;
        };
        let entity = &rest[start + 1..start + length];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            "nbsp" => out.push(' '),
            _ => match numeric_entity(entity) {
                Some(ch) => out.push(ch),
                None => out.push_str(&rest[start..start + length + 1]),
            },
        }
        rest = &rest[start + length + 1..];
    }
    out.push_str(rest);
    out
}

fn numeric_entity(entity: &str) -> Option<char> {
    let digits = entity.strip_prefix('#')?;
    let code = match digits.strip_prefix(['x', 'X']) {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => digits.parse().ok()?,
    };
    char::from_u32(code).filter(|ch| !ch.is_control() || *ch == '\n' || *ch == '\t')
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    let mut line_breaks = 0u8;
    for ch in text.chars() {
        if ch == '\n' {
            pending_space = false;
            line_breaks = line_breaks.saturating_add(1);
            if line_breaks <= 2 {
                out.push('\n');
            }
        } else if ch == '\t' {
            pending_space = false;
            if !out.is_empty() && !out.ends_with('\n') && !out.ends_with('\t') {
                out.push('\t');
            }
        } else if ch.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() && !out.ends_with('\n') && !out.ends_with('\t') {
                out.push(' ');
            }
            pending_space = false;
            line_breaks = 0;
            out.push(ch);
        }
    }
    out.trim().to_owned()
}

fn bound_extracted_text(text: &str, max_bytes: usize, max_chars: Option<usize>) -> String {
    let total_bytes = text.len();
    let mut sliced = text;
    let mut truncated_reason: Option<String> = None;

    if sliced.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !sliced.is_char_boundary(end) {
            end -= 1;
        }
        sliced = &sliced[..end];
        truncated_reason = Some(format!(
            "\n… [truncated at {max_bytes} bytes of {total_bytes} extracted]"
        ));
    }

    if let Some(limit) = max_chars
        && let Some((byte_idx, _)) = sliced.char_indices().nth(limit)
    {
        sliced = &sliced[..byte_idx];
        truncated_reason = Some(format!("\n… [truncated at {limit} chars]"));
    }

    match truncated_reason {
        Some(marker) => format!("{sliced}{marker}"),
        None => sliced.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use vikram_kernel::{CapabilityLease, KernelStore};
    use vikram_loop::{FileStampTracker, PathLockTable};

    async fn make_ctx(ws: &TempDir) -> ToolContext {
        let store = KernelStore::open_in_memory().await.unwrap();
        let lease =
            CapabilityLease::new_root(0, u64::MAX, None, vec![ws.path().to_path_buf()], false, 2);
        ToolContext {
            session_id: "test-doc".to_owned(),
            step_seq: 1,
            workspace_root: ws.path().to_path_buf(),
            cancel: CancellationToken::new(),
            store,
            locks: Arc::new(PathLockTable::new()),
            stamps: Arc::new(FileStampTracker::new()),
            lease,
            pre_approved: false,
        }
    }

    #[test]
    fn docx_xml_strips_tags_and_decodes_entities() {
        let xml = r#"<?xml version="1.0"?>
            <w:document><w:body>
                <w:p><w:r><w:t>Hello &amp; welcome</w:t></w:r></w:p>
                <w:p><w:r><w:t>Col1</w:t><w:tab/><w:t>Col2</w:t><w:br/><w:t>Line 2 &#x41;&#66; &lt;ok&gt;</w:t></w:r></w:p>
            </w:body></w:document>"#;
        assert_eq!(
            docx_xml_to_text(xml),
            "Hello & welcome\n\nCol1\tCol2\nLine 2 AB <ok>"
        );
        assert_eq!(
            decode_xml_entities("a &bogus; &quot;b&quot;"),
            "a &bogus; \"b\""
        );
    }

    #[test]
    fn xlsx_shared_strings_and_sheet_table_extract_cells() {
        let shared_xml = r#"<?xml version="1.0"?>
            <sst><si><t>Item &amp; Name</t></si><si><t>Qty</t></si><si><r><t>Apple </t></r><r><t>Pie</t></r></si></sst>"#;
        let shared = parse_shared_strings(shared_xml);
        assert_eq!(shared, vec!["Item & Name", "Qty", "Apple Pie"]);

        let sheet_xml = r#"<?xml version="1.0"?>
            <worksheet><sheetData>
                <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
                <row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>42</v></c><c r="C2" t="b"><v>1</v></c><c r="D2" t="inlineStr"><is><t>fresh</t></is></c></row>
            </sheetData></worksheet>"#;
        let table = format_xlsx_sheet_table(sheet_xml, &shared);
        assert_eq!(table, "Item & Name\tQty\nApple Pie\t42\tTRUE\tfresh");
    }

    #[test]
    fn truncation_enforces_byte_and_char_limits() {
        let long = "a".repeat(300_000);
        let capped = bound_extracted_text(&long, MAX_TEXT_BYTES, None);
        assert!(capped.contains("truncated at 262144 bytes"));
        assert!(capped.len() < 263_000);

        let char_capped = bound_extracted_text("abcdef", MAX_TEXT_BYTES, Some(3));
        assert!(char_capped.starts_with("abc\n"));
        assert!(char_capped.contains("truncated at 3 chars"));
    }

    #[tokio::test]
    async fn rejects_missing_unsupported_and_escaping_paths() {
        let ws = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;

        assert_eq!(
            DocReadTool::new(SandboxProfile::Off).effect_class(&json!({})),
            ToolEffectClass::PureRead
        );

        let missing = DocReadTool::new(SandboxProfile::Off)
            .execute(json!({ "path": "missing.pdf" }), ctx.clone())
            .await
            .unwrap_err();
        assert!(matches!(missing, ToolError::NotFound(_)), "got {missing:?}");

        std::fs::write(ws.path().join("notes.txt"), "hello").unwrap();
        let unsupported = DocReadTool::new(SandboxProfile::Off)
            .execute(json!({ "path": "notes.txt" }), ctx.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(unsupported, ToolError::InvalidArguments(_)),
            "got {unsupported:?}"
        );

        let outside_file = outside.path().join("secret.pdf");
        std::fs::write(&outside_file, b"%PDF-1.4").unwrap();
        let escaped = DocReadTool::new(SandboxProfile::Off)
            .execute(
                json!({ "path": outside_file.to_string_lossy() }),
                ctx.clone(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(escaped, ToolError::CapabilityDenied(_)),
            "got {escaped:?}"
        );

        let traversal = DocReadTool::new(SandboxProfile::Off)
            .execute(json!({ "path": "../escape.pdf" }), ctx)
            .await
            .unwrap_err();
        assert!(
            matches!(traversal, ToolError::CapabilityDenied(_)),
            "got {traversal:?}"
        );
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn write_zip(path: &Path, entries: &[(&str, &str)]) {
        let mut out = Vec::new();
        let mut central = Vec::new();
        let mut count = 0u16;
        for (name, body) in entries {
            let name = name.as_bytes();
            let body = body.as_bytes();
            let crc = crc32(body);
            let offset = out.len() as u32;
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name);
            out.extend_from_slice(body);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(body.len() as u32).to_le_bytes());
            central.extend_from_slice(&(body.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name);
            count += 1;
        }
        let central_offset = out.len() as u32;
        let central_size = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&central_size.to_le_bytes());
        out.extend_from_slice(&central_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        std::fs::write(path, out).unwrap();
    }

    #[tokio::test]
    async fn a_confined_read_still_extracts_or_refuses_honestly() {
        if find_on_path("unzip").is_none() {
            return;
        }
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;
        write_zip(
            &ws.path().join("sample.docx"),
            &[(
                "word/document.xml",
                "<w:document><w:body><w:p><w:r><w:t>Hello Docx</w:t></w:r></w:p></w:body></w:document>",
            )],
        );

        let probe = Sandbox::detect_with_profile(SandboxProfile::Strict, false, Vec::new());
        let result = DocReadTool::new(SandboxProfile::Strict)
            .execute(json!({ "path": "sample.docx" }), ctx)
            .await;

        if probe.is_enforced() {
            let out = result.expect("a confined read must still extract the document");
            assert!(out.text.contains("Hello Docx"), "{}", out.text);
        } else {
            match result {
                Err(ToolError::CapabilityDenied(msg)) => {
                    assert!(msg.contains("unzip"), "refusal must name the helper: {msg}");
                }
                _ => panic!("an unenforceable profile must refuse instead of running on the host"),
            }
        }
    }

    #[tokio::test]
    async fn reads_xlsx_and_docx_fixtures_when_unzip_installed() {
        if find_on_path("unzip").is_none() {
            return;
        }
        let ws = TempDir::new().unwrap();
        let ctx = make_ctx(&ws).await;

        write_zip(
            &ws.path().join("sample.docx"),
            &[(
                "word/document.xml",
                "<w:document><w:body><w:p><w:r><w:t>Hello Docx</w:t></w:r></w:p></w:body></w:document>",
            )],
        );
        let docx_out = DocReadTool::new(SandboxProfile::Off)
            .execute(json!({ "path": "sample.docx" }), ctx.clone())
            .await
            .unwrap();
        assert!(!docx_out.is_error);
        assert!(docx_out.text.contains("Hello Docx"), "{}", docx_out.text);

        write_zip(
            &ws.path().join("book.xlsx"),
            &[
                (
                    "xl/workbook.xml",
                    r#"<workbook><sheets><sheet name="Sales" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
                ),
                (
                    "xl/_rels/workbook.xml.rels",
                    r#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/></Relationships>"#,
                ),
                (
                    "xl/sharedStrings.xml",
                    "<sst><si><t>Month</t></si><si><t>Total</t></si><si><t>Jan</t></si></sst>",
                ),
                (
                    "xl/worksheets/sheet1.xml",
                    r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row><row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>99</v></c></row></sheetData></worksheet>"#,
                ),
            ],
        );

        let xlsx_out = DocReadTool::new(SandboxProfile::Off)
            .execute(json!({ "path": "book.xlsx", "sheet": "Sales" }), ctx)
            .await
            .unwrap();
        assert!(!xlsx_out.is_error);
        assert!(xlsx_out.text.contains("Sheet: Sales"));
        assert!(xlsx_out.text.contains("Month\tTotal"));
        assert!(xlsx_out.text.contains("Jan\t99"));
    }
}
