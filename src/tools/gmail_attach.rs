//! Tools ported in this module: downloadMessageAttachment.
//!
//! Differences from original-dist:
//! - Both `messageId` and the resolved `attachmentId` are validated with
//!   `util::validate_resource_id` before URL path interpolation.
//! - `parse_attachment_download_roots` fails closed when the home directory
//!   cannot be determined or is not absolute.
//! - Staging uses `guards::StagedDownload` (`.gwmcp-<rand>.part` with
//!   `O_CREAT | O_EXCL | O_NOFOLLOW`). With `overwrite: false` the staged file is published
//!   through `guards::StagedDownload::commit_exclusive`, which never replaces an entry that
//!   appeared at the destination after the existence check; with `overwrite: true` it is renamed
//!   over the destination. Decoded base64url chunks are streamed to disk instead of allocating an
//!   extra full decoded buffer in memory.
//! - `mark_as_downloaded` runs `xattr` synchronously inside `spawn_blocking` on
//!   macOS without a separate timeout process wrapper.

use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::auth::Ctx;
use crate::error::{Error, Result};
use crate::google::Api;
use crate::guards;
use crate::util::{seg, validate_resource_id};

/// Gmail accepts incoming messages up to 50 MB, so no single attachment can be larger.
const ATTACHMENT_DOWNLOAD_BYTE_LIMIT: usize = 50 * 1024 * 1024;

const MAX_FILENAME_BYTES: usize = 200;
const PATH_DELIMITER: char = if cfg!(windows) { ';' } else { ':' };
const BOUNDARY_MESSAGE: &str =
    "savePath must stay inside the allowed download directory (GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS).";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DownloadMessageAttachmentArgs {
    message_id: String,
    #[serde(default)]
    part_id: Option<String>,
    #[serde(default)]
    attachment_id: Option<String>,
    save_path: String,
    #[serde(default)]
    overwrite: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadMessageAttachmentOutput {
    saved_to: String,
    filename: String,
    mime_type: String,
    size_bytes: usize,
    marked_as_downloaded: bool,
}

#[derive(Debug, Clone)]
struct AttachmentPart {
    part_id: Option<String>,
    filename: String,
    mime_type: String,
    size: u64,
    attachment_id: String,
}

pub async fn download_message_attachment(ctx: &Ctx, args: Value) -> Result<String> {
    let parsed: DownloadMessageAttachmentArgs = serde_json::from_value(args)
        .map_err(|err| Error::User(format!("Invalid arguments: {err}")))?;
    download_message_attachment_inner(ctx, parsed, None, None).await
}

async fn download_message_attachment_inner(
    ctx: &Ctx,
    args: DownloadMessageAttachmentArgs,
    roots_override: Option<&[PathBuf]>,
    transport_override: Option<&str>,
) -> Result<String> {
    let transport = match transport_override {
        Some(t) => Some(t.to_string()),
        None => std::env::var("MCP_TRANSPORT").ok(),
    };
    if transport.as_deref() == Some("httpStream") {
        return Err(Error::User(
            "downloadMessageAttachment is not available when the server runs in httpStream mode."
                .to_string(),
        ));
    }

    validate_resource_id("messageId", &args.message_id)?;
    if args.part_id.as_deref().is_some_and(str::is_empty) {
        return Err(Error::User("partId must not be empty.".to_string()));
    }
    if args.attachment_id.as_deref().is_some_and(str::is_empty) {
        return Err(Error::User("attachmentId must not be empty.".to_string()));
    }
    if args.part_id.is_none() && args.attachment_id.is_none() {
        return Err(Error::User(
            "Pass partId (preferred) or attachmentId from getMessage.".to_string(),
        ));
    }
    if args.part_id.is_none() {
        if let Some(ref att_id) = args.attachment_id {
            validate_resource_id("attachmentId", att_id)?;
        }
    }
    if args.save_path.is_empty() {
        return Err(Error::User("savePath must not be empty.".to_string()));
    }
    if cfg!(windows) && is_unc_path(&args.save_path) {
        return Err(Error::User(
            "savePath may not be a network (UNC) path.".to_string(),
        ));
    }

    let roots_owned = roots_override.map(|r| r.to_vec());
    let raw_save_path = args.save_path.clone();
    let overwrite = args.overwrite;
    let (roots, save_path, into_directory) = tokio::task::spawn_blocking(move || -> Result<_> {
        let roots = match roots_owned {
            Some(r) => r,
            None => parse_attachment_download_roots()?,
        };
        let (confined, into_dir) = confine_and_check_initial(&raw_save_path, overwrite, &roots)?;
        Ok((roots, confined, into_dir))
    })
    .await
    .map_err(|e| {
        Error::Io(std::io::Error::other(format!(
            "Attachment path validation task failed: {e}"
        )))
    })??;

    let client = ctx.client().await?;
    let msg_seg = seg(&args.message_id);
    let msg_path = format!("users/me/messages/{msg_seg}");
    let msg_query = [("format", "full".to_string())];
    let message = client
        .get_json(Api::Gmail, &msg_path, &msg_query)
        .await
        .map_err(|err| map_gmail_attachment_error(&args.message_id, err))?;

    let parts = collect_attachments(message.get("payload"));
    let matched_part = match args.part_id.as_deref() {
        Some(pid) => parts.iter().find(|p| p.part_id.as_deref() == Some(pid)),
        None => parts
            .iter()
            .find(|p| Some(p.attachment_id.as_str()) == args.attachment_id.as_deref()),
    };

    if let Some(ref pid) = args.part_id {
        if matched_part.is_none() {
            return Err(Error::User(format!(
                "Message {} has no attachment with partId \"{pid}\".",
                args.message_id
            )));
        }
    }

    let attachment_id = match (&args.part_id, matched_part, &args.attachment_id) {
        (Some(_), Some(part), _) => part.attachment_id.as_str(),
        (None, _, Some(aid)) => aid.as_str(),
        _ => {
            return Err(Error::User(
                "Pass partId (preferred) or attachmentId from getMessage.".to_string(),
            ));
        }
    };
    validate_resource_id("attachmentId", attachment_id)?;

    if let Some(part) = matched_part {
        if part.size > ATTACHMENT_DOWNLOAD_BYTE_LIMIT as u64 {
            return Err(Error::User(format!(
                "Attachment is {} bytes, over the {ATTACHMENT_DOWNLOAD_BYTE_LIMIT}-byte limit.",
                part.size
            )));
        }
    }

    let target = if into_directory {
        let Some(part) = matched_part else {
            return Err(Error::User(
                "Could not match attachmentId to a file name (Gmail issues a new attachmentId on \
                 every fetch). Pass partId from getMessage, or give savePath as a full file path."
                    .to_string(),
            ));
        };
        let sanitized = sanitize_attachment_filename(&part.filename, cfg!(windows));
        let candidate = save_path.join(sanitized);
        let roots_for_target = roots.clone();
        tokio::task::spawn_blocking(move || -> Result<PathBuf> {
            let confined = confine_file_target(&candidate, &roots_for_target)?;
            check_destination(&confined, overwrite)?;
            Ok(confined)
        })
        .await
        .map_err(|e| {
            Error::Io(std::io::Error::other(format!(
                "Target path validation task failed: {e}"
            )))
        })??
    } else {
        save_path
    };

    let att_path = format!(
        "users/me/messages/{}/attachments/{}",
        msg_seg,
        seg(attachment_id)
    );
    let att_response = client
        .get_json(Api::Gmail, &att_path, &[])
        .await
        .map_err(|err| map_gmail_attachment_error(&args.message_id, err))?;

    let reported_size = att_response.get("size").and_then(Value::as_u64);
    let raw_data = att_response
        .get("data")
        .and_then(Value::as_str)
        .map(str::to_string);

    let (saved_to, size_bytes, marked_as_downloaded) =
        tokio::task::spawn_blocking(move || -> Result<(PathBuf, usize, bool)> {
            let unpadded = validate_and_strip_base64url(raw_data.as_deref(), reported_size)?;
            stage_and_write_attachment(&target, &roots, overwrite, unpadded)
        })
        .await
        .map_err(|e| {
            Error::Io(std::io::Error::other(format!(
                "Attachment write task failed: {e}"
            )))
        })??;

    let filename = saved_to
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let mime_type = matched_part
        .map(|p| p.mime_type.clone())
        .unwrap_or_else(|| "application/octet-stream".to_string());

    let out = DownloadMessageAttachmentOutput {
        saved_to: saved_to.to_string_lossy().into_owned(),
        filename,
        mime_type,
        size_bytes,
        marked_as_downloaded,
    };

    serde_json::to_string_pretty(&out)
        .map_err(|err| Error::User(format!("Failed to serialize response: {err}")))
}

fn is_unc_path(save_path: &str) -> bool {
    let mut chars = save_path.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some('/' | '\\'), Some('/' | '\\'))
    )
}

fn map_gmail_attachment_error(message_id: &str, err: Error) -> Error {
    if matches!(err, Error::User(_) | Error::Auth(_)) {
        return err;
    }
    match err.code() {
        Some(404) => Error::User(format!(
            "Gmail message or attachment not found (message ID: {message_id})."
        )),
        Some(403) => Error::User(
            "Permission denied. Confirm the gmail.modify scope was granted.".to_string(),
        ),
        _ => {
            let msg = match &err {
                Error::Api { message, .. } if !message.is_empty() => message.clone(),
                Error::Api { .. } => "Unknown error".to_string(),
                other => other.to_string(),
            };
            Error::User(format!("Failed to download Gmail attachment: {msg}"))
        }
    }
}

fn collect_attachments(payload: Option<&Value>) -> Vec<AttachmentPart> {
    let mut out = Vec::new();
    if let Some(root) = payload {
        walk_attachments(root, &mut out);
    }
    out
}

fn walk_attachments(part: &Value, out: &mut Vec<AttachmentPart>) {
    let filename = part
        .get("filename")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let body = part.get("body");
    let attachment_id = body
        .and_then(|b| b.get("attachmentId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    if let (Some(filename), Some(attachment_id)) = (filename, attachment_id) {
        out.push(AttachmentPart {
            part_id: part
                .get("partId")
                .and_then(Value::as_str)
                .map(str::to_string),
            filename: filename.to_string(),
            mime_type: part
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_string(),
            size: body
                .and_then(|b| b.get("size"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            attachment_id: attachment_id.to_string(),
        });
    }

    if let Some(parts) = part.get("parts").and_then(Value::as_array) {
        for sub in parts {
            walk_attachments(sub, out);
        }
    }
}

fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = 0;
    for (idx, ch) in value.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &value[..end]
}

fn is_windows_device(segment: &str) -> bool {
    let base = segment.split('.').next().unwrap_or(segment);
    let lower = base.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "con" | "prn" | "aux" | "nul" | "conin$" | "conout$"
    ) {
        return true;
    }
    if let Some(rest) = lower
        .strip_prefix("com")
        .or_else(|| lower.strip_prefix("lpt"))
    {
        let mut chars = rest.chars();
        if let (Some(c), None) = (chars.next(), chars.next()) {
            return c.is_ascii_digit() || matches!(c, '¹' | '²' | '³');
        }
    }
    false
}

fn is_windows_config_file(segment: &str) -> bool {
    segment.eq_ignore_ascii_case("desktop.ini") || segment.eq_ignore_ascii_case("autorun.inf")
}

fn sanitize_attachment_filename(name: &str, is_windows: bool) -> String {
    static UNSAFE_CHARS_RE: OnceLock<Regex> = OnceLock::new();
    let re = UNSAFE_CHARS_RE.get_or_init(|| {
        Regex::new(r#"[\x00-\x1F\x7F\\/:*?"<>|\p{Cf}\p{Zl}\p{Zp}]"#)
            .expect("valid attachment filename regex")
    });

    let replaced = re.replace_all(name, "_");
    let trimmed = replaced.trim().trim_end_matches(['.', ' ']);
    let dot_count = trimmed.bytes().take_while(|&b| b == b'.').count();
    let mut cleaned = if dot_count > 0 {
        format!("{}{}", "_".repeat(dot_count), &trimmed[dot_count..])
    } else {
        trimmed.to_string()
    };

    if cleaned.is_empty() {
        return "attachment".to_string();
    }

    if is_windows_device(&cleaned) || is_windows_config_file(&cleaned) {
        cleaned = format!("_{cleaned}");
    }

    if is_windows && guards::looks_like_short_name(&cleaned) {
        if let Some((base, ext)) = cleaned.split_once('.') {
            if let Some((prefix, digits)) = base.rsplit_once('~') {
                cleaned = format!("{prefix}_{digits}.{ext}");
            }
        } else if let Some((prefix, digits)) = cleaned.rsplit_once('~') {
            cleaned = format!("{prefix}_{digits}");
        }
    }

    if cleaned.len() > MAX_FILENAME_BYTES {
        let ext_raw = match cleaned.rfind('.') {
            Some(idx) if idx > 0 => &cleaned[idx..],
            _ => "",
        };
        let ext = truncate_utf8(ext_raw, 20);
        let stem = truncate_utf8(&cleaned, MAX_FILENAME_BYTES.saturating_sub(ext.len()));
        cleaned = format!("{}{}", stem.trim_end_matches(['.', ' ']), ext);
    }

    cleaned
}

fn home_dir_from_env() -> Option<PathBuf> {
    #[cfg(windows)]
    let raw = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let raw = std::env::var_os("HOME");
    raw.filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut anchored = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => {
                out.push(p.as_os_str());
                anchored = true;
            }
            Component::RootDir => {
                out.push(comp.as_os_str());
                anchored = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !anchored {
                    out.push("..");
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn resolve_against(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize_lexical(path)
    } else {
        normalize_lexical(&base.join(path))
    }
}

fn is_inside(child: &Path, parent: &Path) -> bool {
    child == parent || child.starts_with(parent)
}

fn canonicalize_best_effort(target: &Path) -> PathBuf {
    fs::canonicalize(target).unwrap_or_else(|_| normalize_lexical(target))
}

fn canonicalize_root_for_compare(absolute: &Path) -> PathBuf {
    let mut current: Option<&Path> = Some(absolute);
    while let Some(cur) = current {
        if let Ok(real_ancestor) = fs::canonicalize(cur) {
            if let Ok(tail) = absolute.strip_prefix(cur) {
                if !tail.as_os_str().is_empty() {
                    return normalize_lexical(&real_ancestor.join(tail));
                }
            }
            return real_ancestor;
        }
        current = cur.parent();
    }
    normalize_lexical(absolute)
}

fn parse_attachment_download_roots() -> Result<Vec<PathBuf>> {
    let raw = std::env::var("GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS").ok();
    let home = home_dir_from_env();
    parse_attachment_download_roots_from(raw.as_deref(), home.as_deref())
}

fn parse_attachment_download_roots_from(
    raw: Option<&str>,
    home: Option<&Path>,
) -> Result<Vec<PathBuf>> {
    let entries: Vec<&str> = raw
        .unwrap_or("")
        .split(PATH_DELIMITER)
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();

    if entries.is_empty() {
        return Err(Error::User(
            "Attachment downloads are disabled because GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS is not set. \
             Set it in the MCP server env to an absolute folder that only holds downloads, \
             delimited by \":\" (\";\" on Windows)."
                .to_string(),
        ));
    }

    let Some(home_path) = home.filter(|p| p.is_absolute()) else {
        return Err(Error::User(
            "Cannot determine home directory; refusing attachment downloads.".to_string(),
        ));
    };
    let real_home = canonicalize_best_effort(home_path);

    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let entry_path = Path::new(entry);
        if !entry_path.is_absolute() {
            return Err(Error::User(format!(
                "GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS entries must be absolute paths for attachment downloads, got \"{entry}\"."
            )));
        }
        let normalized = normalize_lexical(entry_path);
        let real_root = canonicalize_root_for_compare(&normalized);
        if is_inside(&real_home, &real_root) {
            return Err(Error::User(format!(
                "GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS entry \"{entry}\" contains the home directory, so a sender \
                 could write anywhere in it. List a folder that only holds downloads."
            )));
        }
        out.push(normalized);
    }

    Ok(out)
}

fn unsafe_segment_message(problem: &guards::SegmentProblem) -> String {
    format!(
        "savePath may not use \"{}\": it {}. Hidden files and folders such as .git or .npmrc, \
         and desktop.ini or autorun.inf, are refused because attachments are untrusted.",
        problem.segment, problem.problem
    )
}

fn confine_and_check_initial(
    raw_save_path: &str,
    overwrite: bool,
    roots: &[PathBuf],
) -> Result<(PathBuf, bool)> {
    let cwd = std::env::current_dir()
        .map_err(|e| Error::User(format!("Cannot determine current working directory: {e}")))?;
    let candidate = resolve_against(&cwd, Path::new(raw_save_path));
    let trailing_sep =
        raw_save_path.ends_with('/') || (cfg!(windows) && raw_save_path.ends_with('\\'));

    match guards::validate_download_path(&candidate, roots) {
        Ok(resolved) => {
            if trailing_sep && fs::metadata(&resolved).is_ok_and(|meta| !meta.is_dir()) {
                return Err(Error::User(format!(
                    "\"{}\" is not a directory.",
                    resolved.display()
                )));
            }
            let into_dir = trailing_sep || fs::metadata(&resolved).is_ok_and(|m| m.is_dir());
            if !into_dir {
                check_destination(&resolved, overwrite)?;
            }
            Ok((resolved, into_dir))
        }
        Err(err) => {
            let msg = err.to_string();
            if msg == "savePath must point to a file inside the allowed download directory, not the directory itself."
                || msg.ends_with(" is an existing directory.")
            {
                if let Some(problem) = guards::unsafe_segment_below_root(&candidate, roots) {
                    return Err(Error::User(unsafe_segment_message(&problem)));
                }
                return Ok((candidate, true));
            }
            if msg.starts_with("Refusing savePath ") && msg.contains(" because segment ") {
                if let Some(problem) = guards::unsafe_segment_below_root(&candidate, roots) {
                    return Err(Error::User(unsafe_segment_message(&problem)));
                }
                return Err(err);
            }
            Err(Error::User(BOUNDARY_MESSAGE.to_string()))
        }
    }
}

fn confine_file_target(target: &Path, roots: &[PathBuf]) -> Result<PathBuf> {
    match guards::validate_download_path(target, roots) {
        Ok(resolved) => Ok(resolved),
        Err(err) => {
            let msg = err.to_string();
            if msg.starts_with("Refusing savePath ") && msg.contains(" because segment ") {
                if let Some(problem) = guards::unsafe_segment_below_root(target, roots) {
                    return Err(Error::User(unsafe_segment_message(&problem)));
                }
                return Err(err);
            }
            if msg.ends_with(" is an existing directory.")
                || msg == "savePath must point to a file inside the allowed download directory, not the directory itself."
            {
                return Err(Error::User(format!("\"{}\" is a directory.", target.display())));
            }
            Err(Error::User(BOUNDARY_MESSAGE.to_string()))
        }
    }
}

fn check_destination(target: &Path, overwrite: bool) -> Result<()> {
    match fs::symlink_metadata(target) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(Error::User(format!(
            "Could not save the attachment ({}).",
            err.kind()
        ))),
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(Error::User(format!(
                    "\"{}\" is a symbolic link. Choose another savePath.",
                    target.display()
                )));
            }
            if meta.is_dir() {
                return Err(Error::User(format!(
                    "\"{}\" is a directory.",
                    target.display()
                )));
            }
            if !overwrite {
                return Err(Error::User(format!(
                    "\"{}\" already exists. Pass overwrite: true to replace it, or choose another savePath.",
                    target.display()
                )));
            }
            Ok(())
        }
    }
}

fn validate_and_strip_base64url(data: Option<&str>, reported_size: Option<u64>) -> Result<&str> {
    let Some(raw) = data.filter(|s| !s.is_empty()) else {
        if reported_size == Some(0) {
            return Ok("");
        }
        return Err(Error::User(
            "Gmail returned no data for this attachment.".to_string(),
        ));
    };

    let pad = if raw.ends_with("==") {
        2
    } else if raw.ends_with('=') {
        1
    } else {
        0
    };
    let unpadded = &raw[..raw.len() - pad];

    if !unpadded
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        || unpadded.len() % 4 == 1
    {
        return Err(Error::User(
            "Gmail returned attachment data that is not valid base64url.".to_string(),
        ));
    }

    if raw.len().saturating_mul(3) / 4 > ATTACHMENT_DOWNLOAD_BYTE_LIMIT + 2 {
        return Err(Error::User(format!(
            "Attachment is over the {ATTACHMENT_DOWNLOAD_BYTE_LIMIT}-byte limit and was not saved."
        )));
    }

    let rem = match unpadded.len() % 4 {
        0 => 0,
        2 => 1,
        3 => 2,
        _ => unreachable!(),
    };
    let decoded_len = (unpadded.len() / 4) * 3 + rem;
    if decoded_len > ATTACHMENT_DOWNLOAD_BYTE_LIMIT {
        return Err(Error::User(format!(
            "Attachment is over the {ATTACHMENT_DOWNLOAD_BYTE_LIMIT}-byte limit and was not saved."
        )));
    }

    Ok(unpadded)
}

fn mark_as_downloaded(target: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| format!("{:x}", d.as_secs()))
            .unwrap_or_else(|_| "0".to_string());
        let value = format!("0081;{stamp};google-docs-mcp;");
        std::process::Command::new("/usr/bin/xattr")
            .arg("-s")
            .arg("-w")
            .arg("com.apple.quarantine")
            .arg(&value)
            .arg(target)
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(windows)]
    {
        let mut ads_path = target.as_os_str().to_os_string();
        ads_path.push(":Zone.Identifier");
        std::fs::write(ads_path, "[ZoneTransfer]\r\nZoneId=3\r\n").is_ok()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = target;
        false
    }
}

fn map_io_save_error(err: &std::io::Error, target: &Path) -> Error {
    match err.kind() {
        std::io::ErrorKind::AlreadyExists => Error::User(format!(
            "\"{}\" already exists. Pass overwrite: true to replace it, or choose another savePath.",
            target.display()
        )),
        std::io::ErrorKind::IsADirectory => {
            Error::User(format!("\"{}\" is a directory.", target.display()))
        }
        _ => {
            #[cfg(unix)]
            if err.raw_os_error() == Some(libc::ELOOP) {
                return Error::User(format!(
                    "\"{}\" is a symbolic link. Choose another savePath.",
                    target.display()
                ));
            }
            Error::User(format!("Could not save the attachment ({}).", err.kind()))
        }
    }
}

fn map_stage_error(err: Error, target: &Path) -> Error {
    match err {
        Error::User(msg) => {
            if msg.contains("outside the allowed download")
                || msg.contains("broken or unreadable symlink")
                || msg.starts_with("Cannot inspect download path")
            {
                Error::User(BOUNDARY_MESSAGE.to_string())
            } else {
                Error::User(msg)
            }
        }
        Error::Io(io_err) => map_io_save_error(&io_err, target),
        other => other,
    }
}

fn stage_and_write_attachment(
    target: &Path,
    roots: &[PathBuf],
    overwrite: bool,
    unpadded_b64: &str,
) -> Result<(PathBuf, usize, bool)> {
    let mut staged = guards::StagedDownload::prepare(target, roots)
        .map_err(|err| map_stage_error(err, target))?;

    const CHUNK_B64_LEN: usize = 65_536;
    let mut decode_buf = Vec::with_capacity((CHUNK_B64_LEN / 4) * 3);
    let mut total_written: usize = 0;

    {
        let writer = staged.file_mut();
        for chunk in unpadded_b64.as_bytes().chunks(CHUNK_B64_LEN) {
            decode_buf.clear();
            URL_SAFE_NO_PAD
                .decode_vec(chunk, &mut decode_buf)
                .map_err(|_| {
                    Error::User(
                        "Gmail returned attachment data that is not valid base64url.".to_string(),
                    )
                })?;
            total_written += decode_buf.len();
            if total_written > ATTACHMENT_DOWNLOAD_BYTE_LIMIT {
                return Err(Error::User(format!(
                    "Attachment is over the {ATTACHMENT_DOWNLOAD_BYTE_LIMIT}-byte limit and was not saved."
                )));
            }
            writer
                .write_all(&decode_buf)
                .map_err(|e| map_io_save_error(&e, target))?;
        }
        writer.flush().map_err(|e| map_io_save_error(&e, target))?;
    }

    let marked = mark_as_downloaded(staged.part_path());
    check_destination(target, overwrite)?;
    let (saved_to, marked) = if overwrite {
        let saved_to = staged
            .commit()
            .map_err(|err| map_stage_error(err, target))?;
        (saved_to, marked)
    } else {
        let (saved_to, copied) = staged
            .commit_exclusive()
            .map_err(|err| map_stage_error(err, target))?;
        // A hard link keeps the metadata set on the staged file; a copied destination does not.
        let marked = if copied {
            mark_as_downloaded(&saved_to)
        } else {
            marked
        };
        (saved_to, marked)
    };

    Ok((saved_to, total_written, marked))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google::Endpoints;
    use serde_json::json;
    use tempfile::TempDir;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_ctx(server: &MockServer) -> Ctx {
        Ctx::with_token(Endpoints::mock(&server.uri()), "test-token")
    }

    fn b64url(bytes: &[u8]) -> String {
        URL_SAFE_NO_PAD.encode(bytes)
    }

    #[test]
    fn sanitize_attachment_filename_strips_unsafe_parts_and_truncates_utf8() {
        assert_eq!(sanitize_attachment_filename("", false), "attachment");
        assert_eq!(
            sanitize_attachment_filename("   ...  ", false),
            "attachment"
        );
        assert_eq!(sanitize_attachment_filename(".npmrc", false), "_npmrc");
        assert_eq!(
            sanitize_attachment_filename("..hidden.txt", false),
            "__hidden.txt"
        );
        assert_eq!(
            sanitize_attachment_filename("../../etc/passwd", false),
            "___.._etc_passwd"
        );
        assert_eq!(
            sanitize_attachment_filename("inv\u{202e}oice\u{200c}.pdf ", false),
            "inv_oice_.pdf"
        );
        assert_eq!(sanitize_attachment_filename("CON", false), "_CON");
        assert_eq!(sanitize_attachment_filename("nul.txt", false), "_nul.txt");
        assert_eq!(
            sanitize_attachment_filename("desktop.ini", false),
            "_desktop.ini"
        );
        assert_eq!(
            sanitize_attachment_filename("AUTORUN.INF", false),
            "_AUTORUN.INF"
        );
        assert_eq!(
            sanitize_attachment_filename("Report~1.pdf", true),
            "Report_1.pdf"
        );
        assert_eq!(
            sanitize_attachment_filename("Report~1.pdf", false),
            "Report~1.pdf"
        );

        let long_name = format!("{}.pdf", "日".repeat(80));
        let sanitized = sanitize_attachment_filename(&long_name, false);
        assert!(sanitized.len() <= MAX_FILENAME_BYTES);
        assert!(sanitized.ends_with(".pdf"));
    }

    #[test]
    fn parse_attachment_download_roots_fails_closed_and_rejects_home() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home").join("example-user");
        let dedicated = home.join("downloads");
        fs::create_dir_all(&dedicated).unwrap();

        assert!(parse_attachment_download_roots_from(None, Some(&home)).is_err());
        assert!(parse_attachment_download_roots_from(Some("  "), Some(&home)).is_err());
        assert!(parse_attachment_download_roots_from(Some("relative/dir"), Some(&home)).is_err());
        assert!(
            parse_attachment_download_roots_from(Some(dedicated.to_str().unwrap()), None).is_err()
        );
        assert!(
            parse_attachment_download_roots_from(Some(home.to_str().unwrap()), Some(&home))
                .is_err()
        );
        assert!(parse_attachment_download_roots_from(
            Some(tmp.path().to_str().unwrap()),
            Some(&home)
        )
        .is_err());

        let ok =
            parse_attachment_download_roots_from(Some(dedicated.to_str().unwrap()), Some(&home))
                .unwrap();
        assert_eq!(ok, vec![normalize_lexical(&dedicated)]);
    }

    #[test]
    fn validate_and_strip_base64url_checks_syntax_and_cap() {
        assert_eq!(validate_and_strip_base64url(None, Some(0)).unwrap(), "");
        assert_eq!(validate_and_strip_base64url(Some(""), Some(0)).unwrap(), "");
        assert!(validate_and_strip_base64url(None, Some(5)).is_err());
        assert!(validate_and_strip_base64url(None, None).is_err());

        assert_eq!(
            validate_and_strip_base64url(Some("SGVsbG8="), None).unwrap(),
            "SGVsbG8"
        );
        assert_eq!(
            validate_and_strip_base64url(Some("YQ=="), None).unwrap(),
            "YQ"
        );
        assert!(validate_and_strip_base64url(Some("A"), None).is_err());
        assert!(validate_and_strip_base64url(Some("A=="), None).is_err());
        assert!(validate_and_strip_base64url(Some("abc+def/"), None).is_err());
        assert!(validate_and_strip_base64url(Some("==="), None).is_err());

        let too_large_len = ((ATTACHMENT_DOWNLOAD_BYTE_LIMIT + 3) / 3) * 4;
        let oversized = "A".repeat(too_large_len);
        let err = validate_and_strip_base64url(Some(&oversized), None).unwrap_err();
        assert!(err.to_string().contains("byte limit"));
    }

    #[tokio::test]
    async fn download_message_attachment_validates_args_and_transport() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let save = root.join("file.txt").to_string_lossy().into_owned();

        // Unknown field rejected by deny_unknown_fields.
        assert!(download_message_attachment(
            &ctx,
            json!({
                "messageId": "m1",
                "partId": "2",
                "savePath": &save,
                "extra": true
            })
        )
        .await
        .is_err());

        // httpStream mode refused before any API call.
        let parsed: DownloadMessageAttachmentArgs = serde_json::from_value(json!({
            "messageId": "m1",
            "partId": "2",
            "savePath": &save
        }))
        .unwrap();
        let err = download_message_attachment_inner(
            &ctx,
            parsed,
            Some(std::slice::from_ref(&root)),
            Some("httpStream"),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("httpStream"));

        for bad_id in ["", ".", ".."] {
            let parsed: DownloadMessageAttachmentArgs = serde_json::from_value(json!({
                "messageId": bad_id,
                "partId": "2",
                "savePath": &save
            }))
            .unwrap();
            assert!(download_message_attachment_inner(
                &ctx,
                parsed,
                Some(std::slice::from_ref(&root)),
                Some("stdio")
            )
            .await
            .is_err());
        }

        // Neither partId nor attachmentId.
        let parsed: DownloadMessageAttachmentArgs = serde_json::from_value(json!({
            "messageId": "m1",
            "savePath": &save
        }))
        .unwrap();
        assert!(download_message_attachment_inner(
            &ctx,
            parsed,
            Some(std::slice::from_ref(&root)),
            Some("stdio")
        )
        .await
        .is_err());

        // Empty partId or dot-segment attachmentId.
        for payload in [
            json!({ "messageId": "m1", "partId": "", "savePath": &save }),
            json!({ "messageId": "m1", "attachmentId": "", "savePath": &save }),
            json!({ "messageId": "m1", "attachmentId": "..", "savePath": &save }),
            json!({ "messageId": "m1", "partId": "2", "savePath": "" }),
        ] {
            let parsed: DownloadMessageAttachmentArgs = serde_json::from_value(payload).unwrap();
            assert!(download_message_attachment_inner(
                &ctx,
                parsed,
                Some(std::slice::from_ref(&root)),
                Some("stdio")
            )
            .await
            .is_err());
        }
    }

    #[tokio::test]
    async fn download_message_attachment_rejects_unsafe_paths_without_api_calls() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let ctx = mock_ctx(&server);
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("downloads");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let outside_file = outside.join("secret.txt");
        fs::write(&outside_file, b"keep").unwrap();

        // Outside root: rejected without leaking resolved paths.
        let args: DownloadMessageAttachmentArgs = serde_json::from_value(json!({
            "messageId": "m1",
            "partId": "2",
            "savePath": outside_file.to_string_lossy()
        }))
        .unwrap();
        let err = download_message_attachment_inner(
            &ctx,
            args,
            Some(std::slice::from_ref(&root)),
            Some("stdio"),
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), BOUNDARY_MESSAGE);
        assert_eq!(fs::read(&outside_file).unwrap(), b"keep");

        // Hidden segment / desktop.ini / invisible char rejected before touching disk.
        for bad_target in [
            root.join(".git").join("hooks").join("pre-commit"),
            root.join("desktop.ini"),
            root.join("sub").join("bad\u{200c}.txt"),
        ] {
            let args: DownloadMessageAttachmentArgs = serde_json::from_value(json!({
                "messageId": "m1",
                "partId": "2",
                "savePath": bad_target.to_string_lossy()
            }))
            .unwrap();
            assert!(download_message_attachment_inner(
                &ctx,
                args,
                Some(std::slice::from_ref(&root)),
                Some("stdio")
            )
            .await
            .is_err());
        }
        assert!(!root.join(".git").exists());
        assert!(!root.join("sub").exists());

        // Existing destination without overwrite=true rejected.
        let existing = root.join("already.txt");
        fs::write(&existing, b"original").unwrap();
        let args: DownloadMessageAttachmentArgs = serde_json::from_value(json!({
            "messageId": "m1",
            "partId": "2",
            "savePath": existing.to_string_lossy()
        }))
        .unwrap();
        let err = download_message_attachment_inner(
            &ctx,
            args,
            Some(std::slice::from_ref(&root)),
            Some("stdio"),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("already exists"));
        assert_eq!(fs::read(&existing).unwrap(), b"original");

        // Symlink at destination rejected even when overwrite=true.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = root.join("link.txt");
            symlink(&existing, &link).unwrap();
            let args: DownloadMessageAttachmentArgs = serde_json::from_value(json!({
                "messageId": "m1",
                "partId": "2",
                "savePath": link.to_string_lossy(),
                "overwrite": true
            }))
            .unwrap();
            let err = download_message_attachment_inner(
                &ctx,
                args,
                Some(std::slice::from_ref(&root)),
                Some("stdio"),
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains("symbolic link"));
        }
    }

    #[tokio::test]
    async fn download_message_attachment_happy_path_directory_and_overwrite() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);
        let payload_bytes = b"Invoice #42 from example.com\nTotal: $100\n";

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/msg-1"))
            .and(header("authorization", "Bearer test-token"))
            .and(query_param("format", "full"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg-1",
                "payload": {
                    "mimeType": "multipart/mixed",
                    "parts": [
                        {
                            "partId": "1",
                            "mimeType": "text/plain",
                            "body": { "data": b64url(b"See attached") }
                        },
                        {
                            "partId": "2",
                            "filename": "../.evil/invoice?.pdf",
                            "mimeType": "application/pdf",
                            "body": {
                                "attachmentId": "att-fresh-1",
                                "size": payload_bytes.len()
                            }
                        }
                    ]
                }
            })))
            .expect(2)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(
                "/gmail/v1/users/me/messages/msg-1/attachments/att-fresh-1",
            ))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "size": payload_bytes.len(),
                "data": b64url(payload_bytes)
            })))
            .expect(2)
            .mount(&server)
            .await;

        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();

        // 1. Save into root directory using sanitized attachment filename.
        let args_dir: DownloadMessageAttachmentArgs = serde_json::from_value(json!({
            "messageId": "msg-1",
            "partId": "2",
            "savePath": root.to_string_lossy()
        }))
        .unwrap();
        let out_dir = download_message_attachment_inner(
            &ctx,
            args_dir,
            Some(std::slice::from_ref(&root)),
            Some("stdio"),
        )
        .await
        .unwrap();

        let parsed_dir: Value = serde_json::from_str(&out_dir).unwrap();
        let expected_filename = "___.evil_invoice_.pdf";
        let expected_path = root.join(expected_filename);
        assert_eq!(
            parsed_dir["savedTo"],
            expected_path.to_string_lossy().as_ref()
        );
        assert_eq!(parsed_dir["filename"], expected_filename);
        assert_eq!(parsed_dir["mimeType"], "application/pdf");
        assert_eq!(parsed_dir["sizeBytes"], payload_bytes.len());
        assert_eq!(fs::read(&expected_path).unwrap(), payload_bytes);

        // Verify JSON key order matches original.
        let obj = parsed_dir.as_object().unwrap();
        let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "savedTo",
                "filename",
                "mimeType",
                "sizeBytes",
                "markedAsDownloaded"
            ]
        );

        // 2. Save to explicit file path with overwrite=true.
        let explicit = root.join("sub").join("custom.pdf");
        fs::create_dir_all(explicit.parent().unwrap()).unwrap();
        fs::write(&explicit, b"old data").unwrap();

        let args_file: DownloadMessageAttachmentArgs = serde_json::from_value(json!({
            "messageId": "msg-1",
            "partId": "2",
            "savePath": explicit.to_string_lossy(),
            "overwrite": true
        }))
        .unwrap();
        let out_file = download_message_attachment_inner(
            &ctx,
            args_file,
            Some(std::slice::from_ref(&root)),
            Some("stdio"),
        )
        .await
        .unwrap();
        let parsed_file: Value = serde_json::from_str(&out_file).unwrap();
        assert_eq!(parsed_file["filename"], "custom.pdf");
        assert_eq!(fs::read(&explicit).unwrap(), payload_bytes);

        // No .part leftovers in either directory.
        for dir in [&root, &root.join("sub")] {
            for entry in fs::read_dir(dir).unwrap() {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                assert!(!name.ends_with(".part"), "unexpected part file {name}");
            }
        }
    }

    #[tokio::test]
    async fn download_message_attachment_handles_attachment_id_fallback_and_errors() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();

        // Message does not have attachmentId "att-stale" (Gmail rotated it).
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/msg-rot"))
            .and(query_param("format", "full"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg-rot",
                "payload": {
                    "parts": [{
                        "partId": "2",
                        "filename": "report.txt",
                        "mimeType": "text/plain",
                        "body": { "attachmentId": "att-new", "size": 5 }
                    }]
                }
            })))
            .mount(&server)
            .await;

        // Saving into a directory without matching part fails cleanly.
        let dir_args: DownloadMessageAttachmentArgs = serde_json::from_value(json!({
            "messageId": "msg-rot",
            "attachmentId": "att-stale",
            "savePath": root.to_string_lossy()
        }))
        .unwrap();
        let err = download_message_attachment_inner(
            &ctx,
            dir_args,
            Some(std::slice::from_ref(&root)),
            Some("stdio"),
        )
        .await
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("Could not match attachmentId to a file name"));

        // Saving to explicit file path still fetches the given attachmentId and defaults mimeType.
        Mock::given(method("GET"))
            .and(path(
                "/gmail/v1/users/me/messages/msg-rot/attachments/att-stale",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "size": 5,
                "data": b64url(b"hello")
            })))
            .expect(1)
            .mount(&server)
            .await;

        let explicit = root.join("explicit.bin");
        let file_args: DownloadMessageAttachmentArgs = serde_json::from_value(json!({
            "messageId": "msg-rot",
            "attachmentId": "att-stale",
            "savePath": explicit.to_string_lossy()
        }))
        .unwrap();
        let out = download_message_attachment_inner(
            &ctx,
            file_args,
            Some(std::slice::from_ref(&root)),
            Some("stdio"),
        )
        .await
        .unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["mimeType"], "application/octet-stream");
        assert_eq!(fs::read(&explicit).unwrap(), b"hello");

        // 404 and 403 mapping.
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/msg-404"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": { "message": "Not found" }
            })))
            .mount(&server)
            .await;
        let args_404: DownloadMessageAttachmentArgs = serde_json::from_value(json!({
            "messageId": "msg-404",
            "partId": "2",
            "savePath": root.join("a.txt").to_string_lossy()
        }))
        .unwrap();
        let err_404 = download_message_attachment_inner(
            &ctx,
            args_404,
            Some(std::slice::from_ref(&root)),
            Some("stdio"),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err_404.to_string(),
            "Gmail message or attachment not found (message ID: msg-404)."
        );

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/msg-403"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": { "message": "Forbidden" }
            })))
            .mount(&server)
            .await;
        let args_403: DownloadMessageAttachmentArgs = serde_json::from_value(json!({
            "messageId": "msg-403",
            "partId": "2",
            "savePath": root.join("b.txt").to_string_lossy()
        }))
        .unwrap();
        let err_403 = download_message_attachment_inner(
            &ctx,
            args_403,
            Some(std::slice::from_ref(&root)),
            Some("stdio"),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err_403.to_string(),
            "Permission denied. Confirm the gmail.modify scope was granted."
        );
    }

    #[tokio::test]
    async fn download_message_attachment_rejects_oversized_part_and_bad_data_cleanly() {
        let server = MockServer::start().await;
        let ctx = mock_ctx(&server);
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();

        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/msg-big"))
            .and(query_param("format", "full"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg-big",
                "payload": {
                    "parts": [
                        {
                            "partId": "2",
                            "filename": "huge.bin",
                            "mimeType": "application/octet-stream",
                            "body": {
                                "attachmentId": "att-huge",
                                "size": ATTACHMENT_DOWNLOAD_BYTE_LIMIT + 1
                            }
                        },
                        {
                            "partId": "3",
                            "filename": "corrupt.bin",
                            "mimeType": "application/octet-stream",
                            "body": {
                                "attachmentId": "att-bad-b64",
                                "size": 4
                            }
                        }
                    ]
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(
                "/gmail/v1/users/me/messages/msg-big/attachments/att-bad-b64",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "size": 4,
                "data": "not*valid!b64"
            })))
            .mount(&server)
            .await;

        let big_args: DownloadMessageAttachmentArgs = serde_json::from_value(json!({
            "messageId": "msg-big",
            "partId": "2",
            "savePath": root.join("huge.bin").to_string_lossy()
        }))
        .unwrap();
        let err_big = download_message_attachment_inner(
            &ctx,
            big_args,
            Some(std::slice::from_ref(&root)),
            Some("stdio"),
        )
        .await
        .unwrap_err();
        assert!(err_big.to_string().contains("byte limit"));

        let target = root.join("keep.bin");
        fs::write(&target, b"existing").unwrap();
        let bad_args: DownloadMessageAttachmentArgs = serde_json::from_value(json!({
            "messageId": "msg-big",
            "partId": "3",
            "savePath": target.to_string_lossy(),
            "overwrite": true
        }))
        .unwrap();
        let err_bad = download_message_attachment_inner(
            &ctx,
            bad_args,
            Some(std::slice::from_ref(&root)),
            Some("stdio"),
        )
        .await
        .unwrap_err();
        assert!(err_bad.to_string().contains("not valid base64url"));
        assert_eq!(fs::read(&target).unwrap(), b"existing");
    }
}
