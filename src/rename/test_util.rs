//! Shared helpers for rename unit tests.

use std::fs;
use std::path::Path;

use super::Plan;
use super::plan::RenameOp;

pub(crate) fn synthetic_op(parent: &Path, old: &str, new: &str) -> RenameOp {
    RenameOp {
        old_path: parent.join(old),
        new_path: parent.join(new),
        old_name: old.to_string(),
        new_name: new.to_string(),
        depth: 1,
        is_dir: false,
        from_label: None,
    }
}

pub(crate) fn touch(dir: &Path, name: &str, content: &str) {
    fs::write(dir.join(name), content).unwrap();
}

pub(crate) fn plan_with(ops: Vec<RenameOp>) -> Plan {
    Plan {
        ops,
        conflicts: Vec::new(),
        skipped: Vec::new(),
        scanned: 0,
    }
}
