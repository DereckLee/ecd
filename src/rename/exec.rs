//! Execute a rename plan: deepest parent directories first, children before
//! their parent directory is renamed, chains ordered by dependency, and rename
//! cycles broken with a temporary name.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::case_insensitive;
use super::plan::{Plan, RenameOp, parent_of, path_exists, unique_temp_path};
use super::repair::name_key;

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
pub(crate) fn execute_plan(plan: &Plan) -> ExecReport {
    let mut report = ExecReport::default();
    let mut groups: BTreeMap<PathBuf, Vec<&RenameOp>> = BTreeMap::new();
    for op in &plan.ops {
        groups.entry(parent_of(op)).or_default().push(op);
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
    let ci = case_insensitive(parent);
    let src_keys: Vec<String> = ops.iter().map(|op| name_key(&op.old_name, ci)).collect();
    let tgt_keys: Vec<String> = ops.iter().map(|op| name_key(&op.new_name, ci)).collect();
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
            // NOTE: on Unix this existence check is advisory — `fs::rename`
            // silently replaces a target created between this check and the
            // rename (see README "Known limitations"). Windows refuses to
            // rename onto an existing target, so the check is exact there.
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

    // Safety net: the iteration bound above is generous and the logic makes
    // progress every round, but never leave a pending op unreported.
    for i in 0..n {
        if state[i] == State::Pending {
            report.failed += 1;
            report.errors.push((
                ops[i].old_path.clone(),
                "could not resolve rename order".to_string(),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rename::test_util::{plan_with, synthetic_op, touch};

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
    fn execute_case_change_rename() {
        // On a case-insensitive filesystem the target "exists" (it is the same
        // entry); the runtime probe must classify this as a case-only rename
        // instead of a conflict. On case-sensitive filesystems this is just a
        // plain rename.
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "abc", "x");
        let plan = plan_with(vec![synthetic_op(dir.path(), "abc", "ABC")]);
        let report = execute_plan(&plan);
        assert_eq!(report.renamed, 1);
        assert_eq!(report.failed, 0);
        let names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["ABC".to_string()]);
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
