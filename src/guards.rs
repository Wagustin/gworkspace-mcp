//! Path and attachment validation guards with stricter path and header validation.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use crate::error::{Error, Result};
use crate::util::rand_hex;

/// Maximum combined raw attachment size per Gmail message (bytes).
/// Base64 (+4/3) plus 76-char CRLF wrapping stays under Gmail's 25 MB limit.
pub const ATTACHMENT_BYTE_LIMIT: usize = 18_000_000;

const PATH_DELIMITER: char = if cfg!(windows) { ';' } else { ':' };

/// A loaded Gmail attachment validated against `GMAIL_ATTACHMENT_ROOTS` and size caps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedAttachment {
    pub filename: String,
    pub content: Vec<u8>,
}

/// Description of an unsafe path segment found below an allowed download root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentProblem {
    pub segment: String,
    pub problem: &'static str,
}

/// An atomic staged download writing to `<dir>/.gwmcp-<rand>.part` with
/// `O_CREAT | O_EXCL | O_NOFOLLOW` and renaming to the validated destination on [`Self::commit`],
/// or publishing it without replacing an existing entry on [`Self::commit_exclusive`].
/// If dropped without committing, only the `.part` file is removed.
#[derive(Debug)]
pub struct StagedDownload {
    dest_path: PathBuf,
    part_path: PathBuf,
    file: Option<File>,
    committed: bool,
}

impl StagedDownload {
    /// Validates `save_path` against `roots` before touching the filesystem, creates missing
    /// parent directories, re-verifies the parent remains inside `roots`, and opens a unique
    /// `.gwmcp-<rand>.part` file with `O_CREAT | O_EXCL | O_NOFOLLOW`.
    pub fn prepare(save_path: &Path, roots: &[PathBuf]) -> Result<Self> {
        let cwd = std::env::current_dir()
            .map_err(|e| Error::User(format!("Cannot determine current working directory: {e}")))?;
        Self::prepare_with_cwd(save_path, roots, &cwd)
    }

    fn prepare_with_cwd(save_path: &Path, roots: &[PathBuf], cwd: &Path) -> Result<Self> {
        let resolved_dest = validate_download_path_with_cwd(save_path, roots, cwd)?;
        let parent = resolved_dest.parent().ok_or_else(|| {
            Error::User(format!(
                "savePath \"{}\" has no parent directory.",
                save_path.display()
            ))
        })?;

        fs::create_dir_all(parent)?;

        // Re-verify parent after directory creation to defeat symlink swaps.
        let real_parent = fs::canonicalize(parent).map_err(|e| {
            Error::User(format!(
                "Cannot resolve download directory \"{}\": {e}",
                parent.display()
            ))
        })?;
        let real_roots: Vec<PathBuf> = roots
            .iter()
            .map(|r| canonicalize_root_for_compare(&resolve_against(cwd, r)))
            .collect();
        if !real_roots.iter().any(|r| is_inside(&real_parent, r)) {
            return Err(Error::User(format!(
                "savePath directory \"{}\" resolved outside the allowed download roots.",
                parent.display()
            )));
        }
        if let Some(problem) =
            unsafe_segment_below_root_with_cwd(&resolved_dest, roots, cwd, cfg!(windows))
        {
            return Err(Error::User(format!(
                "Refusing savePath \"{}\" because segment \"{}\" {}.",
                save_path.display(),
                problem.segment,
                problem.problem
            )));
        }

        let part_name = format!(".gwmcp-{}.part", rand_hex(12));
        let part_path = parent.join(part_name);

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts.open(&part_path)?;

        Ok(Self {
            dest_path: resolved_dest,
            part_path,
            file: Some(file),
            committed: false,
        })
    }

    /// Mutable reference to the open `.part` file handle for streaming writes.
    pub fn file_mut(&mut self) -> &mut File {
        self.file
            .as_mut()
            .expect("StagedDownload file handle is open until commit")
    }

    /// The validated final destination path.
    pub fn dest_path(&self) -> &Path {
        &self.dest_path
    }

    /// The temporary `.gwmcp-<rand>.part` file path.
    pub fn part_path(&self) -> &Path {
        &self.part_path
    }

    /// Closes the temporary file and atomically renames it to the destination path.
    pub fn commit(mut self) -> Result<PathBuf> {
        drop(self.file.take());
        if fs::symlink_metadata(&self.dest_path).is_ok_and(|meta| meta.is_dir()) {
            return Err(Error::User(format!(
                "savePath \"{}\" is an existing directory.",
                self.dest_path.display()
            )));
        }
        fs::rename(&self.part_path, &self.dest_path)?;
        self.committed = true;
        Ok(self.dest_path.clone())
    }

    /// Closes the temporary file and publishes it at the destination without ever replacing an
    /// existing entry. `link(2)` fails with `EEXIST` instead of overwriting, which closes the
    /// window between an earlier existence check and the commit.
    ///
    /// Returns `true` when the destination had to be created by copying because the filesystem
    /// does not support hard links.
    pub fn commit_exclusive(mut self) -> Result<(PathBuf, bool)> {
        drop(self.file.take());
        if fs::symlink_metadata(&self.dest_path).is_ok_and(|meta| meta.is_dir()) {
            return Err(Error::User(format!(
                "savePath \"{}\" is an existing directory.",
                self.dest_path.display()
            )));
        }
        match fs::hard_link(&self.part_path, &self.dest_path) {
            Ok(()) => {
                if fs::remove_file(&self.part_path).is_ok() {
                    self.committed = true;
                }
                Ok((self.dest_path.clone(), false))
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => Err(err.into()),
            Err(_) => {
                self.copy_into_new_destination()?;
                self.committed = true;
                Ok((self.dest_path.clone(), true))
            }
        }
    }

    fn copy_into_new_destination(&self) -> std::io::Result<()> {
        let mut part = File::open(&self.part_path)?;
        self.copy_reader_into_new_destination(&mut part)?;
        fs::remove_file(&self.part_path)
    }

    fn copy_reader_into_new_destination(&self, part: &mut impl Read) -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let mut dest = opts.open(&self.dest_path)?;
        let copy_res = std::io::copy(part, &mut dest).and_then(|_| dest.sync_all());
        drop(dest);
        if let Err(err) = copy_res {
            let _ = fs::remove_file(&self.dest_path);
            return Err(err);
        }
        Ok(())
    }
}

impl Drop for StagedDownload {
    fn drop(&mut self) {
        if !self.committed {
            drop(self.file.take());
            let _ = fs::remove_file(&self.part_path);
        }
    }
}

/// Convenience wrapper for [`StagedDownload::prepare`].
pub fn prepare_download(save_path: &Path, roots: &[PathBuf]) -> Result<StagedDownload> {
    StagedDownload::prepare(save_path, roots)
}

pub fn home_dir_from_env() -> Option<PathBuf> {
    #[cfg(windows)]
    let raw = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let raw = std::env::var_os("HOME");
    raw.filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn check_root_excludes_home(
    dir: &Path,
    home: Option<&Path>,
) -> std::result::Result<PathBuf, &'static str> {
    let dir_resolved = normalize_lexical(dir);
    let Some(home_path) = home.filter(|p| p.is_absolute()) else {
        return Err("missing_home");
    };

    let real_home = canonicalize_best_effort(home_path);
    let real_dir = canonicalize_best_effort(&dir_resolved);
    if is_inside(&real_home, &real_dir) {
        return Err("contains_home");
    }
    Ok(dir_resolved)
}

/// Ensures `base_dir` does not equal or contain `$HOME`, failing closed if `$HOME` cannot be determined.
pub fn ensure_dir_not_home(base_dir: &Path) -> Result<PathBuf> {
    let home = home_dir_from_env();
    ensure_dir_not_home_with(base_dir, home.as_deref())
}

/// Testable helper for [`ensure_dir_not_home`] with an explicit `home` directory.
pub fn ensure_dir_not_home_with(base_dir: &Path, home: Option<&Path>) -> Result<PathBuf> {
    match check_root_excludes_home(base_dir, home) {
        Ok(resolved) => Ok(resolved),
        Err("missing_home") => Err(Error::User(
            "HOME could not be determined; refusing to use working directory as local file root."
                .to_string(),
        )),
        Err(_) => Err(Error::User(format!(
            "Refusing to use working directory \"{}\" as local file root because it contains the home directory.",
            normalize_lexical(base_dir).display()
        ))),
    }
}

/// Lexically normalizes `.` and `..` components without touching the filesystem.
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

fn component_eq(a: Component<'_>, b: Component<'_>, case_insensitive: bool) -> bool {
    if !case_insensitive {
        return a == b;
    }
    match (a, b) {
        (Component::Prefix(pa), Component::Prefix(pb)) => pa
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&pb.as_os_str().to_string_lossy()),
        (Component::Normal(sa), Component::Normal(sb)) => match (sa.to_str(), sb.to_str()) {
            (Some(a_str), Some(b_str)) => {
                a_str.eq_ignore_ascii_case(b_str)
                    || ((!a_str.is_ascii() || !b_str.is_ascii())
                        && a_str.to_lowercase() == b_str.to_lowercase())
            }
            _ => sa == sb,
        },
        _ => a == b,
    }
}

fn strip_prefix_components<'a>(
    path: &'a Path,
    base: &Path,
    case_insensitive: bool,
) -> Option<Vec<Component<'a>>> {
    if !case_insensitive {
        return path
            .strip_prefix(base)
            .ok()
            .map(|rel| rel.components().collect());
    }
    let mut path_comps = path.components();
    for base_comp in base.components() {
        let path_comp = path_comps.next()?;
        if !component_eq(path_comp, base_comp, true) {
            return None;
        }
    }
    Some(path_comps.collect())
}

fn paths_equal_with_case(a: &Path, b: &Path, case_insensitive: bool) -> bool {
    if !case_insensitive {
        return a == b;
    }
    strip_prefix_components(a, b, true).is_some_and(|tail| tail.is_empty())
}

fn is_inside_with_case(child: &Path, parent: &Path, case_insensitive: bool) -> bool {
    if !case_insensitive {
        return child == parent || child.starts_with(parent);
    }
    strip_prefix_components(child, parent, true).is_some()
}

/// Returns `true` if `child` equals `parent` or lies strictly beneath `parent`.
fn is_inside(child: &Path, parent: &Path) -> bool {
    is_inside_with_case(child, parent, cfg!(windows))
}

fn canonicalize_best_effort(target: &Path) -> PathBuf {
    fs::canonicalize(target).unwrap_or_else(|_| normalize_lexical(target))
}

/// Canonicalizes a root path, resolving its deepest existing ancestor when the leaf does not exist yet.
fn canonicalize_root_for_compare(absolute: &Path) -> PathBuf {
    let mut current: Option<&Path> = Some(absolute);
    while let Some(cur) = current {
        if let Ok(real_ancestor) = fs::canonicalize(cur) {
            let tail = absolute.strip_prefix(cur).unwrap_or_else(|_| Path::new(""));
            return if tail.as_os_str().is_empty() {
                real_ancestor
            } else {
                normalize_lexical(&real_ancestor.join(tail))
            };
        }
        current = cur.parent();
    }
    normalize_lexical(absolute)
}

/// Canonicalizes a download destination by resolving its deepest existing ancestor on disk
/// and re-attaching the remaining non-existent tail. Rejects broken symlinks and unreadable parents.
fn canonicalize_download_target(absolute: &Path) -> Result<PathBuf> {
    let mut current: Option<&Path> = Some(absolute);
    while let Some(cur) = current {
        match fs::symlink_metadata(cur) {
            Ok(meta) => match fs::canonicalize(cur) {
                Ok(real_ancestor) => {
                    let tail = absolute.strip_prefix(cur).unwrap_or_else(|_| Path::new(""));
                    return Ok(if tail.as_os_str().is_empty() {
                        real_ancestor
                    } else {
                        normalize_lexical(&real_ancestor.join(tail))
                    });
                }
                Err(err) => {
                    if meta.file_type().is_symlink() {
                        return Err(Error::User(format!(
                            "savePath \"{}\" traverses a broken or unreadable symlink.",
                            absolute.display()
                        )));
                    }
                    return Err(Error::User(format!(
                        "Cannot inspect download path \"{}\": {err}",
                        absolute.display()
                    )));
                }
            },
            Err(err) if err.kind() == ErrorKind::NotFound => {
                current = cur.parent();
            }
            Err(err) => {
                return Err(Error::User(format!(
                    "Cannot inspect download path \"{}\": {err}",
                    absolute.display()
                )));
            }
        }
    }
    Ok(absolute.to_path_buf())
}

/// Parses `GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS` (platform-delimited list of directories).
/// When unset or empty, defaults to `cwd`, rejecting `cwd` if it contains `$HOME` (or if `$HOME`
/// cannot be determined).
pub fn parse_download_roots() -> Result<Vec<PathBuf>> {
    let raw = std::env::var("GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS").ok();
    let cwd = std::env::current_dir()
        .map_err(|e| Error::User(format!("Cannot determine current working directory: {e}")))?;
    let home = home_dir_from_env();
    parse_download_roots_from(raw.as_deref(), &cwd, home.as_deref())
}

fn parse_download_roots_from(
    raw: Option<&str>,
    cwd: &Path,
    home: Option<&Path>,
) -> Result<Vec<PathBuf>> {
    let cwd_resolved = normalize_lexical(cwd);
    let entries: Vec<PathBuf> = raw
        .unwrap_or("")
        .split(PATH_DELIMITER)
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| resolve_against(&cwd_resolved, Path::new(entry)))
        .collect();

    if !entries.is_empty() {
        return Ok(entries);
    }

    match check_root_excludes_home(&cwd_resolved, home) {
        Ok(resolved) => Ok(vec![resolved]),
        Err("missing_home") => Err(Error::User(
            "GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS is not set and HOME could not be determined; \
             refusing default download root. Set GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS explicitly."
                .to_string(),
        )),
        Err(_) => Err(Error::User(format!(
            "Refusing to use current working directory \"{}\" as download root because it contains the home directory. \
             Set GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS to allow a dedicated download directory.",
            cwd_resolved.display()
        ))),
    }
}

fn has_invisible_char(segment: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"[\p{Cf}\p{Zl}\p{Zp}]").expect("valid invisible character regex")
    });
    re.is_match(segment)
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

/// Returns `true` if `segment` has the shape of a Windows 8.3 short name (e.g. `GIT~1`, `REPORT~1.PDF`).
pub fn looks_like_short_name(segment: &str) -> bool {
    let base = match segment.split_once('.') {
        Some((b, e)) => {
            if e.contains('.') || e.is_empty() || e.chars().count() > 3 {
                return false;
            }
            b
        }
        None => segment,
    };
    let base_len = base.chars().count();
    if base_len == 0 || base_len > 8 {
        return false;
    }
    match base.rsplit_once('~') {
        Some((_, digits)) => !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

fn segment_problem(segment: &str, is_windows: bool) -> Option<&'static str> {
    if has_invisible_char(segment) {
        return Some("contains an invisible character");
    }
    if segment.starts_with('.') {
        return Some("is hidden (starts with \".\")");
    }
    if segment.eq_ignore_ascii_case("desktop.ini") || segment.eq_ignore_ascii_case("autorun.inf") {
        return Some("is a file Windows Explorer reads as configuration");
    }
    if is_windows {
        if segment.contains(':') {
            return Some("names an alternate data stream");
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            return Some("ends in a dot or space, which Windows drops");
        }
        if looks_like_short_name(segment) {
            return Some("looks like an 8.3 short name");
        }
        if is_windows_device(segment) {
            return Some("is a Windows device name");
        }
    }
    None
}

fn deepest_matching_root<'a>(
    target: &Path,
    candidates: &'a [PathBuf],
    case_insensitive: bool,
) -> Option<&'a PathBuf> {
    candidates
        .iter()
        .filter(|r| is_inside_with_case(target, r, case_insensitive))
        .max_by_key(|r| r.as_os_str().len())
}

/// Checks path segments below the deepest matching allowed root for hidden files,
/// invisible Unicode characters, Windows configuration files, and (on Windows) device/short names.
pub fn unsafe_segment_below_root(save_path: &Path, roots: &[PathBuf]) -> Option<SegmentProblem> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    unsafe_segment_below_root_with_cwd(save_path, roots, &cwd, cfg!(windows))
}

fn unsafe_segment_below_root_with_cwd(
    save_path: &Path,
    roots: &[PathBuf],
    cwd: &Path,
    is_windows: bool,
) -> Option<SegmentProblem> {
    let literal_target = resolve_against(cwd, save_path);
    let real_target = canonicalize_download_target(&literal_target).ok()?;

    let literal_roots: Vec<PathBuf> = roots.iter().map(|r| resolve_against(cwd, r)).collect();
    let real_roots: Vec<PathBuf> = literal_roots
        .iter()
        .map(|r| canonicalize_root_for_compare(r))
        .collect();

    let real_root = deepest_matching_root(&real_target, &real_roots, is_windows)?;
    let literal_root = deepest_matching_root(&literal_target, &literal_roots, is_windows);

    let mut tails = Vec::with_capacity(2);
    if let Some(t) = strip_prefix_components(&real_target, real_root, is_windows) {
        tails.push(t);
    }
    if let Some(t) =
        literal_root.and_then(|lr| strip_prefix_components(&literal_target, lr, is_windows))
    {
        tails.push(t);
    }

    for tail in tails {
        for comp in tail {
            if let Component::Normal(seg_os) = comp {
                let seg = seg_os.to_string_lossy();
                if let Some(problem) = segment_problem(&seg, is_windows) {
                    return Some(SegmentProblem {
                        segment: seg.into_owned(),
                        problem,
                    });
                }
            }
        }
    }
    None
}

/// Validates a download `save_path` against `roots` without creating directories or files.
/// Resolves symlinks on existing ancestors, rejects escapes and unsafe segments below root,
/// and returns the resolved literal path on success.
pub fn validate_download_path(save_path: &Path, roots: &[PathBuf]) -> Result<PathBuf> {
    let cwd = std::env::current_dir()
        .map_err(|e| Error::User(format!("Cannot determine current working directory: {e}")))?;
    validate_download_path_with_cwd(save_path, roots, &cwd)
}

fn validate_download_path_with_cwd(
    save_path: &Path,
    roots: &[PathBuf],
    cwd: &Path,
) -> Result<PathBuf> {
    validate_download_path_with_case(save_path, roots, cwd, cfg!(windows))
}

fn validate_download_path_with_case(
    save_path: &Path,
    roots: &[PathBuf],
    cwd: &Path,
    is_windows: bool,
) -> Result<PathBuf> {
    if roots.is_empty() {
        return Err(Error::User(
            "No allowed download roots are configured.".to_string(),
        ));
    }
    if save_path.as_os_str().is_empty() {
        return Err(Error::User("savePath must not be empty.".to_string()));
    }

    let literal_target = resolve_against(cwd, save_path);
    let real_target = canonicalize_download_target(&literal_target)?;
    let real_roots: Vec<PathBuf> = roots
        .iter()
        .map(|r| canonicalize_root_for_compare(&resolve_against(cwd, r)))
        .collect();

    if !real_roots
        .iter()
        .any(|root| is_inside_with_case(&real_target, root, is_windows))
    {
        let formatted_roots = real_roots
            .iter()
            .map(|r| format!("\"{}\"", r.display()))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(Error::User(format!(
            "savePath must stay inside the allowed download directory. \"{}\" resolves to \"{}\", \
             which is outside {}. Pass a path inside that directory, or set GOOGLE_DOCS_MCP_DOWNLOAD_ROOTS to allow another one.",
            save_path.display(),
            real_target.display(),
            formatted_roots
        )));
    }

    if real_roots
        .iter()
        .any(|root| paths_equal_with_case(root, &real_target, is_windows))
    {
        return Err(Error::User(
            "savePath must point to a file inside the allowed download directory, not the directory itself."
                .to_string(),
        ));
    }

    if fs::symlink_metadata(&literal_target).is_ok_and(|meta| meta.is_dir()) {
        return Err(Error::User(format!(
            "savePath \"{}\" is an existing directory.",
            save_path.display()
        )));
    }

    if let Some(problem) =
        unsafe_segment_below_root_with_cwd(&literal_target, roots, cwd, is_windows)
    {
        return Err(Error::User(format!(
            "Refusing savePath \"{}\" because segment \"{}\" {}.",
            save_path.display(),
            problem.segment,
            problem.problem
        )));
    }

    Ok(literal_target)
}

/// Validates that `candidate` resolves to an existing regular file strictly beneath `base_dir`
/// (never equal to `base_dir`), with no hidden or unsafe path segments below `base_dir`
/// on either the literal or canonicalized path.
pub fn validate_existing_file_in_root(
    candidate: &Path,
    base_dir: &Path,
    label: &str,
) -> Result<(PathBuf, Metadata)> {
    if candidate.as_os_str().is_empty() {
        return Err(Error::User(format!("{label} must not be empty.")));
    }

    let base_resolved = normalize_lexical(base_dir);
    let literal_target = resolve_against(&base_resolved, candidate);
    let roots = [base_resolved.clone()];

    if let Some(problem) =
        unsafe_segment_below_root_with_cwd(&literal_target, &roots, &base_resolved, cfg!(windows))
    {
        return Err(Error::User(format!(
            "Refusing {label} \"{}\" because segment \"{}\" {}.",
            candidate.display(),
            problem.segment,
            problem.problem
        )));
    }

    if fs::symlink_metadata(&literal_target).is_err() {
        return Err(Error::User(format!(
            "{label} not found: {}",
            candidate.display()
        )));
    }

    let real_base = fs::canonicalize(&base_resolved)
        .map_err(|e| Error::User(format!("Cannot resolve working directory: {e}")))?;
    let real_target = fs::canonicalize(&literal_target)
        .map_err(|_| Error::User(format!("{label} not found: {}", candidate.display())))?;

    if !is_inside(&real_target, &real_base)
        || paths_equal_with_case(&real_target, &real_base, cfg!(windows))
    {
        return Err(Error::User(format!(
            "{label} path must be within the working directory."
        )));
    }

    if let Some(problem) =
        unsafe_segment_below_root_with_cwd(&real_target, &roots, &base_resolved, cfg!(windows))
    {
        return Err(Error::User(format!(
            "Refusing {label} \"{}\" because segment \"{}\" {}.",
            candidate.display(),
            problem.segment,
            problem.problem
        )));
    }

    let stat = fs::metadata(&real_target)
        .map_err(|_| Error::User(format!("{label} not found: {}", candidate.display())))?;
    if !stat.is_file() {
        return Err(Error::User(format!(
            "{label} path \"{}\" is not a regular file.",
            candidate.display()
        )));
    }

    Ok((real_target, stat))
}

/// Parses `GMAIL_ATTACHMENT_ROOTS`: platform-delimited absolute directories that attachments
/// may be read from. Fails closed when unset/empty, in `httpStream` mode, or when any entry is
/// relative or contains `$HOME`.
pub fn parse_attachment_roots() -> Result<Vec<PathBuf>> {
    let value = std::env::var("GMAIL_ATTACHMENT_ROOTS").ok();
    let transport = std::env::var("MCP_TRANSPORT").ok();
    let home = home_dir_from_env();
    parse_attachment_roots_from(value.as_deref(), transport.as_deref(), home.as_deref())
}

fn parse_attachment_roots_from(
    value: Option<&str>,
    mcp_transport: Option<&str>,
    home: Option<&Path>,
) -> Result<Vec<PathBuf>> {
    if mcp_transport == Some("httpStream") {
        return Err(Error::User(
            "Attachments are not available when the server runs in httpStream mode.".to_string(),
        ));
    }

    let entries: Vec<&str> = value
        .unwrap_or("")
        .split(PATH_DELIMITER)
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();

    if entries.is_empty() {
        return Err(Error::User(
            "Attachments are disabled because GMAIL_ATTACHMENT_ROOTS is not set. Set it in the MCP \
             server env to the absolute directories attachments may be read from, delimited by \":\" \
             (\";\" on Windows)."
                .to_string(),
        ));
    }

    let Some(home_path) = home.filter(|p| p.is_absolute()) else {
        return Err(Error::User(
            "Cannot determine home directory; refusing attachments.".to_string(),
        ));
    };
    let real_home = canonicalize_best_effort(home_path);

    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let entry_path = Path::new(entry);
        if !entry_path.is_absolute() {
            return Err(Error::User(format!(
                "GMAIL_ATTACHMENT_ROOTS entries must be absolute paths, got \"{entry}\"."
            )));
        }
        let root = canonicalize_best_effort(entry_path);
        if is_inside(&real_home, &root) {
            return Err(Error::User(format!(
                "GMAIL_ATTACHMENT_ROOTS entry \"{entry}\" contains the home directory, which would expose \
                 SSH keys and cloud credentials. List a folder that holds only files meant to be sent."
            )));
        }
        out.push(root);
    }

    Ok(out)
}

struct CheckedAttachment<'a> {
    file_path: &'a str,
    filename: String,
    real_path: PathBuf,
    stat: Metadata,
}

/// Validates every attachment path against `roots` and [`ATTACHMENT_BYTE_LIMIT`] before
/// reading any file, then reads each using `O_NOFOLLOW` plus `ino`/`dev` and exact-size verification.
pub fn load_attachments(file_paths: &[String], roots: &[PathBuf]) -> Result<Vec<LoadedAttachment>> {
    if roots.is_empty() {
        return Err(Error::User(
            "Attachments are disabled because GMAIL_ATTACHMENT_ROOTS is empty.".to_string(),
        ));
    }

    let roots_desc = roots
        .iter()
        .map(|root| format!("\"{}\"", root.display()))
        .collect::<Vec<_>>()
        .join(", ");

    let mut checked = Vec::with_capacity(file_paths.len());
    for file_path in file_paths {
        let path = Path::new(file_path);
        if !path.is_absolute() {
            return Err(Error::User(format!(
                "Attachment paths must be absolute, got \"{file_path}\"."
            )));
        }

        let not_found = || {
            Error::User(format!(
                "Attachment \"{file_path}\" was not found inside GMAIL_ATTACHMENT_ROOTS ({roots_desc})."
            ))
        };

        let real_path = fs::canonicalize(path).map_err(|_| not_found())?;
        if !roots.iter().any(|root| is_inside(&real_path, root)) {
            return Err(not_found());
        }

        // Stat before open so FIFOs / device nodes are rejected without blocking.
        let stat = fs::metadata(&real_path).map_err(|_| not_found())?;
        if !stat.is_file() {
            return Err(Error::User(format!(
                "Attachment \"{file_path}\" is not a regular file."
            )));
        }

        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(not_found)?
            .to_string();

        checked.push(CheckedAttachment {
            file_path,
            filename,
            real_path,
            stat,
        });
    }

    let total = checked
        .iter()
        .try_fold(0u64, |acc, item| acc.checked_add(item.stat.len()));
    let total = match total {
        Some(t) => t,
        None => {
            return Err(Error::User(format!(
                "Attachments exceed the {ATTACHMENT_BYTE_LIMIT}-byte limit per message."
            )));
        }
    };
    if total > ATTACHMENT_BYTE_LIMIT as u64 {
        return Err(Error::User(format!(
            "Attachments total {total} bytes, over the {ATTACHMENT_BYTE_LIMIT}-byte limit per \
             message (Gmail refuses messages over 25 MB once base64 encoded)."
        )));
    }

    let mut loaded = Vec::with_capacity(checked.len());
    for item in checked {
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = opts.open(&item.real_path).map_err(|err| {
            Error::User(format!(
                "Failed to open attachment \"{}\": {err}",
                item.file_path
            ))
        })?;

        let opened = file.metadata()?;
        if !opened.is_file() {
            return Err(Error::User(format!(
                "Attachment \"{}\" changed while it was being read.",
                item.file_path
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if opened.ino() != item.stat.ino() || opened.dev() != item.stat.dev() {
                return Err(Error::User(format!(
                    "Attachment \"{}\" changed while it was being read.",
                    item.file_path
                )));
            }
        }

        let expected_len = item.stat.len();
        let cap = usize::try_from(expected_len).unwrap_or(ATTACHMENT_BYTE_LIMIT);
        let mut content = Vec::with_capacity(cap);
        file.take(expected_len.saturating_add(1))
            .read_to_end(&mut content)?;

        if content.len() as u64 != expected_len {
            return Err(Error::User(format!(
                "Attachment \"{}\" changed while it was being read.",
                item.file_path
            )));
        }

        loaded.push(LoadedAttachment {
            filename: item.filename,
            content,
        });
    }

    Ok(loaded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn download_roots_rejects_cwd_containing_home() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home").join("example-user");
        fs::create_dir_all(&home).unwrap();
        let parent_of_home = tmp.path().join("home");

        // cwd == $HOME -> rejected
        assert!(parse_download_roots_from(None, &home, Some(&home)).is_err());
        // cwd is ancestor of $HOME -> rejected
        assert!(parse_download_roots_from(None, &parent_of_home, Some(&home)).is_err());
        // cwd == filesystem root containing $HOME -> rejected
        let fs_root = home.ancestors().last().expect("home has root ancestor");
        assert!(parse_download_roots_from(None, fs_root, Some(&home)).is_err());
        // HOME missing -> fail closed
        assert!(parse_download_roots_from(None, tmp.path(), None).is_err());

        // cwd is a dedicated subdir inside $HOME -> allowed
        let subdir = home.join("downloads");
        fs::create_dir_all(&subdir).unwrap();
        let roots = parse_download_roots_from(None, &subdir, Some(&home)).unwrap();
        assert_eq!(roots, vec![normalize_lexical(&subdir)]);
    }

    #[test]
    fn download_roots_uses_explicit_env_var() {
        let tmp = TempDir::new().unwrap();
        let r1 = tmp.path().join("r1");
        let r2 = tmp.path().join("r2");
        fs::create_dir_all(&r1).unwrap();
        fs::create_dir_all(&r2).unwrap();

        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        let spec = format!(" {} {} r2 ", r1.display(), PATH_DELIMITER);
        let roots = parse_download_roots_from(Some(&spec), tmp.path(), Some(&home)).unwrap();
        assert_eq!(roots, vec![r1, r2]);
    }

    #[test]
    fn validate_download_path_rejects_escape_and_unsafe_segments_before_touching_fs() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let roots = vec![root.clone()];

        // Valid nested non-existent path succeeds without creating dirs on disk.
        let nested = root.join("sub").join("report.pdf");
        let ok = validate_download_path_with_cwd(&nested, &roots, tmp.path()).unwrap();
        assert_eq!(ok, nested);
        assert!(!root.join("sub").exists());

        // Traversal outside root is rejected without touching filesystem.
        let escape = root.join("newdir").join("..").join("..").join("evil.txt");
        assert!(validate_download_path_with_cwd(&escape, &roots, tmp.path()).is_err());
        assert!(!root.join("newdir").exists());

        // Root itself and existing directories are rejected.
        assert!(validate_download_path_with_cwd(&root, &roots, tmp.path()).is_err());
        let existing_dir = root.join("folder");
        fs::create_dir_all(&existing_dir).unwrap();
        assert!(validate_download_path_with_cwd(&existing_dir, &roots, tmp.path()).is_err());

        // Hidden segments, invisible characters, and Windows config filenames are rejected.
        for bad in [
            root.join(".env"),
            root.join(".git").join("hooks").join("pre-commit"),
            root.join("sub").join("file\u{200c}.txt"),
            root.join("sub").join("file\u{202e}txt"),
            root.join("desktop.ini"),
            root.join("sub").join("AUTORUN.INF"),
        ] {
            assert!(
                validate_download_path_with_cwd(&bad, &roots, tmp.path()).is_err(),
                "expected rejection for {}",
                bad.display()
            );
        }
        assert!(!root.join("sub").exists());
        assert!(!root.join(".git").exists());

        // A hidden segment in the root path itself is allowed.
        let hidden_root = tmp.path().join(".allowed-root");
        fs::create_dir_all(&hidden_root).unwrap();
        let in_hidden = hidden_root.join("notes.md");
        assert!(validate_download_path_with_cwd(&in_hidden, &[hidden_root], tmp.path()).is_ok());
    }

    #[test]
    fn windows_segment_rules_detect_devices_short_names_streams_and_trailing_chars() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let roots = vec![root.clone()];

        for bad_name in [
            "con",
            "nul.txt",
            "COM1",
            "LPT²",
            "GIT~1",
            "REPORT~1.PDF",
            "file.txt:stream",
            "trailing.",
            "trailing ",
        ] {
            let candidate = root.join(bad_name);
            assert!(
                unsafe_segment_below_root_with_cwd(&candidate, &roots, tmp.path(), true).is_some(),
                "expected Windows rejection for {bad_name}"
            );
        }

        // Long backup name is not an 8.3 short name.
        assert!(unsafe_segment_below_root_with_cwd(
            &root.join("backup~2024.zip"),
            &roots,
            tmp.path(),
            true
        )
        .is_none());
    }

    #[cfg(unix)]
    #[test]
    fn validate_download_path_rejects_symlink_escapes_and_broken_symlinks() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let roots = vec![root.clone()];

        symlink(&outside, root.join("link_out")).unwrap();
        assert!(validate_download_path_with_cwd(
            &root.join("link_out").join("secret.txt"),
            &roots,
            tmp.path()
        )
        .is_err());

        symlink(outside.join("does_not_exist"), root.join("dangling")).unwrap();
        assert!(validate_download_path_with_cwd(
            &root.join("dangling").join("file.txt"),
            &roots,
            tmp.path()
        )
        .is_err());

        // Symlink inside root pointing to a hidden folder inside root is also caught.
        let hidden_inside = root.join(".secret");
        fs::create_dir_all(&hidden_inside).unwrap();
        symlink(&hidden_inside, root.join("docs")).unwrap();
        assert!(validate_download_path_with_cwd(
            &root.join("docs").join("token.txt"),
            &roots,
            tmp.path()
        )
        .is_err());
    }

    #[test]
    fn staged_download_commits_atomically_and_cleans_only_part_on_drop() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("dl");
        fs::create_dir_all(&root).unwrap();
        let roots = vec![root.clone()];

        // Successful commit removes .part and creates destination.
        let dest = root.join("nested").join("hello.txt");
        let mut staged = StagedDownload::prepare_with_cwd(&dest, &roots, tmp.path()).unwrap();
        let part_path = staged.part_path().to_path_buf();
        assert!(part_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".gwmcp-"));
        assert!(part_path.exists());
        staged.file_mut().write_all(b"hello world").unwrap();
        let final_path = staged.commit().unwrap();
        assert_eq!(final_path, dest);
        assert!(!part_path.exists());
        assert_eq!(fs::read(&dest).unwrap(), b"hello world");

        // Dropping without commit removes ONLY .part and preserves pre-existing dest.
        let mut staged2 = StagedDownload::prepare_with_cwd(&dest, &roots, tmp.path()).unwrap();
        let part2 = staged2.part_path().to_path_buf();
        staged2.file_mut().write_all(b"partial").unwrap();
        assert!(part2.exists());
        drop(staged2);
        assert!(!part2.exists());
        assert_eq!(fs::read(&dest).unwrap(), b"hello world");
    }

    #[test]
    fn staged_download_commit_exclusive_never_replaces_an_existing_destination() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("dl");
        fs::create_dir_all(&root).unwrap();
        let roots = vec![root.clone()];

        // A destination created after the existence check must survive the commit.
        let dest = root.join("report.pdf");
        fs::write(&dest, b"original").unwrap();
        let mut staged = StagedDownload::prepare_with_cwd(&dest, &roots, tmp.path()).unwrap();
        let part = staged.part_path().to_path_buf();
        staged.file_mut().write_all(b"replacement").unwrap();
        let err = staged.commit_exclusive().unwrap_err();
        assert!(matches!(
            err,
            Error::Io(ref io_err) if io_err.kind() == ErrorKind::AlreadyExists
        ));
        assert_eq!(fs::read(&dest).unwrap(), b"original");
        assert!(!part.exists());

        // A free destination is published and the staged file is cleaned up.
        let fresh = root.join("fresh.pdf");
        let mut staged2 = StagedDownload::prepare_with_cwd(&fresh, &roots, tmp.path()).unwrap();
        let part2 = staged2.part_path().to_path_buf();
        staged2.file_mut().write_all(b"payload").unwrap();
        let (saved, copied) = staged2.commit_exclusive().unwrap();
        assert_eq!(saved, fresh);
        assert!(!copied);
        assert_eq!(fs::read(&fresh).unwrap(), b"payload");
        assert!(!part2.exists());
    }

    #[test]
    fn parse_attachment_roots_fails_closed_and_rejects_home() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home").join("example-user");
        let safe_dir = home.join("attachments");
        fs::create_dir_all(&safe_dir).unwrap();

        // Unset / empty -> fail closed
        assert!(parse_attachment_roots_from(None, None, Some(&home)).is_err());
        assert!(parse_attachment_roots_from(Some("  "), None, Some(&home)).is_err());

        // Remote transport -> refused
        assert!(parse_attachment_roots_from(
            Some(safe_dir.to_str().unwrap()),
            Some("httpStream"),
            Some(&home)
        )
        .is_err());

        // Relative entry -> rejected
        assert!(parse_attachment_roots_from(Some("attachments"), None, Some(&home)).is_err());

        // Entry equal to or containing $HOME -> rejected
        assert!(
            parse_attachment_roots_from(Some(home.to_str().unwrap()), None, Some(&home)).is_err()
        );
        assert!(
            parse_attachment_roots_from(Some(tmp.path().to_str().unwrap()), None, Some(&home))
                .is_err()
        );

        // Missing $HOME -> fail closed
        assert!(parse_attachment_roots_from(Some(safe_dir.to_str().unwrap()), None, None).is_err());

        // Dedicated subdir -> accepted and canonicalized
        let parsed =
            parse_attachment_roots_from(Some(safe_dir.to_str().unwrap()), None, Some(&home))
                .unwrap();
        assert_eq!(parsed, vec![fs::canonicalize(&safe_dir).unwrap()]);
    }

    #[test]
    fn load_attachments_enforces_roots_regular_files_and_byte_limit() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("att");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let roots = vec![fs::canonicalize(&root).unwrap()];

        let f1 = root.join("doc.txt");
        fs::write(&f1, b"sample content").unwrap();
        let secret = outside.join("secret.txt");
        fs::write(&secret, b"nope").unwrap();

        // Valid load
        let loaded = load_attachments(&[f1.to_string_lossy().into_owned()], &roots).unwrap();
        assert_eq!(
            loaded,
            vec![LoadedAttachment {
                filename: "doc.txt".to_string(),
                content: b"sample content".to_vec(),
            }]
        );

        // Relative path rejected
        assert!(load_attachments(&["doc.txt".to_string()], &roots).is_err());

        // Empty roots rejected
        assert!(load_attachments(&[f1.to_string_lossy().into_owned()], &[]).is_err());

        // Outside root rejected
        assert!(load_attachments(&[secret.to_string_lossy().into_owned()], &roots).is_err());

        // Missing file rejected
        assert!(load_attachments(
            &[root.join("missing.txt").to_string_lossy().into_owned()],
            &roots
        )
        .is_err());

        // Directory rejected
        let sub = root.join("subdir");
        fs::create_dir_all(&sub).unwrap();
        assert!(load_attachments(&[sub.to_string_lossy().into_owned()], &roots).is_err());

        // Over 18_000_000 bytes rejected before reading (sparse file avoids allocating 18 MB)
        let big = root.join("big.bin");
        let big_file = File::create(&big).unwrap();
        big_file
            .set_len((ATTACHMENT_BYTE_LIMIT + 1) as u64)
            .unwrap();
        assert!(load_attachments(&[big.to_string_lossy().into_owned()], &roots).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn load_attachments_rejects_symlink_pointing_outside_root() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("att");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let roots = vec![fs::canonicalize(&root).unwrap()];

        let secret = outside.join("id_ed25519");
        fs::write(&secret, b"private").unwrap();
        let link = root.join("key.txt");
        symlink(&secret, &link).unwrap();

        let err = load_attachments(&[link.to_string_lossy().into_owned()], &roots)
            .unwrap_err()
            .to_string();
        assert!(err.contains("was not found inside GMAIL_ATTACHMENT_ROOTS"));
        // Must not leak the resolved symlink target path.
        assert!(!err.contains("id_ed25519"));
    }

    #[test]
    fn ensure_dir_not_home_and_validate_existing_file_in_root_enforce_bounds() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home").join("user");
        let work = home.join("work");
        fs::create_dir_all(&work).unwrap();

        // Missing HOME -> fail closed; HOME or ancestor of HOME -> rejected; subdir -> ok
        assert!(ensure_dir_not_home_with(&work, None).is_err());
        assert!(ensure_dir_not_home_with(&home, Some(&home)).is_err());
        assert!(ensure_dir_not_home_with(tmp.path(), Some(&home)).is_err());
        assert!(ensure_dir_not_home_with(&work, Some(&home)).is_ok());

        let visible = work.join("photo.png");
        fs::write(&visible, b"png").unwrap();
        let hidden = work.join(".env");
        fs::write(&hidden, b"SECRET=1").unwrap();
        let hidden_dir = work.join(".ssh");
        fs::create_dir_all(&hidden_dir).unwrap();
        fs::write(hidden_dir.join("id_rsa.png"), b"key").unwrap();
        let outside = tmp.path().join("outside.png");
        fs::write(&outside, b"out").unwrap();

        assert!(validate_existing_file_in_root(Path::new("photo.png"), &work, "Image").is_ok());
        assert!(validate_existing_file_in_root(Path::new(".env"), &work, "Image").is_err());
        assert!(
            validate_existing_file_in_root(Path::new(".ssh/id_rsa.png"), &work, "Image").is_err()
        );
        assert!(validate_existing_file_in_root(Path::new("desktop.ini"), &work, "Image").is_err());
        assert!(validate_existing_file_in_root(&outside, &work, "Image").is_err());
        assert!(validate_existing_file_in_root(&work, &work, "Image").is_err());
    }

    #[test]
    fn copy_reader_into_new_destination_cleans_up_partial_dest_on_error() {
        struct FailingReader {
            wrote_once: bool,
        }

        impl Read for FailingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if !self.wrote_once {
                    self.wrote_once = true;
                    let chunk = b"partial";
                    let n = chunk.len().min(buf.len());
                    buf[..n].copy_from_slice(&chunk[..n]);
                    Ok(n)
                } else {
                    Err(std::io::Error::other("simulated ENOSPC"))
                }
            }
        }

        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("dl");
        fs::create_dir_all(&root).unwrap();
        let roots = vec![root.clone()];

        let dest = root.join("report.pdf");
        let staged = StagedDownload::prepare_with_cwd(&dest, &roots, tmp.path()).unwrap();
        let part = staged.part_path().to_path_buf();
        let mut reader = FailingReader { wrote_once: false };
        let err = staged
            .copy_reader_into_new_destination(&mut reader)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Other);
        assert!(
            !dest.exists(),
            "partial destination file must be removed when copy fails"
        );
        drop(staged);
        assert!(!part.exists());

        // Pre-existing destination must never be removed when create_new fails.
        fs::write(&dest, b"keep-me").unwrap();
        let staged2 = StagedDownload::prepare_with_cwd(&dest, &roots, tmp.path()).unwrap();
        let mut ok_reader = std::io::Cursor::new(b"replacement");
        let err2 = staged2
            .copy_reader_into_new_destination(&mut ok_reader)
            .unwrap_err();
        assert_eq!(err2.kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&dest).unwrap(), b"keep-me");
    }

    #[test]
    fn case_insensitive_is_inside_and_segment_checks_for_nonexistent_windows_paths() {
        let tmp = TempDir::new().unwrap();
        let downloads = tmp.path().join("Downloads");
        fs::create_dir_all(&downloads).unwrap();

        let root = downloads.join("Out");
        let roots = vec![root.clone()];

        // Non-existent root with differing case matches under Windows semantics,
        // while staying rejected under case-sensitive semantics.
        let target = downloads.join("out").join("report.pdf");
        assert!(validate_download_path_with_case(&target, &roots, tmp.path(), false).is_err());
        assert!(validate_download_path_with_case(&target, &roots, tmp.path(), true).is_ok());

        // Unsafe segment below a case-differing non-existent root is still caught.
        let hidden = downloads.join("out").join(".env");
        assert!(validate_download_path_with_case(&hidden, &roots, tmp.path(), true).is_err());

        // The root itself with differing case is still rejected as a file destination.
        let same_as_root = downloads.join("out");
        assert!(validate_download_path_with_case(&same_as_root, &roots, tmp.path(), true).is_err());

        // Boundary check: sibling prefix "Out2" is not inside "Out".
        assert!(!is_inside_with_case(
            &downloads.join("out2").join("report.pdf"),
            &root,
            true
        ));
    }
}
