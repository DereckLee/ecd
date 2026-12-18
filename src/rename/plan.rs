//! Turn a scan into a rename plan: evaluate each entry, drop operations that
//! would overwrite existing entries or collide with each other, and compute
//! fully-resolved display paths.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::RepairMode;
use super::case_insensitive;
use super::repair::{NameDecision, name_key};
use super::scan::{Scan, SkipRecord};

#[derive(Debug, Clone)]
pub struct RenameOp {
    pub old_path: PathBuf,
    /// Fully-resolved final path (ancestor renames applied); display only.
    pub new_path: PathBuf,
    pub old_name: String,
    pub new_name: String,
    pub depth: usize,
    pub is_dir: bool,
    pub from_label: Option<String>,
}

/// The directory an operation acts on: the *old* parent of `old_path`.
///
/// Execution groups and runs operations in this directory, which still exists
/// even when an ancestor directory is itself renamed later (children-first
/// ordering); do not resolve it against the rename map.
pub(crate) fn parent_of(op: &RenameOp) -> PathBuf {
    op.old_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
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
                ops.push(RenameOp {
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
        let parent = resolved_path(&parent_of(op), &renames);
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

fn read_child_keys(parent: &Path, ci: bool) -> io::Result<HashSet<String>> {
    let mut keys = HashSet::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name();
        keys.insert(name_key(&name.to_string_lossy(), ci));
    }
    Ok(keys)
}

/// Drop ops that would overwrite existing entries or collide with each other.
fn resolve_conflicts(ops: &mut Vec<RenameOp>) -> Vec<Conflict> {
    let mut conflicts = Vec::new();
    let mut alive = vec![true; ops.len()];
    let mut by_parent: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    for (i, op) in ops.iter().enumerate() {
        by_parent.entry(parent_of(op)).or_default().push(i);
    }

    for (parent, indices) in &by_parent {
        let ci = case_insensitive(parent);
        let children = match read_child_keys(parent, ci) {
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

        // Two entries renamed to the same name (case-folded when the parent's
        // filesystem is case-insensitive).
        let mut by_target: HashMap<String, Vec<usize>> = HashMap::new();
        for &i in indices {
            by_target
                .entry(name_key(&ops[i].new_name, ci))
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
                let src_key = name_key(&ops[i].old_name, ci);
                let tgt_key = name_key(&ops[i].new_name, ci);
                if src_key == tgt_key {
                    continue; // case-only rename
                }
                if !children.contains(&tgt_key) {
                    continue;
                }
                let freed_by_op = indices.iter().any(|&j| {
                    j != i
                        && alive[j]
                        && name_key(&ops[j].old_name, ci) == tgt_key
                        && name_key(&ops[j].new_name, ci) != name_key(&ops[j].old_name, ci)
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

pub(crate) fn path_exists(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(err) => err.kind() != io::ErrorKind::NotFound,
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A name in `parent` that is guaranteed not to exist yet.
///
/// Keeps probing instead of ever returning a name that may already exist; the
/// only realistic way this loops is something actively creating names in the
/// same pattern, in which case the counter keeps moving.
pub(crate) fn unique_temp_path(parent: &Path) -> PathBuf {
    let pid = std::process::id();
    loop {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".ecd-tmp-{pid}-{n}"));
        if !path_exists(&candidate) {
            return candidate;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rename::test_util::{synthetic_op, touch};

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

    #[test]
    fn temp_paths_are_unique_and_free() {
        let dir = tempfile::tempdir().unwrap();
        let first = unique_temp_path(dir.path());
        let second = unique_temp_path(dir.path());
        assert_ne!(first, second);
        assert!(!path_exists(&first));
        // Even after the name is taken, the next call moves on.
        fs::write(&first, b"").unwrap();
        let third = unique_temp_path(dir.path());
        assert_ne!(third, first);
        assert!(!path_exists(&third));
    }
}
