//! Walk the requested roots and collect file/directory entries (never the
//! roots themselves).

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use ignore::WalkBuilder;

use super::SkipReason;
use crate::cli::{RenameArgs, merge_excludes};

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

#[derive(Debug)]
pub struct Scan {
    pub entries: Vec<Entry>,
    pub skipped: Vec<SkipRecord>,
    pub scanned: usize,
}

/// Walk the requested roots and collect files and directories (never the roots themselves).
pub fn collect_entries(args: &RenameArgs) -> Result<Scan> {
    let mut canonical_roots: Vec<(PathBuf, PathBuf)> = Vec::new();
    for root in &args.dirs {
        let meta = fs::symlink_metadata(root)
            .with_context(|| format!("path not found: {}", root.display()))?;
        if meta.file_type().is_symlink() {
            anyhow::bail!(
                "refusing to scan a symlink/junction as --dir root: {} \
                 (pass the real directory)",
                root.display()
            );
        }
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
