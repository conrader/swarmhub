//! Idempotent Git/folder -> Project Notes sync engine, HTTP payload types, and CLI runner.
//!
//! Guarantees:
//! - Deterministic sorted walk of `.md` files with symlink-escape and cycle protection.
//! - Ignores hidden entries (`.git/`, etc.), `_tools/`, `_templates/`, `_meta/`, and `_index.md`
//!   (unless opted in via `include_index`), plus repeatable `exclude_prefixes`.
//! - Strict fail-closed `access_tier` filtering: when `access_tier` is set, ONLY notes whose
//!   YAML frontmatter declares a matching `access_tier` are synced (untiered files, including
//!   untiered `CONTEXT.md` files, are excluded).
//! - Secret scanning via `secret_scan::check_note` runs before any DB write; violations are
//!   rejected and reported safely without ever echoing matched secret values.
//! - Idempotent matching by `provenance.system == "git_sync"` + `provenance.record_id`
//!   (normalized POSIX relative path) + content SHA-256: skips unchanged notes, creates
//!   Revision N+1 on edits or returning archived notes, inserts new notes at Revision 1,
//!   and archives sync-managed notes removed from disk or moved out of the active tier while
//!   leaving manually created non-sync notes untouched.

use super::{
    CLI_USAGE, MAX_BODY_CHARS, Provenance, archive_note, archive_superseded_revisions, bounded,
    frontmatter, links, resolve_cli_db_and_project, retrieval, secret_scan,
};
use crate::history;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsString,
    fmt, fs,
    path::{Component, Path, PathBuf},
    time::Duration,
};

pub(crate) const GIT_SYNC_SYSTEM: &str = "git_sync";
pub(crate) const GIT_SYNC_SOURCE: &str = "git-sync";
const SYNC_AUTHOR_ID: &str = "git-sync";
const SYNC_AUTHOR_NAME: &str = "Git sync";
const SYNC_APPROVED_BY: &str = "git-sync";

const IGNORED_DIRS: &[&str] = &["_tools", "_templates", "_meta"];
const DEFAULT_IGNORED_FILES: &[&str] = &["_index.md"];
const MAX_TITLE_CHARS: usize = 160;
const MAX_RECORD_ID_CHARS: usize = 256;
const MAX_EXCLUDE_PREFIXES: usize = 64;
const MAX_SCAN_DEPTH: usize = 32;
const MAX_SCAN_FILES: usize = 10_000;
const MAX_SCAN_ENTRIES: usize = 100_000;
const MAX_SCAN_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
const MAX_FILE_READ_BYTES: u64 = (MAX_BODY_CHARS as u64) * 4 + 3;
const HTTP_SYNC_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy)]
pub(crate) struct ScanLimits {
    pub(crate) max_depth: usize,
    pub(crate) max_files: usize,
    pub(crate) max_entries: usize,
    pub(crate) max_total_bytes: u64,
}

impl ScanLimits {
    pub(crate) const DEFAULT: Self = Self {
        max_depth: MAX_SCAN_DEPTH,
        max_files: MAX_SCAN_FILES,
        max_entries: MAX_SCAN_ENTRIES,
        max_total_bytes: MAX_SCAN_TOTAL_BYTES,
    };
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SyncOptions {
    pub(crate) dir: PathBuf,
    #[serde(default)]
    pub(crate) access_tier: Option<String>,
    #[serde(default)]
    pub(crate) exclude_prefixes: Vec<String>,
    #[serde(default)]
    pub(crate) include_index: bool,
    #[serde(default)]
    pub(crate) dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SecretRejection {
    pub(crate) path: String,
    pub(crate) reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SkippedInvalid {
    pub(crate) path: String,
    pub(crate) reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SyncReport {
    pub(crate) project: i64,
    pub(crate) dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) access_tier: Option<String>,
    pub(crate) dry_run: bool,
    pub(crate) inserted: usize,
    pub(crate) updated: usize,
    pub(crate) unchanged: usize,
    pub(crate) archived: usize,
    pub(crate) skipped_tier: usize,
    pub(crate) rejected_secret: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) inserted_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) updated_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) archived_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) skipped_tier_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) rejected_secrets: Vec<SecretRejection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) skipped_invalid: Vec<SkippedInvalid>,
}

#[derive(Debug, Clone)]
pub(crate) struct SyncOutcome {
    pub(crate) report: SyncReport,
    pub(crate) changed_proposals: Vec<i64>,
    pub(crate) mutated: bool,
}

#[derive(Debug)]
pub(crate) enum SyncError {
    InvalidInput(String),
    Io(String),
    Db(rusqlite::Error),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) | Self::Io(msg) => f.write_str(msg),
            Self::Db(err) => write!(f, "Database error during notes sync: {err}"),
        }
    }
}

impl std::error::Error for SyncError {}

impl From<rusqlite::Error> for SyncError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Db(err)
    }
}

#[derive(Debug, Clone)]
struct SyncCandidate {
    record_id: String,
    title: String,
    body: String,
    sha256: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ScannedDirectory {
    canonical_dir: String,
    source_project: Option<String>,
    access_tier: Option<String>,
    dry_run: bool,
    candidates: Vec<SyncCandidate>,
    skipped_tier_paths: Vec<String>,
    rejected_secrets: Vec<SecretRejection>,
    skipped_invalid: Vec<SkippedInvalid>,
    /// Paths present on disk inside the tier filter that were skipped due to secret rejection
    /// or invalid file content, so an existing clean revision is not archived by a typo.
    retained_paths: HashSet<String>,
}

fn sha256_hex(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub(crate) fn content_sha256(title: &str, body: &str) -> String {
    sha256_hex(&[title.as_bytes(), b"\0", body.as_bytes()])
}

fn sync_request_key(record_id: &str, revision: i64, sha256: &str) -> String {
    let path_hash = sha256_hex(&[record_id.as_bytes()]);
    let short_path = &path_hash[..32];
    let short_content = &sha256[..sha256.len().min(12)];
    format!("sync:{short_path}:r{revision}:{short_content}")
}

fn normalize_exclude_prefixes(raw: &[String]) -> Result<Vec<String>, SyncError> {
    if raw.len() > MAX_EXCLUDE_PREFIXES {
        return Err(SyncError::InvalidInput(format!(
            "At most {MAX_EXCLUDE_PREFIXES} --exclude-prefix values are allowed."
        )));
    }
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        if item.chars().any(char::is_control) {
            return Err(SyncError::InvalidInput(
                "Invalid control character in --exclude-prefix.".into(),
            ));
        }
        let replaced = item.trim().replace('\\', "/");
        let trimmed = replaced.trim_start_matches("./").trim_start_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        if Path::new(trimmed)
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
        {
            return Err(SyncError::InvalidInput(format!(
                "Invalid path traversal in --exclude-prefix '{item}'."
            )));
        }
        let normalized = trimmed.to_owned();
        if !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    Ok(out)
}

fn normalize_access_tier(raw: Option<&str>) -> Result<Option<String>, SyncError> {
    let Some(val) = raw else {
        return Ok(None);
    };
    let trimmed = val.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 128
        || trimmed.chars().any(char::is_control)
    {
        return Err(SyncError::InvalidInput(
            "Invalid --access-tier value.".into(),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn is_excluded(rel_path: &str, exclude_prefixes: &[String]) -> bool {
    exclude_prefixes.iter().any(|p| rel_path.starts_with(p))
}

fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.')
}

fn is_ignored_dir_name(name: &str) -> bool {
    is_hidden_name(name)
        || IGNORED_DIRS
            .iter()
            .any(|d| name.eq_ignore_ascii_case(d))
}

fn is_ignored_file_name(name: &str, include_index: bool) -> bool {
    if is_hidden_name(name) {
        return true;
    }
    if !include_index
        && DEFAULT_IGNORED_FILES
            .iter()
            .any(|f| name.eq_ignore_ascii_case(f))
    {
        return true;
    }
    !Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

/// Returns true if the resolved canonical path inside `canonical_root` points to or inside
/// an ignored directory (`.git/`, `_tools/`, etc.), an ignored file (`_index.md`, hidden file),
/// or an excluded prefix. Prevents in-repo symlinks from bypassing exclusion rules.
fn canonical_target_is_blocked(
    canonical_root: &Path,
    canonical_target: &Path,
    is_dir: bool,
    exclude_prefixes: &[String],
    include_index: bool,
) -> bool {
    let Ok(rel) = canonical_target.strip_prefix(canonical_root) else {
        return true;
    };
    let mut parts: Vec<&str> = Vec::new();
    for comp in rel.components() {
        let Component::Normal(os) = comp else {
            return true;
        };
        let Some(seg) = os.to_str() else {
            return true;
        };
        parts.push(seg);
    }
    if parts.is_empty() {
        // Points to canonical_root itself (symlink cycle).
        return true;
    }
    let dir_parts = if is_dir {
        &parts[..]
    } else {
        &parts[..parts.len() - 1]
    };
    if dir_parts.iter().any(|seg| is_ignored_dir_name(seg)) {
        return true;
    }
    if !is_dir && is_ignored_file_name(parts[parts.len() - 1], include_index) {
        return true;
    }
    let target_rel = parts.join("/");
    if is_dir {
        let with_slash = format!("{target_rel}/");
        is_excluded(&with_slash, exclude_prefixes) || is_excluded(&target_rel, exclude_prefixes)
    } else {
        is_excluded(&target_rel, exclude_prefixes)
    }
}

struct WalkBudget {
    limits: ScanLimits,
    entries_seen: usize,
    total_bytes: u64,
}

#[allow(clippy::too_many_arguments)]
fn walk_markdown_files(
    canonical_root: &Path,
    current_dir: &Path,
    rel_prefix: &str,
    depth: usize,
    exclude_prefixes: &[String],
    include_index: bool,
    visited_dirs: &mut HashSet<PathBuf>,
    budget: &mut WalkBudget,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), SyncError> {
    let entries = fs::read_dir(current_dir).map_err(|err| {
        SyncError::Io(format!(
            "Could not read directory '{}': {err}",
            current_dir.display()
        ))
    })?;

    let mut children: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries {
        budget.entries_seen += 1;
        if budget.entries_seen > budget.limits.max_entries {
            return Err(SyncError::InvalidInput(format!(
                "Sync directory exceeds maximum scanned entries ({}).",
                budget.limits.max_entries
            )));
        }
        let entry = entry.map_err(|err| {
            SyncError::Io(format!(
                "Could not read directory entry in '{}': {err}",
                current_dir.display()
            ))
        })?;
        let os_name = entry.file_name();
        let Some(name) = os_name.to_str() else {
            continue;
        };
        if name.is_empty() || name.contains('/') || name.contains('\\') {
            continue;
        }
        children.push((name.to_owned(), entry.path()));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path) in children {
        let sym_meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let is_symlink = sym_meta.file_type().is_symlink();
        let (target_path, meta) = if is_symlink {
            let Ok(canonical_target) = fs::canonicalize(&path) else {
                continue;
            };
            if !canonical_target.starts_with(canonical_root) {
                // Never follow symlinks escaping the sync root directory.
                continue;
            }
            let Ok(m) = fs::metadata(&canonical_target) else {
                continue;
            };
            (canonical_target, m)
        } else {
            (path.clone(), sym_meta)
        };

        let rel_path = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };

        if meta.is_dir() {
            if is_ignored_dir_name(&name) {
                continue;
            }
            let dir_with_slash = format!("{rel_path}/");
            if is_excluded(&dir_with_slash, exclude_prefixes)
                || is_excluded(&rel_path, exclude_prefixes)
            {
                continue;
            }
            let canonical_dir = if is_symlink {
                target_path
            } else {
                match fs::canonicalize(&path) {
                    Ok(p) if p.starts_with(canonical_root) => p,
                    _ => continue,
                }
            };
            if canonical_target_is_blocked(
                canonical_root,
                &canonical_dir,
                true,
                exclude_prefixes,
                include_index,
            ) {
                continue;
            }
            if depth >= budget.limits.max_depth {
                return Err(SyncError::InvalidInput(format!(
                    "Sync directory exceeds maximum nesting depth ({}).",
                    budget.limits.max_depth
                )));
            }
            if !visited_dirs.insert(canonical_dir.clone()) {
                continue;
            }
            walk_markdown_files(
                canonical_root,
                &canonical_dir,
                &rel_path,
                depth + 1,
                exclude_prefixes,
                include_index,
                visited_dirs,
                budget,
                out,
            )?;
        } else if meta.is_file() {
            if is_ignored_file_name(&name, include_index) {
                continue;
            }
            if is_excluded(&rel_path, exclude_prefixes) {
                continue;
            }
            if canonical_target_is_blocked(
                canonical_root,
                &target_path,
                false,
                exclude_prefixes,
                include_index,
            ) {
                continue;
            }
            if out.len() >= budget.limits.max_files {
                return Err(SyncError::InvalidInput(format!(
                    "Sync directory exceeds maximum markdown file count ({}).",
                    budget.limits.max_files
                )));
            }
            budget.total_bytes = budget.total_bytes.saturating_add(meta.len());
            if budget.total_bytes > budget.limits.max_total_bytes {
                return Err(SyncError::InvalidInput(format!(
                    "Sync directory exceeds maximum total scanned size ({} bytes).",
                    budget.limits.max_total_bytes
                )));
            }
            out.push((rel_path, target_path));
        }
    }
    Ok(())
}

fn normalize_markdown_body(raw: &str) -> String {
    let without_bom = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    if without_bom.contains('\r') {
        without_bom.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        without_bom.to_owned()
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in s.chars().take(max_chars) {
        out.push(ch);
    }
    out.trim().to_owned()
}

fn collapse_single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn extract_first_h1(body: &str) -> Option<String> {
    let (_, offset) = frontmatter::split_frontmatter_offset(body);
    let content = &body[offset..];
    let mut in_fence = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            let cleaned = rest.trim().trim_end_matches('#').trim();
            if !cleaned.is_empty() {
                return Some(collapse_single_line(cleaned));
            }
        }
    }
    None
}

fn extract_title(fm: &frontmatter::Frontmatter, body: &str, rel_path: &str) -> String {
    let candidate = fm
        .title
        .as_deref()
        .map(collapse_single_line)
        .filter(|s| !s.is_empty())
        .or_else(|| extract_first_h1(body))
        .unwrap_or_else(|| {
            let without_ext = rel_path
                .strip_suffix(".md")
                .or_else(|| rel_path.strip_suffix(".MD"))
                .unwrap_or(rel_path);
            let file_stem = Path::new(without_ext)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(without_ext);
            if file_stem.eq_ignore_ascii_case("CONTEXT") && without_ext.contains('/') {
                without_ext.to_owned()
            } else {
                file_stem.to_owned()
            }
        });
    let truncated = truncate_chars(&candidate, MAX_TITLE_CHARS);
    if truncated.is_empty() {
        "Untitled".to_owned()
    } else {
        truncated
    }
}

/// Stage 1: Walks the directory, parses YAML frontmatter, enforces strict fail-closed
/// `access_tier` filtering, computes SHA-256 content hashes, and runs `secret_scan::check_note`.
/// Performs all filesystem I/O outside any SQLite lock.
pub(crate) fn scan_directory(options: &SyncOptions) -> Result<ScannedDirectory, SyncError> {
    scan_directory_with_limits(options, ScanLimits::DEFAULT)
}

pub(crate) fn scan_directory_with_limits(
    options: &SyncOptions,
    limits: ScanLimits,
) -> Result<ScannedDirectory, SyncError> {
    let dir_str = options.dir.to_string_lossy();
    if dir_str.trim().is_empty() || dir_str.contains('\0') {
        return Err(SyncError::InvalidInput("Provide a valid sync directory.".into()));
    }
    let access_tier = normalize_access_tier(options.access_tier.as_deref())?;
    let exclude_prefixes = normalize_exclude_prefixes(&options.exclude_prefixes)?;

    let canonical_root = fs::canonicalize(&options.dir).map_err(|err| {
        SyncError::InvalidInput(format!(
            "Sync directory '{}' is not accessible: {err}",
            options.dir.display()
        ))
    })?;
    let root_meta = fs::metadata(&canonical_root).map_err(|err| {
        SyncError::InvalidInput(format!(
            "Could not inspect sync directory '{}': {err}",
            canonical_root.display()
        ))
    })?;
    if !root_meta.is_dir() {
        return Err(SyncError::InvalidInput(format!(
            "Sync path '{}' is not a directory.",
            canonical_root.display()
        )));
    }

    let source_project = canonical_root
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| bounded(s, 256))
        .map(str::to_owned);

    let mut visited_dirs = HashSet::new();
    visited_dirs.insert(canonical_root.clone());
    let mut budget = WalkBudget {
        limits,
        entries_seen: 0,
        total_bytes: 0,
    };
    let mut files = Vec::new();
    walk_markdown_files(
        &canonical_root,
        &canonical_root,
        "",
        0,
        &exclude_prefixes,
        options.include_index,
        &mut visited_dirs,
        &mut budget,
        &mut files,
    )?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut candidates = Vec::new();
    let mut skipped_tier_paths = Vec::new();
    let mut rejected_secrets = Vec::new();
    let mut skipped_invalid = Vec::new();
    let mut retained_paths = HashSet::new();
    let mut read_bytes: u64 = 0;

    for (rel_path, abs_path) in files {
        if !bounded(&rel_path, MAX_RECORD_ID_CHARS) || rel_path.chars().any(char::is_control) {
            skipped_invalid.push(SkippedInvalid {
                path: rel_path.clone(),
                reason: format!("Relative path exceeds {MAX_RECORD_ID_CHARS} characters or contains control characters."),
            });
            retained_paths.insert(rel_path);
            continue;
        }
        let file_len = match fs::metadata(&abs_path) {
            Ok(m) => m.len(),
            Err(err) => {
                skipped_invalid.push(SkippedInvalid {
                    path: rel_path.clone(),
                    reason: format!("Could not inspect markdown file: {err}"),
                });
                retained_paths.insert(rel_path);
                continue;
            }
        };
        read_bytes = read_bytes.saturating_add(file_len);
        if read_bytes > limits.max_total_bytes {
            return Err(SyncError::InvalidInput(format!(
                "Sync directory exceeds maximum total scanned size ({} bytes).",
                limits.max_total_bytes
            )));
        }
        if file_len > MAX_FILE_READ_BYTES {
            skipped_invalid.push(SkippedInvalid {
                path: rel_path.clone(),
                reason: format!("File exceeds maximum note size ({MAX_BODY_CHARS} characters)."),
            });
            retained_paths.insert(rel_path);
            continue;
        }
        let raw = match fs::read_to_string(&abs_path) {
            Ok(text) => text,
            Err(err) => {
                skipped_invalid.push(SkippedInvalid {
                    path: rel_path.clone(),
                    reason: format!("Could not read UTF-8 markdown file: {err}"),
                });
                retained_paths.insert(rel_path);
                continue;
            }
        };
        let body = normalize_markdown_body(&raw);
        if body.trim().is_empty() {
            skipped_invalid.push(SkippedInvalid {
                path: rel_path.clone(),
                reason: "File is empty.".into(),
            });
            retained_paths.insert(rel_path);
            continue;
        }
        if body.contains('\0') {
            skipped_invalid.push(SkippedInvalid {
                path: rel_path.clone(),
                reason: "File contains NUL bytes.".into(),
            });
            retained_paths.insert(rel_path);
            continue;
        }
        if body.chars().count() > MAX_BODY_CHARS {
            skipped_invalid.push(SkippedInvalid {
                path: rel_path.clone(),
                reason: format!("File exceeds maximum note size ({MAX_BODY_CHARS} characters)."),
            });
            retained_paths.insert(rel_path);
            continue;
        }

        let fm = frontmatter::parse(&body);
        if let Some(ref want_tier) = access_tier {
            // Strict fail-closed confidentiality wall: when --access-tier is specified,
            // ONLY notes whose YAML frontmatter explicitly declares a matching access_tier
            // are included. Missing/untiered files (including untiered CONTEXT.md) are excluded.
            let matches_tier = fm
                .access_tier
                .as_deref()
                .is_some_and(|v| v.trim().eq_ignore_ascii_case(want_tier));
            if !matches_tier {
                skipped_tier_paths.push(rel_path);
                continue;
            }
        }

        let title = extract_title(&fm, &body, &rel_path);
        if let Err(violation) = secret_scan::check_note(&title, &body, GIT_SYNC_SOURCE) {
            rejected_secrets.push(SecretRejection {
                path: rel_path.clone(),
                reason: violation.safe_message(),
            });
            retained_paths.insert(rel_path);
            continue;
        }

        let sha256 = content_sha256(&title, &body);
        candidates.push(SyncCandidate {
            record_id: rel_path,
            title,
            body,
            sha256,
        });
    }

    Ok(ScannedDirectory {
        canonical_dir: canonical_root.to_string_lossy().into_owned(),
        source_project,
        access_tier,
        dry_run: options.dry_run,
        candidates,
        skipped_tier_paths,
        rejected_secrets,
        skipped_invalid,
        retained_paths,
    })
}

#[derive(Debug)]
struct ExistingSyncNote {
    note: i64,
    revision: i64,
    title: String,
    body: String,
    archived_ms: Option<i64>,
    stored_hash: Option<String>,
}

impl ExistingSyncNote {
    fn matches_content(&self, title: &str, body: &str, sha256: &str) -> bool {
        if let Some(ref stored) = self.stored_hash
            && stored == sha256
            && self.title == title
            && self.body == body
        {
            return true;
        }
        self.title == title && self.body == body && content_sha256(&self.title, &self.body) == sha256
    }
}

fn load_existing_sync_notes(
    db: &Connection,
    project: i64,
) -> rusqlite::Result<BTreeMap<String, ExistingSyncNote>> {
    // Match any note that has at least one `git_sync` revision, while reading the note's
    // CURRENT head revision (`max(revision)`), `title`, `body`, and `archived_ms`.
    // That way, if a bot or operator manually edited a synced note (creating revision N+1
    // without `git_sync` provenance), subsequent syncs still find the existing note,
    // compare current head content against disk, and advance cleanly to revision N+2 when
    // disk differs instead of re-inserting revision 1 or creating duplicates.
    let mut stmt = db.prepare(
        "WITH sync_latest AS (
           SELECT r.note,
                  max(r.revision) AS sync_rev
           FROM note_revisions r
           WHERE r.project = ?1
             AND r.provenance IS NOT NULL
             AND json_extract(r.provenance, '$.system') = ?2
             AND typeof(json_extract(r.provenance, '$.record_id')) = 'text'
           GROUP BY r.note
         ),
         head_latest AS (
           SELECT r.note,
                  max(r.revision) AS head_rev
           FROM note_revisions r
           INNER JOIN sync_latest s ON s.note = r.note
           WHERE r.project = ?1
           GROUP BY r.note
         )
         SELECT cur.note,
                cur.revision,
                cur.title,
                cur.body,
                cur.archived_ms,
                json_extract(gs.provenance, '$.record_id') AS record_id,
                CASE
                  WHEN cur.revision = gs.revision THEN json_extract(cur.provenance, '$.revision')
                  ELSE NULL
                END AS stored_hash
         FROM head_latest h
         INNER JOIN sync_latest s ON s.note = h.note
         INNER JOIN note_revisions cur
           ON cur.project = ?1 AND cur.note = h.note AND cur.revision = h.head_rev
         INNER JOIN note_revisions gs
           ON gs.project = ?1 AND gs.note = s.note AND gs.revision = s.sync_rev
         ORDER BY cur.note ASC",
    )?;
    let mut rows = stmt.query(params![project, GIT_SYNC_SYSTEM])?;
    let mut by_record: BTreeMap<String, ExistingSyncNote> = BTreeMap::new();
    while let Some(r) = rows.next()? {
        let note: i64 = r.get(0)?;
        let revision: i64 = r.get(1)?;
        let title: String = r.get(2)?;
        let body: String = r.get(3)?;
        let archived_ms: Option<i64> = r.get(4)?;
        let record_id: String = r.get(5)?;
        let stored_hash: Option<String> = r.get(6)?;
        let entry = ExistingSyncNote {
            note,
            revision,
            title,
            body,
            archived_ms,
            stored_hash,
        };
        match by_record.get(&record_id) {
            Some(prev) if prev.archived_ms.is_none() && entry.archived_ms.is_some() => {
                // Keep active note over an archived duplicate if one ever existed.
            }
            _ => {
                by_record.insert(record_id, entry);
            }
        }
    }
    Ok(by_record)
}

/// Stage 2: Applies a pre-scanned directory snapshot to `project` inside the caller's SQLite
/// connection/transaction. When `scanned.dry_run` is true, performs zero DB writes.
pub(crate) fn apply_scanned_sync(
    db: &Connection,
    project: i64,
    scanned: &ScannedDirectory,
    now: i64,
) -> Result<SyncOutcome, SyncError> {
    let existing_by_record = load_existing_sync_notes(db, project)?;

    let mut present_record_ids: HashSet<&str> = HashSet::with_capacity(
        scanned.candidates.len() + scanned.retained_paths.len(),
    );
    for path in &scanned.retained_paths {
        present_record_ids.insert(path.as_str());
    }

    let mut inserted_paths = Vec::new();
    let mut updated_paths = Vec::new();
    let mut archived_paths = Vec::new();
    let mut unchanged = 0usize;
    let mut changed_proposals = Vec::new();

    for cand in &scanned.candidates {
        present_record_ids.insert(cand.record_id.as_str());
        let provenance = Provenance {
            system: GIT_SYNC_SYSTEM.to_owned(),
            record_id: cand.record_id.clone(),
            source_project: scanned.source_project.clone(),
            revision: Some(cand.sha256.clone()),
            created_ms: None,
            updated_ms: Some(now),
            links: Vec::new(),
            attachment_sha256: Vec::new(),
        };
        let provenance_json = serde_json::to_string(&provenance).map_err(|err| {
            SyncError::InvalidInput(format!("Failed to serialize provenance: {err}"))
        })?;

        match existing_by_record.get(&cand.record_id) {
            None => {
                if !scanned.dry_run {
                    let req_key = sync_request_key(&cand.record_id, 1, &cand.sha256);
                    let proposal_id: i64 = db.query_row(
                        "INSERT INTO note_proposals
                         (project,note,base,author,author_name,launch,request_key,title,body,source,proposed_ms,state,provenance)
                         VALUES(?1,NULL,NULL,?2,?3,0,?4,?5,?6,?7,?8,'approved',?9)
                         RETURNING id",
                        params![
                            project,
                            SYNC_AUTHOR_ID,
                            SYNC_AUTHOR_NAME,
                            req_key,
                            cand.title,
                            cand.body,
                            GIT_SYNC_SOURCE,
                            now,
                            provenance_json
                        ],
                        |r| r.get(0),
                    )?;
                    db.execute(
                        "INSERT INTO note_revisions
                         (proposal,project,note,revision,title,body,source,author,author_name,proposed_ms,approved_by,approved_ms,provenance)
                         SELECT id,project,id,1,title,body,source,author,author_name,proposed_ms,?3,?4,provenance
                         FROM note_proposals WHERE project=?1 AND id=?2",
                        params![project, proposal_id, SYNC_APPROVED_BY, now],
                    )?;
                    retrieval::sync_fts_row(db, proposal_id)?;
                    links::sync_revision_links(
                        db,
                        project,
                        proposal_id,
                        proposal_id,
                        &cand.title,
                        &cand.body,
                        Some(&cand.record_id),
                    )?;
                    changed_proposals.push(proposal_id);
                }
                inserted_paths.push(cand.record_id.clone());
            }
            Some(existing)
                if existing.archived_ms.is_none()
                    && existing.matches_content(&cand.title, &cand.body, &cand.sha256) =>
            {
                unchanged += 1;
            }
            Some(existing) => {
                if !scanned.dry_run {
                    let next_rev = existing.revision + 1;
                    let req_key = sync_request_key(&cand.record_id, next_rev, &cand.sha256);
                    let proposal_id: i64 = db.query_row(
                        "INSERT INTO note_proposals
                         (project,note,base,author,author_name,launch,request_key,title,body,source,proposed_ms,state,provenance)
                         VALUES(?1,?2,?3,?4,?5,0,?6,?7,?8,?9,?10,'approved',?11)
                         RETURNING id",
                        params![
                            project,
                            existing.note,
                            existing.revision,
                            SYNC_AUTHOR_ID,
                            SYNC_AUTHOR_NAME,
                            req_key,
                            cand.title,
                            cand.body,
                            GIT_SYNC_SOURCE,
                            now,
                            provenance_json
                        ],
                        |r| r.get(0),
                    )?;
                    db.execute(
                        "INSERT INTO note_revisions
                         (proposal,project,note,revision,title,body,source,author,author_name,proposed_ms,approved_by,approved_ms,provenance)
                         SELECT id,project,coalesce(note,id),coalesce(base,0)+1,title,body,source,author,author_name,proposed_ms,?3,?4,provenance
                         FROM note_proposals WHERE project=?1 AND id=?2",
                        params![project, proposal_id, SYNC_APPROVED_BY, now],
                    )?;
                    archive_superseded_revisions(db, project, existing.note, next_rev, now)?;
                    retrieval::sync_fts_row(db, proposal_id)?;
                    links::sync_revision_links(
                        db,
                        project,
                        proposal_id,
                        existing.note,
                        &cand.title,
                        &cand.body,
                        Some(&cand.record_id),
                    )?;
                    changed_proposals.push(proposal_id);
                }
                updated_paths.push(cand.record_id.clone());
            }
        }
    }

    // Archive active sync-managed notes whose record_id is no longer in the active matched set.
    // Non-sync manual notes are never in `existing_by_record` and remain untouched.
    for (record_id, existing) in &existing_by_record {
        if existing.archived_ms.is_none() && !present_record_ids.contains(record_id.as_str()) {
            if !scanned.dry_run {
                archive_note(db, project, existing.note, true, now)?;
            }
            archived_paths.push(record_id.clone());
        }
    }

    let inserted = inserted_paths.len();
    let updated = updated_paths.len();
    let archived = archived_paths.len();
    let mutated = !scanned.dry_run && (inserted > 0 || updated > 0 || archived > 0);

    let report = SyncReport {
        project,
        dir: scanned.canonical_dir.clone(),
        access_tier: scanned.access_tier.clone(),
        dry_run: scanned.dry_run,
        inserted,
        updated,
        unchanged,
        archived,
        skipped_tier: scanned.skipped_tier_paths.len(),
        rejected_secret: scanned.rejected_secrets.len(),
        inserted_paths,
        updated_paths,
        archived_paths,
        skipped_tier_paths: scanned.skipped_tier_paths.clone(),
        rejected_secrets: scanned.rejected_secrets.clone(),
        skipped_invalid: scanned.skipped_invalid.clone(),
    };

    Ok(SyncOutcome {
        report,
        changed_proposals,
        mutated,
    })
}

/// Convenience entry point for synchronous callers (CLI local DB fallback and unit tests).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn sync_directory(
    db: &Connection,
    project: i64,
    options: &SyncOptions,
    now: i64,
) -> Result<SyncOutcome, SyncError> {
    let scanned = scan_directory(options)?;
    apply_scanned_sync(db, project, &scanned, now)
}

// ---- CLI argument parsing & execution (HTTP live-server first, local SQLite fallback)

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyncCliArgs {
    pub(crate) project: String,
    pub(crate) dir: PathBuf,
    pub(crate) access_tier: Option<String>,
    pub(crate) exclude_prefixes: Vec<String>,
    pub(crate) include_index: bool,
    pub(crate) dry_run: bool,
    pub(crate) json: bool,
    pub(crate) db_path: Option<PathBuf>,
}

pub(crate) fn parse_cli_args(
    mut args: impl Iterator<Item = OsString>,
) -> Result<SyncCliArgs, String> {
    let mut project: Option<String> = None;
    let mut dir: Option<PathBuf> = None;
    let mut access_tier: Option<String> = None;
    let mut exclude_prefixes: Vec<String> = Vec::new();
    let mut include_index = false;
    let mut dry_run = false;
    let mut json = false;
    let mut db_path: Option<PathBuf> = None;

    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--project") => {
                project = Some(
                    args.next()
                        .and_then(|v| v.into_string().ok())
                        .ok_or("Provide a project name or ID after --project.")?,
                );
            }
            Some("--dir") => {
                dir = Some(PathBuf::from(
                    args.next().ok_or("Provide a directory path after --dir.")?,
                ));
            }
            Some("--access-tier") => {
                access_tier = Some(
                    args.next()
                        .and_then(|v| v.into_string().ok())
                        .ok_or("Provide an access tier after --access-tier.")?,
                );
            }
            Some("--exclude-prefix") => {
                let prefix = args
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .ok_or("Provide a relative path prefix after --exclude-prefix.")?;
                exclude_prefixes.push(prefix);
            }
            Some("--include-index") => include_index = true,
            Some("--dry-run") => dry_run = true,
            Some("--json") => json = true,
            Some("--db") => {
                db_path = Some(PathBuf::from(
                    args.next().ok_or("Provide a SQLite path after --db.")?,
                ));
            }
            other => {
                let bad = other.unwrap_or("<non-utf8>");
                return Err(format!(
                    "Unknown flag `{bad}` for `notes sync`. Usage: swarmhub-herdr {CLI_USAGE}"
                ));
            }
        }
    }

    let project =
        project.ok_or_else(|| format!("Missing --project. Usage: swarmhub-herdr {CLI_USAGE}"))?;
    let dir = dir.ok_or_else(|| format!("Missing --dir. Usage: swarmhub-herdr {CLI_USAGE}"))?;

    Ok(SyncCliArgs {
        project,
        dir,
        access_tier,
        exclude_prefixes,
        include_index,
        dry_run,
        json,
        db_path,
    })
}

fn discover_workspace_token() -> Option<String> {
    if let Ok(token) = std::env::var(crate::TOKEN_ENV) {
        let t = token.trim();
        if !t.is_empty() {
            return Some(t.to_owned());
        }
    }
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    let token_path = config_dir.join("swarmhub-herdr/token");
    let raw = fs::read_to_string(token_path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn discover_workspace_origin() -> Result<String, String> {
    if let Ok(url) = std::env::var("SWARMHUB_URL") {
        let trimmed = url.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    let port = std::env::var("SWARMHUB_PORT")
        .unwrap_or_else(|_| "8787".into())
        .parse::<u16>()
        .map_err(|_| "SWARMHUB_PORT must be a valid port number.".to_owned())?;
    Ok(format!("http://127.0.0.1:{port}"))
}

enum HttpSyncAttempt {
    Done(SyncReport),
    ServerError(String),
    Unreachable,
}

fn try_http_sync(
    origin: &str,
    token: &str,
    project_spec: &str,
    canonical_dir: &str,
    cli: &SyncCliArgs,
) -> Result<HttpSyncAttempt, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Could not start the workspace HTTP client.".to_owned())?;

    runtime.block_on(async {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(HTTP_SYNC_TIMEOUT)
            .build()
            .map_err(|_| "Could not build workspace HTTP client.".to_owned())?;

        // Resolve project ID (accept numeric ID or project name via /api/library/note-projects).
        let project_id = if let Ok(id) = project_spec.parse::<i64>()
            && id > 0
        {
            id
        } else {
            let list_resp = match client
                .get(format!("{origin}/api/library/note-projects"))
                .bearer_auth(token)
                .send()
                .await
            {
                Ok(r) => r,
                Err(err) if err.is_connect() => return Ok(HttpSyncAttempt::Unreachable),
                Err(err) => {
                    return Ok(HttpSyncAttempt::ServerError(format!(
                        "Workspace request failed: {err}"
                    )));
                }
            };
            if !list_resp.status().is_success() {
                let status = list_resp.status();
                let body = list_resp.text().await.unwrap_or_default();
                return Ok(HttpSyncAttempt::ServerError(format!(
                    "Workspace returned HTTP {status} while listing projects: {}",
                    body.trim()
                )));
            }
            let bytes = list_resp
                .bytes()
                .await
                .map_err(|_| "Could not read workspace project list.".to_owned())?;
            let projects: Vec<serde_json::Value> = serde_json::from_slice(&bytes)
                .map_err(|_| "Could not parse workspace project list.".to_owned())?;
            let Some(found) = projects.iter().find_map(|p| {
                let name = p.get("name")?.as_str()?;
                if name.eq_ignore_ascii_case(project_spec) {
                    p.get("id")?.as_i64()
                } else {
                    None
                }
            }) else {
                return Ok(HttpSyncAttempt::ServerError(format!(
                    "No project found named '{project_spec}'."
                )));
            };
            found
        };

        let payload = serde_json::json!({
            "dir": canonical_dir,
            "access_tier": cli.access_tier,
            "exclude_prefixes": cli.exclude_prefixes,
            "include_index": cli.include_index,
            "dry_run": cli.dry_run,
        });

        let response = match client
            .post(format!("{origin}/api/projects/{project_id}/notes/sync"))
            .header(reqwest::header::ORIGIN, origin)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("x-swarmhub-actor", SYNC_AUTHOR_ID)
            .bearer_auth(token)
            .body(payload.to_string())
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) if err.is_connect() => return Ok(HttpSyncAttempt::Unreachable),
            Err(err) => {
                return Ok(HttpSyncAttempt::ServerError(format!(
                    "Workspace sync request failed: {err}"
                )));
            }
        };

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Ok(HttpSyncAttempt::ServerError(format!(
                "Workspace returned HTTP {status}: {}",
                body.trim()
            )));
        }

        let bytes = response
            .bytes()
            .await
            .map_err(|err| format!("Could not read workspace sync response: {err}"))?;
        let report: SyncReport = serde_json::from_slice(&bytes)
            .map_err(|err| format!("Could not parse workspace sync response: {err}"))?;
        Ok(HttpSyncAttempt::Done(report))
    })
}

fn print_sync_report(report: &SyncReport, as_json: bool) -> Result<(), Box<dyn std::error::Error>> {
    if as_json {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    let prefix = if report.dry_run { "[dry-run] " } else { "" };
    let tier_label = report
        .access_tier
        .as_deref()
        .map(|t| format!(" (tier={t})"))
        .unwrap_or_default();
    println!(
        "{prefix}Synced project {}{tier_label} from {}: inserted={}, updated={}, unchanged={}, archived={}, skipped_tier={}, rejected_secret={}",
        report.project,
        report.dir,
        report.inserted,
        report.updated,
        report.unchanged,
        report.archived,
        report.skipped_tier,
        report.rejected_secret,
    );
    for rej in &report.rejected_secrets {
        eprintln!("  [secret-rejected] {}: {}", rej.path, rej.reason);
    }
    for inv in &report.skipped_invalid {
        eprintln!("  [skipped-invalid] {}: {}", inv.path, inv.reason);
    }
    Ok(())
}

pub(crate) fn run_cli(
    args: impl Iterator<Item = OsString>,
) -> Result<(), Box<dyn std::error::Error>> {
    let cli = parse_cli_args(args)?;
    let canonical_dir = fs::canonicalize(&cli.dir).map_err(|err| {
        format!(
            "Sync directory '{}' is not accessible: {err}",
            cli.dir.display()
        )
    })?;
    let canonical_dir_str = canonical_dir.to_string_lossy().into_owned();

    // Prefer calling the running workspace HTTP endpoint when --db is not passed so live
    // vector caches are invalidated and background chunk embedding starts immediately.
    if cli.db_path.is_none()
        && let Some(token) = discover_workspace_token()
    {
        let origin = discover_workspace_origin()?;
        match try_http_sync(&origin, &token, &cli.project, &canonical_dir_str, &cli)? {
            HttpSyncAttempt::Done(report) => {
                return print_sync_report(&report, cli.json);
            }
            HttpSyncAttempt::ServerError(msg) => {
                return Err(msg.into());
            }
            HttpSyncAttempt::Unreachable => {
                // Fall back cleanly to direct local SQLite sync when server is offline.
            }
        }
    }

    let options = SyncOptions {
        dir: canonical_dir,
        access_tier: cli.access_tier,
        exclude_prefixes: cli.exclude_prefixes,
        include_index: cli.include_index,
        dry_run: cli.dry_run,
    };
    let scanned = scan_directory(&options)?;
    let (mut db, project_id) = resolve_cli_db_and_project(cli.db_path, &cli.project)?;
    let behavior = if options.dry_run {
        rusqlite::TransactionBehavior::Deferred
    } else {
        rusqlite::TransactionBehavior::Immediate
    };
    let tx = db.transaction_with_behavior(behavior)?;
    let outcome = apply_scanned_sync(&tx, project_id, &scanned, history::now())?;
    tx.commit()?;
    print_sync_report(&outcome.report, cli.json)
}
