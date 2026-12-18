//! Rename files and directories whose names were mis-decoded between encodings.
//!
//! Windows file names are stored as UTF-16, so a garbled name is repaired by
//! encoding the current name back with the encoding it was wrongly decoded as
//! (`--from`), then strictly decoding those bytes with the target encoding
//! (`--to`).

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use encoding_rs::Encoding;
use ignore::WalkBuilder;

use crate::cli::{RenameArgs, merge_excludes};
use crate::color::{ColorWhen, paint_label};
use crate::detect::normalize_encoding_name;
use crate::encodings;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    Unchanged,
    EncodeUnmappable,
    DecodeMalformed,
    InvalidTarget(String),
    NoCandidate,
    /// Several distinct results scored equally well; auto-detection refuses to guess.
    Ambiguous(Vec<String>),
    NonUnicode,
    Symlink,
    SpecialFile,
    WalkError(String),
}

#[derive(Debug, Clone)]
pub enum NameDecision {
    Changed {
        new_name: String,
        /// Source encoding chosen by auto-detection (`None` in explicit mode).
        from_label: Option<String>,
    },
    Skipped(SkipReason),
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub depth: usize,
    pub is_dir: bool,
}

#[derive(Debug, Clone)]
pub struct SkipRecord {
    pub path: PathBuf,
    pub reason: SkipReason,
}

#[derive(Debug, Clone)]
pub struct RenameOp {
    pub parent: PathBuf,
    pub old_path: PathBuf,
    /// Fully-resolved final path (ancestor renames applied); display only.
    pub new_path: PathBuf,
    pub old_name: String,
    pub new_name: String,
    pub depth: usize,
    pub is_dir: bool,
    pub from_label: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Conflict {
    pub path: PathBuf,
    pub new_name: String,
    pub reason: String,
}

#[derive(Debug)]
pub struct Plan {
    pub ops: Vec<RenameOp>,
    pub conflicts: Vec<Conflict>,
    pub skipped: Vec<SkipRecord>,
    pub scanned: usize,
}

#[derive(Debug)]
pub struct Scan {
    pub entries: Vec<Entry>,
    pub skipped: Vec<SkipRecord>,
    pub scanned: usize,
}

pub enum RepairMode {
    Explicit {
        from_label: String,
        from: &'static Encoding,
        to_label: String,
        to: &'static Encoding,
    },
    Auto {
        to_label: String,
        to: &'static Encoding,
        sources: Vec<(&'static str, &'static Encoding)>,
    },
}

impl RepairMode {
    fn to_label(&self) -> &str {
        match self {
            Self::Explicit { to_label, .. } | Self::Auto { to_label, .. } => to_label,
        }
    }

    fn evaluate(&self, name: &str) -> NameDecision {
        match self {
            Self::Explicit { from, to, .. } => repair_name(name, from, to),
            Self::Auto { to, sources, .. } => auto_repair_name(name, to, sources),
        }
    }
}

/// Encode `name` strictly with `enc`; `None` if unmappable or `enc` has no native encoder.
pub fn encode_strict(name: &str, enc: &'static Encoding) -> Option<Vec<u8>> {
    if !std::ptr::eq(enc.output_encoding(), enc) {
        return None;
    }
    let (bytes, used, had_errors) = enc.encode(name);
    if had_errors || !std::ptr::eq(used, enc) {
        return None;
    }
    Some(bytes.into_owned())
}

/// Decode `bytes` strictly with `enc`; `None` on any malformed input.
pub fn decode_strict(bytes: &[u8], enc: &'static Encoding) -> Option<String> {
    enc.decode_without_bom_handling_and_without_replacement(bytes)
        .map(|s| s.into_owned())
}

/// Repair `name` in explicit mode: current name = bytes decoded as `from`.
pub fn repair_name(name: &str, from: &'static Encoding, to: &'static Encoding) -> NameDecision {
    let Some(bytes) = encode_strict(name, from) else {
        return NameDecision::Skipped(SkipReason::EncodeUnmappable);
    };
    let Some(decoded) = decode_strict(&bytes, to) else {
        return NameDecision::Skipped(SkipReason::DecodeMalformed);
    };
    if decoded == name {
        return NameDecision::Skipped(SkipReason::Unchanged);
    }
    if let Err(msg) = validate_component(&decoded, cfg!(windows)) {
        return NameDecision::Skipped(SkipReason::InvalidTarget(msg));
    }
    NameDecision::Changed {
        new_name: decoded,
        from_label: None,
    }
}

struct AutoMatch {
    from_label: &'static str,
    new_name: String,
    /// Text plausibility penalty of `new_name` (lower is better).
    penalty: u32,
    confirmed: bool,
    chaos: f32,
    coherence: f32,
}

impl AutoMatch {
    /// Ordering of candidate quality: `Less` means `self` is the better repair.
    fn cmp_score(&self, other: &Self) -> Ordering {
        self.penalty
            .cmp(&other.penalty)
            .then_with(|| other.confirmed.cmp(&self.confirmed))
            .then_with(|| self.chaos.total_cmp(&other.chaos))
            .then_with(|| other.coherence.total_cmp(&self.coherence))
    }
}

/// Penalize characters that are implausible in a real file name. Lower is better.
///
/// The penalties stay script-agnostic: any alphabetic character is fine, while
/// private-use characters, rare Latin extension blocks, box-drawing/symbols,
/// fullwidth forms and odd casing transitions are penalized.
pub fn text_penalty(text: &str) -> u32 {
    let mut penalty = 0u32;
    let mut previous: Option<char> = None;
    for ch in text.chars() {
        penalty += char_penalty(ch);
        if ch.is_uppercase() && !ch.is_ascii() && previous.is_some_and(|p| p.is_lowercase()) {
            penalty += 1;
        }
        previous = Some(ch);
    }
    penalty
}

fn char_penalty(ch: char) -> u32 {
    if ch.is_ascii() {
        return 0;
    }
    let code = ch as u32;
    match code {
        0xE000..=0xF8FF => 4, // private use area
        0x0180..=0x024F => 2, // Latin Extended-B / IPA (rare in names)
        0x2100..=0x2BFF => 1, // symbols, arrows, box drawing, shapes
        0xF900..=0xFAFF => 1, // CJK compatibility ideographs
        0xFF01..=0xFF9F => 1, // fullwidth / halfwidth forms
        0x2000..=0x206F | 0x20A0..=0x20CF | 0x3000..=0x303F | 0x1F000..=0x1FAFF => 0,
        _ if ch.is_alphabetic() || ch.is_numeric() => 0, // any script's letters/digits
        _ => 1,
    }
}

/// Auto-source tie-break order: common legacy encodings first, ISO-8859 last.
const AUTO_SOURCE_PREFERENCE: &[&str] = &[
    "gbk",
    "big5",
    "shift_jis",
    "euc-jp",
    "euc-kr",
    "windows-1252",
    "windows-1250",
    "windows-1251",
    "windows-1253",
    "windows-1254",
    "windows-1255",
    "windows-1256",
    "windows-1257",
    "windows-1258",
    "windows-874",
    "koi8-r",
    "koi8-u",
    "x-mac-cyrillic",
    "macintosh",
    "ibm866",
];

/// Never used as auto-detected sources:
/// - `utf-8`: decoding bytes as UTF-8 never produces mojibake (invalid bytes become U+FFFD),
///   so "from UTF-8" only turns clean text into garbage.
/// - `iso-2022-jp`: its escape sequences always yield control characters in the result.
/// - `utf-16le`/`utf-16be`: handled by the `output_encoding()` check below.
const AUTO_SOURCE_EXCLUDED: &[&str] = &["utf-8", "iso-2022-jp", "utf-16le", "utf-16be"];

/// Encodings usable as `--from` in auto mode: real encoders only, aliases deduped,
/// in preference order (which also breaks score ties).
pub fn usable_source_encodings() -> Vec<(&'static str, &'static Encoding)> {
    let mut out: Vec<(&'static str, &'static Encoding)> = Vec::new();
    for name in AUTO_SOURCE_PREFERENCE
        .iter()
        .copied()
        .chain(encodings::SUPPORTED.iter().copied())
    {
        if AUTO_SOURCE_EXCLUDED.contains(&name) || !encodings::is_supported(name) {
            continue;
        }
        let Ok(enc) = encodings::lookup_encoding(name) else {
            continue;
        };
        if !std::ptr::eq(enc.output_encoding(), enc) {
            continue;
        }
        // "ascii" is a WHATWG label for windows-1252: keep the first (preferred) label.
        if out.iter().any(|(_, existing)| std::ptr::eq(*existing, enc)) {
            continue;
        }
        out.push((name, enc));
    }
    out
}

/// Score candidate bytes: does the detector agree with `to`, and how clean is the text?
fn score_bytes(bytes: &[u8], to_norm: &str) -> (bool, f32, f32) {
    match charset_normalizer_rs::from_bytes(bytes, None) {
        Ok(results) => match results.get_best() {
            Some(best) => {
                let detected = normalize_encoding_name(best.encoding());
                let confirmed = detected.eq_ignore_ascii_case(to_norm);
                (confirmed, best.chaos(), best.coherence())
            }
            None => (false, 1.0, 0.0),
        },
        Err(_) => (false, 1.0, 0.0),
    }
}

/// Repair `name` in auto mode: try every usable source encoding, pick the most plausible.
///
/// Sources that recover the exact same bytes are equivalent and collapse to the first
/// (preferred) label. Distinct results that score equally well are reported as
/// ambiguous instead of guessing.
pub fn auto_repair_name(
    name: &str,
    to: &'static Encoding,
    sources: &[(&'static str, &'static Encoding)],
) -> NameDecision {
    let to_norm = normalize_encoding_name(to.name());
    let mut best: Option<AutoMatch> = None;
    let mut tied: Vec<AutoMatch> = Vec::new();
    let mut seen_bytes: Vec<Vec<u8>> = Vec::new();

    for (label, enc) in sources {
        let Some(bytes) = encode_strict(name, enc) else {
            continue;
        };
        if seen_bytes.contains(&bytes) {
            continue;
        }
        seen_bytes.push(bytes.clone());
        let Some(candidate) = decode_strict(&bytes, to) else {
            continue;
        };
        if candidate == name {
            continue;
        }
        if validate_component(&candidate, cfg!(windows)).is_err() {
            continue;
        }
        let penalty = text_penalty(&candidate);
        let (confirmed, chaos, coherence) = score_bytes(&bytes, &to_norm);
        let candidate_match = AutoMatch {
            from_label: label,
            new_name: candidate,
            penalty,
            confirmed,
            chaos,
            coherence,
        };
        match &best {
            None => best = Some(candidate_match),
            Some(current) => match candidate_match.cmp_score(current) {
                Ordering::Less => {
                    best = Some(candidate_match);
                    tied.clear();
                }
                Ordering::Equal if candidate_match.new_name != current.new_name => {
                    tied.push(candidate_match);
                }
                _ => {}
            },
        }
    }

    match best {
        Some(best) if !tied.is_empty() => {
            let mut options = vec![format!("{} -> {}", best.from_label, best.new_name)];
            for candidate in tied {
                let option = format!("{} -> {}", candidate.from_label, candidate.new_name);
                if !options.contains(&option) {
                    options.push(option);
                }
            }
            NameDecision::Skipped(SkipReason::Ambiguous(options))
        }
        Some(best) => NameDecision::Changed {
            new_name: best.new_name,
            from_label: Some(best.from_label.to_string()),
        },
        None => NameDecision::Skipped(SkipReason::NoCandidate),
    }
}

fn is_reserved_device_name(stem: &str) -> bool {
    matches!(stem, "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}

/// Validate that `name` is a legal single path component.
///
/// Separators, NUL, control characters, empty, `.` and `..` are always rejected.
/// `windows_rules` additionally enforces Windows restrictions (`< > : " \ | ? *`,
/// trailing space/dot, reserved device names, 255 UTF-16 code units).
pub fn validate_component(name: &str, windows_rules: bool) -> Result<(), String> {
    if name.is_empty() {
        return Err("empty name".to_string());
    }
    if name == "." || name == ".." {
        return Err("relative path component".to_string());
    }
    if name.contains('/') || name.contains('\0') {
        return Err("contains path separator or NUL".to_string());
    }
    if name.chars().any(char::is_control) {
        return Err("contains control characters".to_string());
    }
    if windows_rules {
        if name
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*'))
        {
            return Err("contains characters not allowed on Windows".to_string());
        }
        if name.ends_with(' ') || name.ends_with('.') {
            return Err("ends with space or dot".to_string());
        }
        let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
        let stem_upper = stem.to_ascii_uppercase();
        if is_reserved_device_name(&stem_upper) {
            return Err(format!("reserved Windows device name: {stem_upper}"));
        }
        if name.encode_utf16().count() > 255 {
            return Err("longer than 255 UTF-16 code units".to_string());
        }
    }
    Ok(())
}

/// Collation key for a name: case-insensitive on Windows, exact elsewhere.
pub fn name_key(name: &str) -> String {
    if cfg!(windows) {
        name.to_lowercase()
    } else {
        name.to_string()
    }
}

fn path_exists(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(err) => err.kind() != io::ErrorKind::NotFound,
    }
}

fn unique_temp_path(parent: &Path) -> PathBuf {
    let pid = std::process::id();
    for n in 0u64..100_000 {
        let candidate = parent.join(format!(".ecd-tmp-{pid}-{n}"));
        if !path_exists(&candidate) {
            return candidate;
        }
    }
    parent.join(format!(".ecd-tmp-{pid}-fallback"))
}

/// Walk the requested roots and collect files and directories (never the roots themselves).
pub fn collect_entries(args: &RenameArgs) -> Result<Scan> {
    let mut canonical_roots: Vec<(PathBuf, PathBuf)> = Vec::new();
    for root in &args.dirs {
        let meta =
            fs::metadata(root).with_context(|| format!("path not found: {}", root.display()))?;
        if !meta.is_dir() {
            anyhow::bail!("not a directory: {}", root.display());
        }
        let canon =
            fs::canonicalize(root).with_context(|| format!("cannot resolve {}", root.display()))?;
        for (other_canon, other_root) in &canonical_roots {
            if canon.starts_with(other_canon) || other_canon.starts_with(&canon) {
                anyhow::bail!(
                    "overlapping scan roots: {} and {}",
                    root.display(),
                    other_root.display()
                );
            }
        }
        canonical_roots.push((canon, root.clone()));
    }

    let excludes = merge_excludes(args.no_default_excludes, &args.excludes);
    let mut entries = Vec::new();
    let mut skipped = Vec::new();

    for root in &args.dirs {
        let excludes = excludes.clone();
        let mut builder = WalkBuilder::new(root);
        builder.standard_filters(false);
        builder.follow_links(false);
        if !args.recursive {
            builder.max_depth(Some(1));
        }
        builder.filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            if !is_dir {
                return true;
            }
            // Never descend into symlinks/junctions.
            if let Ok(meta) = fs::symlink_metadata(entry.path())
                && meta.file_type().is_symlink()
            {
                return false;
            }
            !excludes
                .iter()
                .any(|name| entry.file_name().to_string_lossy() == name.as_str())
        });

        for result in builder.build() {
            let dent = match result {
                Ok(dent) => dent,
                Err(err) => {
                    let message = err.to_string();
                    let path = match err {
                        ignore::Error::WithPath { path, .. } => path,
                        _ => root.clone(),
                    };
                    skipped.push(SkipRecord {
                        path,
                        reason: SkipReason::WalkError(message),
                    });
                    continue;
                }
            };
            if dent.depth() == 0 {
                continue;
            }
            let path = dent.path().to_path_buf();
            let file_type = match fs::symlink_metadata(&path) {
                Ok(meta) => meta.file_type(),
                Err(err) => {
                    skipped.push(SkipRecord {
                        path,
                        reason: SkipReason::WalkError(err.to_string()),
                    });
                    continue;
                }
            };
            if file_type.is_symlink() {
                skipped.push(SkipRecord {
                    path,
                    reason: SkipReason::Symlink,
                });
                continue;
            }
            if !file_type.is_file() && !file_type.is_dir() {
                skipped.push(SkipRecord {
                    path,
                    reason: SkipReason::SpecialFile,
                });
                continue;
            }
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string);
            let Some(name) = name else {
                skipped.push(SkipRecord {
                    path,
                    reason: SkipReason::NonUnicode,
                });
                continue;
            };
            entries.push(Entry {
                path,
                name,
                depth: dent.depth(),
                is_dir: file_type.is_dir(),
            });
        }
    }

    let scanned = entries.len() + skipped.len();
    Ok(Scan {
        entries,
        skipped,
        scanned,
    })
}

fn read_child_keys(parent: &Path) -> io::Result<HashSet<String>> {
    let mut keys = HashSet::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name();
        keys.insert(name_key(&name.to_string_lossy()));
    }
    Ok(keys)
}

/// Drop ops that would overwrite existing entries or collide with each other.
fn resolve_conflicts(ops: &mut Vec<RenameOp>) -> Vec<Conflict> {
    let mut conflicts = Vec::new();
    let mut alive = vec![true; ops.len()];
    let mut by_parent: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    for (i, op) in ops.iter().enumerate() {
        by_parent.entry(op.parent.clone()).or_default().push(i);
    }

    for (parent, indices) in &by_parent {
        let children = match read_child_keys(parent) {
            Ok(children) => children,
            Err(err) => {
                for &i in indices {
                    if alive[i] {
                        alive[i] = false;
                        conflicts.push(Conflict {
                            path: ops[i].old_path.clone(),
                            new_name: ops[i].new_name.clone(),
                            reason: format!("cannot read directory {}: {err}", parent.display()),
                        });
                    }
                }
                continue;
            }
        };

        // Two entries renamed to the same name (case-insensitively on Windows).
        let mut by_target: HashMap<String, Vec<usize>> = HashMap::new();
        for &i in indices {
            by_target
                .entry(name_key(&ops[i].new_name))
                .or_default()
                .push(i);
        }
        for idxs in by_target.values() {
            if idxs.len() < 2 {
                continue;
            }
            for &i in idxs {
                if alive[i] {
                    alive[i] = false;
                    conflicts.push(Conflict {
                        path: ops[i].old_path.clone(),
                        new_name: ops[i].new_name.clone(),
                        reason: format!("multiple entries would be renamed to {}", ops[i].new_name),
                    });
                }
            }
        }

        // Occupied targets: conflict unless another live op moves that entry away.
        loop {
            let mut changed = false;
            for &i in indices {
                if !alive[i] {
                    continue;
                }
                let src_key = name_key(&ops[i].old_name);
                let tgt_key = name_key(&ops[i].new_name);
                if src_key == tgt_key {
                    continue; // case-only rename
                }
                if !children.contains(&tgt_key) {
                    continue;
                }
                let freed_by_op = indices.iter().any(|&j| {
                    j != i
                        && alive[j]
                        && name_key(&ops[j].old_name) == tgt_key
                        && name_key(&ops[j].new_name) != name_key(&ops[j].old_name)
                });
                if freed_by_op {
                    continue;
                }
                alive[i] = false;
                changed = true;
                conflicts.push(Conflict {
                    path: ops[i].old_path.clone(),
                    new_name: ops[i].new_name.clone(),
                    reason: format!(
                        "target already exists: {}",
                        parent.join(&ops[i].new_name).display()
                    ),
                });
            }
            if !changed {
                break;
            }
        }
    }

    let mut idx = 0usize;
    ops.retain(|_| {
        let keep = alive[idx];
        idx += 1;
        keep
    });
    conflicts
}

fn resolved_path(path: &Path, renames: &HashMap<PathBuf, String>) -> PathBuf {
    if let Some(new_name) = renames.get(path) {
        let parent = path
            .parent()
            .map(|p| resolved_path(p, renames))
            .unwrap_or_default();
        parent.join(new_name)
    } else {
        path.to_path_buf()
    }
}

pub fn build_plan(scan: Scan, mode: &RepairMode) -> Plan {
    let scanned = scan.scanned;
    let mut skipped = scan.skipped;
    let mut ops = Vec::new();

    for entry in scan.entries {
        match mode.evaluate(&entry.name) {
            NameDecision::Changed {
                new_name,
                from_label,
            } => {
                let parent = entry
                    .path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."));
                ops.push(RenameOp {
                    parent,
                    old_path: entry.path,
                    new_path: PathBuf::new(),
                    old_name: entry.name,
                    new_name,
                    depth: entry.depth,
                    is_dir: entry.is_dir,
                    from_label,
                });
            }
            NameDecision::Skipped(reason) => skipped.push(SkipRecord {
                path: entry.path,
                reason,
            }),
        }
    }

    ops.sort_by(|a, b| a.old_path.cmp(&b.old_path));
    skipped.sort_by(|a, b| a.path.cmp(&b.path));

    let mut conflicts = resolve_conflicts(&mut ops);

    let renames: HashMap<PathBuf, String> = ops
        .iter()
        .map(|op| (op.old_path.clone(), op.new_name.clone()))
        .collect();
    for op in &mut ops {
        let parent = resolved_path(&op.parent, &renames);
        op.new_path = parent.join(&op.new_name);
    }

    conflicts.sort_by(|a, b| a.path.cmp(&b.path));
    Plan {
        ops,
        conflicts,
        skipped,
        scanned,
    }
}

#[derive(Debug, Default)]
pub struct ExecReport {
    pub renamed: usize,
    pub failed: usize,
    pub errors: Vec<(PathBuf, String)>,
}

/// Execute the planned renames, deepest parent directories first.
///
/// Every rename touches only the basename inside its original parent; children are
/// processed before their parent directory is renamed.
pub fn execute_plan(plan: &Plan) -> ExecReport {
    let mut report = ExecReport::default();
    let mut groups: BTreeMap<PathBuf, Vec<&RenameOp>> = BTreeMap::new();
    for op in &plan.ops {
        groups.entry(op.parent.clone()).or_default().push(op);
    }
    let mut ordered: Vec<(usize, PathBuf, Vec<&RenameOp>)> = groups
        .into_iter()
        .map(|(parent, ops)| (ops[0].depth, parent, ops))
        .collect();
    ordered.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    for (_, parent, ops) in ordered {
        execute_group(&parent, &ops, &mut report);
    }
    report
}

fn execute_group(parent: &Path, ops: &[&RenameOp], report: &mut ExecReport) {
    #[derive(Clone, PartialEq, Eq)]
    enum State {
        Pending,
        Staged(PathBuf),
        Done,
        Failed,
    }

    let n = ops.len();
    if n == 0 {
        return;
    }
    let src_keys: Vec<String> = ops.iter().map(|op| name_key(&op.old_name)).collect();
    let tgt_keys: Vec<String> = ops.iter().map(|op| name_key(&op.new_name)).collect();
    let deps: Vec<Option<usize>> = (0..n)
        .map(|i| {
            (0..n).find(|&j| j != i && tgt_keys[i] == src_keys[j] && tgt_keys[j] != src_keys[j])
        })
        .collect();
    let mut state = vec![State::Pending; n];

    let max_iters = 8 * n + 16;
    for _ in 0..max_iters {
        if state
            .iter()
            .all(|s| matches!(s, State::Done | State::Failed))
        {
            break;
        }
        let mut progress = false;

        // 1. Rename pending entries whose dependency (if any) has vacated its name.
        for i in 0..n {
            if state[i] != State::Pending {
                continue;
            }
            if let Some(j) = deps[i]
                && !matches!(state[j], State::Done | State::Staged(_))
            {
                continue;
            }
            let target = parent.join(&ops[i].new_name);
            let case_only = src_keys[i] == tgt_keys[i];
            if !case_only && path_exists(&target) {
                report.failed += 1;
                report.errors.push((
                    ops[i].old_path.clone(),
                    format!("target already exists: {}", target.display()),
                ));
                state[i] = State::Failed;
                progress = true;
                continue;
            }
            match fs::rename(&ops[i].old_path, &target) {
                Ok(()) => {
                    state[i] = State::Done;
                    report.renamed += 1;
                    progress = true;
                }
                Err(err) => {
                    report.failed += 1;
                    report
                        .errors
                        .push((ops[i].old_path.clone(), err.to_string()));
                    state[i] = State::Failed;
                    progress = true;
                }
            }
        }

        // 2. Finish entries that were staged to a temporary name to break a cycle.
        for i in 0..n {
            let tmp = match &state[i] {
                State::Staged(tmp) => tmp.clone(),
                _ => continue,
            };
            if let Some(j) = deps[i]
                && !matches!(state[j], State::Done | State::Staged(_))
            {
                continue;
            }
            let target = parent.join(&ops[i].new_name);
            if path_exists(&target) {
                report.failed += 1;
                report.errors.push((
                    tmp.clone(),
                    format!(
                        "staged entry left at {}: target exists: {}",
                        tmp.display(),
                        target.display()
                    ),
                ));
                state[i] = State::Failed;
                progress = true;
                continue;
            }
            match fs::rename(&tmp, &target) {
                Ok(()) => {
                    state[i] = State::Done;
                    report.renamed += 1;
                    progress = true;
                }
                Err(err) => {
                    report.failed += 1;
                    report.errors.push((
                        tmp.clone(),
                        format!("failed to move staged entry to {}: {err}", target.display()),
                    ));
                    state[i] = State::Failed;
                    progress = true;
                }
            }
        }

        if progress {
            continue;
        }

        // 3. Fail pending entries blocked by a failed dependency.
        let mut failed_dep = false;
        for i in 0..n {
            if state[i] == State::Pending
                && let Some(j) = deps[i]
                && state[j] == State::Failed
            {
                report.failed += 1;
                report.errors.push((
                    ops[i].old_path.clone(),
                    "previous rename in the chain failed".to_string(),
                ));
                state[i] = State::Failed;
                failed_dep = true;
            }
        }
        if failed_dep {
            continue;
        }

        // 4. Break a rename cycle by staging one entry to a unique temporary name.
        let cycle_op = (0..n).find(|&i| {
            state[i] == State::Pending && matches!(deps[i], Some(j) if state[j] == State::Pending)
        });
        match cycle_op {
            Some(i) => {
                let tmp = unique_temp_path(parent);
                match fs::rename(&ops[i].old_path, &tmp) {
                    Ok(()) => state[i] = State::Staged(tmp),
                    Err(err) => {
                        report.failed += 1;
                        report
                            .errors
                            .push((ops[i].old_path.clone(), err.to_string()));
                        state[i] = State::Failed;
                    }
                }
            }
            None => {
                for i in 0..n {
                    if state[i] == State::Pending {
                        report.failed += 1;
                        report.errors.push((
                            ops[i].old_path.clone(),
                            "could not resolve rename order".to_string(),
                        ));
                        state[i] = State::Failed;
                    }
                }
            }
        }
    }
}

fn describe_skip(reason: &SkipReason, mode: &RepairMode) -> String {
    match reason {
        SkipReason::Unchanged => "unchanged".to_string(),
        SkipReason::EncodeUnmappable => match mode {
            RepairMode::Explicit { from_label, .. } => {
                format!("name cannot be encoded as {from_label}")
            }
            RepairMode::Auto { .. } => "name cannot be encoded as any candidate".to_string(),
        },
        SkipReason::DecodeMalformed => {
            format!("recovered bytes are not valid {}", mode.to_label())
        }
        SkipReason::InvalidTarget(msg) => format!("invalid target name: {msg}"),
        SkipReason::NoCandidate => "no plausible source encoding".to_string(),
        SkipReason::Ambiguous(options) => {
            format!("ambiguous auto-detection: {}", options.join(" | "))
        }
        SkipReason::NonUnicode => "name is not valid Unicode".to_string(),
        SkipReason::Symlink => "symlink or junction skipped".to_string(),
        SkipReason::SpecialFile => "not a regular file or directory".to_string(),
        SkipReason::WalkError(msg) => format!("directory walk error: {msg}"),
    }
}

fn build_mode(args: &RenameArgs) -> Result<RepairMode> {
    let to = encodings::lookup_encoding(&args.to_encoding).map_err(|e| anyhow::anyhow!("{e}"))?;
    match &args.from_encoding {
        Some(from_name) => {
            let from = encodings::lookup_encoding(from_name).map_err(|e| anyhow::anyhow!("{e}"))?;
            if !std::ptr::eq(from.output_encoding(), from) {
                anyhow::bail!(
                    "encoding {from_name} has no native encoder and cannot be used with --from"
                );
            }
            Ok(RepairMode::Explicit {
                from_label: from_name.clone(),
                from,
                to_label: args.to_encoding.clone(),
                to,
            })
        }
        None => {
            if args.to_encoding != "utf-8" {
                anyhow::bail!(
                    "auto-detection (--from omitted) requires --to utf-8; \
                     specify --from explicitly for other target encodings"
                );
            }
            Ok(RepairMode::Auto {
                to_label: args.to_encoding.clone(),
                to,
                sources: usable_source_encodings(),
            })
        }
    }
}

fn print_plan(
    plan: &Plan,
    mode: &RepairMode,
    args: &RenameArgs,
    color: ColorWhen,
) -> io::Result<()> {
    if !args.quiet {
        let labels: Vec<(String, String)> = plan
            .ops
            .iter()
            .map(|op| match (&op.from_label, mode) {
                (Some(from), _) => (format!("auto: {from}"), from.clone()),
                (
                    None,
                    RepairMode::Explicit {
                        from_label,
                        to_label,
                        ..
                    },
                ) => (format!("{from_label} -> {to_label}"), from_label.clone()),
                (None, RepairMode::Auto { .. }) => (String::new(), String::new()),
            })
            .collect();
        let width = labels
            .iter()
            .map(|(label, _)| label.len())
            .max()
            .unwrap_or(0);
        let mut stdout = io::stdout().lock();
        for (op, (label, key)) in plan.ops.iter().zip(labels.iter()) {
            let inner = format!("{label:>width$}");
            let painted = paint_label(&format!("[{inner}]"), key, color);
            writeln!(
                stdout,
                "{painted} {} -> {}",
                op.old_path.display(),
                op.new_path.display()
            )?;
        }
        stdout.flush()?;
    }

    for conflict in &plan.conflicts {
        eprintln!("conflict {}: {}", conflict.path.display(), conflict.reason);
    }
    if args.verbose {
        for skip in &plan.skipped {
            eprintln!(
                "skip {}: {}",
                skip.path.display(),
                describe_skip(&skip.reason, mode)
            );
        }
    }
    Ok(())
}

pub fn run(args: &RenameArgs, color: ColorWhen) -> Result<()> {
    let mode = build_mode(args)?;
    let scan = collect_entries(args)?;
    let plan = build_plan(scan, &mode);

    print_plan(&plan, &mode, args, color)?;

    let mut failed = 0usize;
    if args.apply {
        let report = execute_plan(&plan);
        for (path, message) in &report.errors {
            eprintln!("error {}: {message}", path.display());
        }
        failed = report.failed;
        if !args.quiet {
            eprintln!(
                "renamed {}, failed {}, conflicts {}, unchanged/skipped {}, scanned {}",
                report.renamed,
                report.failed,
                plan.conflicts.len(),
                plan.skipped.len(),
                plan.scanned
            );
        }
    } else if !args.quiet {
        eprintln!(
            "dry run: scanned {}, to rename {}, conflicts {}, unchanged/skipped {} (pass --apply to rename)",
            plan.scanned,
            plan.ops.len(),
            plan.conflicts.len(),
            plan.skipped.len()
        );
    }

    if !plan.conflicts.is_empty() || failed > 0 {
        anyhow::bail!(
            "{} conflict(s), {} rename error(s)",
            plan.conflicts.len(),
            failed
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use encoding_rs::{GBK, UTF_8, WINDOWS_1252};

    fn mangle_utf8_as(name: &str, wrong: &'static Encoding) -> String {
        let bytes = name.as_bytes();
        let decoded =
            decode_strict(bytes, wrong).expect("utf-8 bytes should be valid in wrong encoding");
        assert_ne!(decoded, name);
        decoded
    }

    fn mangle_bytes_of(
        name: &str,
        original: &'static Encoding,
        wrong: &'static Encoding,
    ) -> String {
        let bytes = encode_strict(name, original).expect("encodable in original encoding");
        let decoded = decode_strict(&bytes, wrong).expect("bytes valid in wrong encoding");
        assert_ne!(decoded, name);
        decoded
    }

    #[test]
    fn explicit_gbk_misread_utf8_name_is_repaired() {
        let mangled = mangle_utf8_as("中文.txt", GBK);
        match repair_name(&mangled, GBK, UTF_8) {
            NameDecision::Changed {
                new_name,
                from_label,
            } => {
                assert_eq!(new_name, "中文.txt");
                assert!(from_label.is_none());
            }
            other => panic!("expected change, got {other:?}"),
        }
    }

    #[test]
    fn explicit_gbk_misread_western_name_is_repaired() {
        let mangled = mangle_bytes_of("中文.txt", GBK, WINDOWS_1252);
        match repair_name(&mangled, WINDOWS_1252, GBK) {
            NameDecision::Changed { new_name, .. } => assert_eq!(new_name, "中文.txt"),
            other => panic!("expected change, got {other:?}"),
        }
    }

    #[test]
    fn explicit_leaves_correct_names_alone() {
        assert!(matches!(
            repair_name("中文.txt", GBK, UTF_8),
            NameDecision::Skipped(SkipReason::DecodeMalformed | SkipReason::EncodeUnmappable)
        ));
        assert!(matches!(
            repair_name("hello.txt", GBK, UTF_8),
            NameDecision::Skipped(SkipReason::Unchanged)
        ));
    }

    #[test]
    fn replacement_char_makes_name_unrecoverable() {
        let damaged = "中文\u{FFFD}.txt";
        assert!(matches!(
            repair_name(damaged, GBK, UTF_8),
            NameDecision::Skipped(SkipReason::EncodeUnmappable)
        ));
    }

    #[test]
    fn validate_rejects_bad_components() {
        assert!(validate_component("", true).is_err());
        assert!(validate_component(".", true).is_err());
        assert!(validate_component("..", true).is_err());
        assert!(validate_component("a/b", false).is_err());
        assert!(validate_component("a\0b", false).is_err());
        assert!(validate_component("line\nbreak", false).is_err());
        assert!(validate_component("CON", true).is_err());
        assert!(validate_component("con.txt", true).is_err());
        assert!(validate_component("COM1", true).is_err());
        assert!(validate_component("LPT9.log", true).is_err());
        assert!(validate_component("COM0", true).is_ok());
        assert!(validate_component("a:b", true).is_err());
        assert!(validate_component("a?b", true).is_err());
        assert!(validate_component("build\\out", true).is_err());
        assert!(validate_component("trailing.", true).is_err());
        assert!(validate_component("trailing ", true).is_err());
        assert!(validate_component("trailing.", false).is_ok());
        let long = "a".repeat(256);
        assert!(validate_component(&long, true).is_err());
        assert!(validate_component("中文.txt", true).is_ok());
    }

    #[test]
    fn decode_strict_rejects_malformed() {
        assert!(decode_strict(b"\xff\xfe\xfd", UTF_8).is_none());
    }

    #[test]
    fn utf16_has_no_native_encoder() {
        assert!(encode_strict("hello", encoding_rs::UTF_16LE).is_none());
        assert!(
            !usable_source_encodings()
                .iter()
                .any(|(_, enc)| std::ptr::eq(*enc, encoding_rs::UTF_16LE))
        );
    }

    #[test]
    fn usable_sources_are_deduped() {
        let sources = usable_source_encodings();
        let w1252 = sources
            .iter()
            .filter(|(_, enc)| std::ptr::eq(*enc, WINDOWS_1252))
            .count();
        assert_eq!(w1252, 1);
        assert!(sources.iter().any(|(label, _)| *label == "windows-1252"));
        // "ascii" is a WHATWG label for windows-1252 and must not appear twice.
        assert!(!sources.iter().any(|(label, _)| *label == "ascii"));
        // UTF-8 / ISO-2022-JP cannot repair anything as an auto source.
        assert!(!sources.iter().any(|(label, _)| *label == "utf-8"));
        assert!(!sources.iter().any(|(label, _)| *label == "iso-2022-jp"));
    }

    #[test]
    fn auto_detects_gbk_source_for_utf8_names() {
        let mangled = mangle_utf8_as("中文.txt", GBK);
        let sources = usable_source_encodings();
        match auto_repair_name(&mangled, UTF_8, &sources) {
            NameDecision::Changed {
                new_name,
                from_label,
            } => {
                assert_eq!(new_name, "中文.txt");
                assert_eq!(from_label.as_deref(), Some("gbk"));
            }
            other => panic!("expected auto change, got {other:?}"),
        }
    }

    #[test]
    fn auto_detects_western_source_for_gbk_target() {
        let mangled = mangle_bytes_of("中文.txt", GBK, WINDOWS_1252);
        let sources = usable_source_encodings();
        match auto_repair_name(&mangled, GBK, &sources) {
            NameDecision::Changed {
                new_name,
                from_label,
            } => {
                assert_eq!(new_name, "中文.txt");
                assert_eq!(from_label.as_deref(), Some("windows-1252"));
            }
            other => panic!("expected auto change, got {other:?}"),
        }
    }

    #[test]
    fn auto_skips_clean_names() {
        let sources = usable_source_encodings();
        assert!(matches!(
            auto_repair_name("中文.txt", UTF_8, &sources),
            NameDecision::Skipped(SkipReason::NoCandidate)
        ));
        assert!(matches!(
            auto_repair_name("hello.txt", UTF_8, &sources),
            NameDecision::Skipped(SkipReason::NoCandidate)
        ));
    }

    #[test]
    fn text_penalty_prefers_plausible_text() {
        for name in [
            "中文.txt",
            "日本語.txt",
            "한국어.txt",
            "привет.txt",
            "café.txt",
        ] {
            assert_eq!(text_penalty(name), 0, "{name}");
        }
        assert!(text_penalty("cafƩ.txt") > 0, "rare Latin Extended-B letter");
        assert!(
            text_penalty("cafÊ.txt") > 0,
            "non-ASCII uppercase after lowercase"
        );
        assert!(text_penalty("caf\u{E000}.txt") > text_penalty("caf日.txt"));
        assert!(text_penalty("５５５.txt") > text_penalty("555.txt"));
    }

    fn synthetic_op(parent: &Path, old: &str, new: &str) -> RenameOp {
        RenameOp {
            parent: parent.to_path_buf(),
            old_path: parent.join(old),
            new_path: parent.join(new),
            old_name: old.to_string(),
            new_name: new.to_string(),
            depth: 1,
            is_dir: false,
            from_label: None,
        }
    }

    fn touch(dir: &Path, name: &str, content: &str) {
        fs::write(dir.join(name), content).unwrap();
    }

    #[test]
    fn conflict_when_target_exists() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "A", "a");
        touch(dir.path(), "B", "b");
        let mut ops = vec![synthetic_op(dir.path(), "A", "B")];
        let conflicts = resolve_conflicts(&mut ops);
        assert_eq!(conflicts.len(), 1);
        assert!(ops.is_empty());
    }

    #[test]
    fn chain_is_allowed() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "A", "a");
        touch(dir.path(), "B", "b");
        let mut ops = vec![
            synthetic_op(dir.path(), "A", "B"),
            synthetic_op(dir.path(), "B", "C"),
        ];
        let conflicts = resolve_conflicts(&mut ops);
        assert!(conflicts.is_empty());
        assert_eq!(ops.len(), 2);
    }

    #[test]
    fn duplicate_targets_conflict() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "A", "a");
        touch(dir.path(), "B", "b");
        let mut ops = vec![
            synthetic_op(dir.path(), "A", "X"),
            synthetic_op(dir.path(), "B", "X"),
        ];
        let conflicts = resolve_conflicts(&mut ops);
        assert_eq!(conflicts.len(), 2);
        assert!(ops.is_empty());
    }

    fn plan_with(ops: Vec<RenameOp>) -> Plan {
        Plan {
            ops,
            conflicts: Vec::new(),
            skipped: Vec::new(),
            scanned: 0,
        }
    }

    #[test]
    fn execute_chain_renames_in_order() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "A", "a");
        touch(dir.path(), "B", "b");
        let plan = plan_with(vec![
            synthetic_op(dir.path(), "A", "B"),
            synthetic_op(dir.path(), "B", "C"),
        ]);
        let report = execute_plan(&plan);
        assert_eq!(report.renamed, 2);
        assert_eq!(report.failed, 0);
        assert_eq!(fs::read_to_string(dir.path().join("B")).unwrap(), "a");
        assert_eq!(fs::read_to_string(dir.path().join("C")).unwrap(), "b");
        assert!(!dir.path().join("A").exists());
    }

    #[test]
    fn execute_swap_uses_temporary_name() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "A", "a");
        touch(dir.path(), "B", "b");
        let plan = plan_with(vec![
            synthetic_op(dir.path(), "A", "B"),
            synthetic_op(dir.path(), "B", "A"),
        ]);
        let report = execute_plan(&plan);
        assert_eq!(report.renamed, 2);
        assert_eq!(report.failed, 0);
        assert_eq!(fs::read_to_string(dir.path().join("A")).unwrap(), "b");
        assert_eq!(fs::read_to_string(dir.path().join("B")).unwrap(), "a");
        // No temp files left behind.
        let names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2);
        assert!(!names.iter().any(|n| n.starts_with(".ecd-tmp-")));
    }

    #[test]
    fn execute_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "A", "a");
        touch(dir.path(), "B", "b");
        let plan = plan_with(vec![synthetic_op(dir.path(), "A", "B")]);
        let report = execute_plan(&plan);
        assert_eq!(report.renamed, 0);
        assert_eq!(report.failed, 1);
        assert_eq!(fs::read_to_string(dir.path().join("A")).unwrap(), "a");
        assert_eq!(fs::read_to_string(dir.path().join("B")).unwrap(), "b");
    }

    #[test]
    fn execute_children_before_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let old_dir = dir.path().join("old_dir");
        fs::create_dir(&old_dir).unwrap();
        touch(&old_dir, "old_file", "x");
        let mut file_op = synthetic_op(&old_dir, "old_file", "new_file");
        file_op.depth = 2;
        let mut dir_op = synthetic_op(dir.path(), "old_dir", "new_dir");
        dir_op.is_dir = true;
        let plan = plan_with(vec![file_op, dir_op]);
        let report = execute_plan(&plan);
        assert_eq!(report.renamed, 2);
        assert_eq!(report.failed, 0);
        assert!(dir.path().join("new_dir").join("new_file").is_file());
        assert!(!dir.path().join("old_dir").exists());
    }
}
