//! Rename files and directories whose names were mis-decoded between encodings.
//!
//! Windows file names are stored as UTF-16, so a garbled name is repaired by
//! encoding the current name back with the encoding it was wrongly decoded as
//! (`--from`), then strictly decoding those bytes with the target encoding
//! (`--to`).
//!
//! Module layout:
//! - [`repair`]: strict encode/decode, name repair (explicit and auto), scoring,
//!   validation and case-folding helpers — pure functions, no filesystem access.
//! - [`scan`]: walk the requested roots and collect entries to consider.
//! - [`plan`]: turn entries into a rename plan, dropping conflicting operations.
//! - [`exec`]: execute a plan (deepest parent first, chains/cycles handled).
//!
//! [`repair`]: repair
//! [`scan`]: scan
//! [`plan`]: plan
//! [`exec`]: exec

mod exec;
mod plan;
mod repair;
mod scan;
#[cfg(test)]
mod test_util;

use std::collections::HashMap;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::Result;
use encoding_rs::Encoding;

use crate::cli::RenameArgs;
use crate::color::{ColorWhen, paint_label};
use crate::encodings;

pub use exec::ExecReport;
pub use plan::{Conflict, Plan, RenameOp};
pub use repair::{
    NameDecision, auto_repair_name, decode_strict, encode_strict, repair_name,
    usable_source_encodings, validate_component,
};
pub use scan::{Entry, Scan, SkipRecord, collect_entries};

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

#[derive(Debug)]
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

/// Whether `parent`'s filesystem compares file names case-insensitively.
///
/// Detected per directory by stat'ing an existing child name with its ASCII
/// case flipped; falls back to the platform default when the directory holds
/// no usable names. The fallback and the probe both err on the safe side:
/// misjudging a filesystem as case-insensitive only produces spurious
/// conflicts, never an overwrite.
pub(crate) fn case_insensitive(parent: &Path) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&ci) = cache.lock().expect("case cache poisoned").get(parent) {
        return ci;
    }
    let ci = detect_case_insensitive(parent).unwrap_or(cfg!(any(windows, target_os = "macos")));
    cache
        .lock()
        .expect("case cache poisoned")
        .insert(parent.to_path_buf(), ci);
    ci
}

fn detect_case_insensitive(parent: &Path) -> Option<bool> {
    for entry in std::fs::read_dir(parent).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let flipped = flip_ascii_case(&name);
        if flipped == name {
            continue;
        }
        // On a case-insensitive filesystem the flipped variant resolves to the
        // same entry; on a case-sensitive one it is a different (usually
        // missing) name. A sibling that happens to spell the flipped variant
        // exactly makes this read `true` on a case-sensitive filesystem —
        // acceptable: it errs on the safe side (spurious conflicts).
        return Some(std::fs::symlink_metadata(parent.join(flipped)).is_ok());
    }
    None
}

fn flip_ascii_case(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else if c.is_ascii_lowercase() {
                c.to_ascii_uppercase()
            } else {
                c
            }
        })
        .collect()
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
            // Defense in depth: the CLI parser for `--from` already rejects
            // encodings without a native encoder (utf-16*); keep the check in
            // case new encodings are added later.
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
    let plan = plan::build_plan(scan, &mode);

    print_plan(&plan, &mode, args, color)?;

    let mut failed = 0usize;
    if args.apply {
        let report = exec::execute_plan(&plan);
        for (path, message) in &report.errors {
            eprintln!("error {}: {message}", path.display());
        }
        failed = report.failed;
        if !args.quiet {
            eprintln!(
                "renamed {}, failed {}, conflicts {} (left untouched), unchanged/skipped {}, scanned {}",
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

    #[test]
    fn case_insensitive_probe_matches_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("abc.txt"), b"").unwrap();

        let flipped = dir.path().join("ABC.txt");
        let manual = std::fs::symlink_metadata(&flipped).is_ok();
        assert_eq!(detect_case_insensitive(dir.path()), Some(manual));
        assert_eq!(case_insensitive(dir.path()), manual);
    }

    #[test]
    fn case_insensitive_probe_ignores_uncased_names() {
        // Names without ASCII letters cannot be probed: the function must fall
        // back instead of guessing.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("中文"), b"").unwrap();
        assert_eq!(detect_case_insensitive(dir.path()), None);
    }

    #[test]
    fn flip_ascii_case_only_touches_ascii() {
        assert_eq!(flip_ascii_case("abc.txt"), "ABC.TXT");
        assert_eq!(flip_ascii_case("ABC.TXT"), "abc.txt");
        assert_eq!(flip_ascii_case("straße.txt"), "STRAßE.TXT");
        assert_eq!(flip_ascii_case("中文.txt"), "中文.TXT");
        assert_eq!(flip_ascii_case("123"), "123");
    }
}
