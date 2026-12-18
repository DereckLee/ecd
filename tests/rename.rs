use std::fs;
use std::path::Path;

use assert_cmd::Command;
use encoding_rs::{BIG5, EUC_KR, Encoding, GBK, SHIFT_JIS, UTF_8, WINDOWS_1251, WINDOWS_1252};
use predicates::prelude::*;
use tempfile::tempdir;

fn bin() -> Command {
    Command::cargo_bin("ecd").unwrap()
}

/// What `text` looks like when its UTF-8 bytes are mistakenly decoded as GBK.
fn gbk_mojibake(text: &str) -> String {
    let decoded = GBK
        .decode_without_bom_handling_and_without_replacement(text.as_bytes())
        .expect("utf-8 bytes should decode cleanly as gbk");
    assert_ne!(decoded, text);
    decoded.into_owned()
}

/// What `text` looks like when encoded as `original` and mistakenly decoded as `wrong`.
fn mangle_bytes(text: &str, original: &'static Encoding, wrong: &'static Encoding) -> String {
    let (bytes, _, had_errors) = original.encode(text);
    assert!(!had_errors, "cannot encode {text:?} as {}", original.name());
    let decoded = wrong
        .decode_without_bom_handling_and_without_replacement(&bytes)
        .unwrap_or_else(|| panic!("bytes not valid in {}", wrong.name()));
    assert_ne!(decoded, text);
    decoded.into_owned()
}

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn rename_help_prints() {
    bin()
        .args(["rename", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--from"))
        .stdout(predicate::str::contains("--to"))
        .stdout(predicate::str::contains("--apply"))
        .stdout(predicate::str::contains("--recursive"))
        .stdout(predicate::str::contains("ecd rename -r -d ./a"))
        .stdout(predicate::str::contains("EXIT STATUS"));
}

#[test]
fn rename_requires_dir() {
    bin()
        .arg("rename")
        .assert()
        .failure()
        .stderr(predicate::str::contains("--dir"));
}

#[test]
fn rename_rejects_utf16_from() {
    let dir = tempdir().unwrap();
    bin()
        .args(["rename", "--from", "utf-16le", "-d"])
        .arg(dir.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("utf-16le"));
}

#[test]
fn rename_rejects_utf8_from() {
    let dir = tempdir().unwrap();
    bin()
        .args(["rename", "--from", "utf-8", "-d"])
        .arg(dir.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("utf-8"));
}

#[cfg(unix)]
#[test]
fn rename_rejects_symlink_root() {
    use std::os::unix::fs::symlink;

    let real = tempdir().unwrap();
    let link = tempdir().unwrap().path().join("link");
    symlink(real.path(), &link).unwrap();

    bin()
        .args(["rename", "-r", "-d"])
        .arg(&link)
        .assert()
        .failure()
        .stderr(predicate::str::contains("symlink/junction"));
}

#[test]
fn dry_run_is_default_and_prints_plan() {
    let dir = tempdir().unwrap();
    let mangled = format!("{}.txt", gbk_mojibake("中文"));
    write(&dir.path().join(&mangled), "x");

    bin()
        .args(["rename", "--from", "gbk", "--to", "utf-8", "-r", "-d"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("gbk -> utf-8"))
        .stdout(predicate::str::contains("->"))
        .stdout(predicate::str::contains("中文.txt"))
        .stderr(predicate::str::contains("dry run"));

    // Nothing changed on disk.
    assert!(dir.path().join(&mangled).is_file());
    assert!(!dir.path().join("中文.txt").exists());
}

#[test]
fn apply_renames_nested_files_and_directories() {
    let dir = tempdir().unwrap();
    let old_dir = gbk_mojibake("中文");
    let old_file = format!("{}.txt", gbk_mojibake("测试"));
    write(&dir.path().join(&old_dir).join(&old_file), "x");

    bin()
        .args([
            "rename", "--from", "gbk", "--to", "utf-8", "-r", "--apply", "-d",
        ])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("中文"))
        .stdout(predicate::str::contains("测试.txt"));

    assert!(dir.path().join("中文").join("测试.txt").is_file());
    assert!(!dir.path().join(&old_dir).exists());
}

#[test]
fn shallow_mode_leaves_nested_entries_alone() {
    let dir = tempdir().unwrap();
    let old_dir = gbk_mojibake("中文");
    let old_nested = format!("{}.txt", gbk_mojibake("测试"));
    write(&dir.path().join(&old_dir).join(&old_nested), "x");

    bin()
        .args(["rename", "--from", "gbk", "--to", "utf-8", "--apply", "-d"])
        .arg(dir.path())
        .assert()
        .success();

    assert!(dir.path().join("中文").is_dir());
    assert!(dir.path().join("中文").join(&old_nested).is_file());
}

#[test]
fn default_excludes_skip_git_directory() {
    let dir = tempdir().unwrap();
    let top = format!("{}.txt", gbk_mojibake("中文"));
    let in_git = format!("{}.txt", gbk_mojibake("测试"));
    write(&dir.path().join(&top), "x");
    write(&dir.path().join(".git").join(&in_git), "x");

    bin()
        .args([
            "rename", "--from", "gbk", "--to", "utf-8", "-r", "--apply", "-d",
        ])
        .arg(dir.path())
        .assert()
        .success();

    assert!(dir.path().join("中文.txt").is_file());
    assert!(dir.path().join(".git").join(&in_git).is_file());
    assert!(!dir.path().join(".git").join("测试.txt").exists());

    bin()
        .args([
            "rename",
            "--from",
            "gbk",
            "--to",
            "utf-8",
            "-r",
            "--apply",
            "--no-default-excludes",
            "-d",
        ])
        .arg(dir.path())
        .assert()
        .success();

    assert!(dir.path().join(".git").join("测试.txt").is_file());
}

#[test]
fn conflict_with_existing_target_leaves_files_untouched() {
    let dir = tempdir().unwrap();
    let mangled = format!("{}.txt", gbk_mojibake("中文"));
    write(&dir.path().join(&mangled), "mangled");
    write(&dir.path().join("中文.txt"), "existing");

    bin()
        .args([
            "rename", "--from", "gbk", "--to", "utf-8", "-r", "--apply", "-d",
        ])
        .arg(dir.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("conflict"))
        .stderr(predicate::str::contains("target already exists"));

    assert_eq!(
        fs::read_to_string(dir.path().join(&mangled)).unwrap(),
        "mangled"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("中文.txt")).unwrap(),
        "existing"
    );
}

#[test]
fn auto_mode_detects_gbk_and_reports_skips() {
    let dir = tempdir().unwrap();
    let mangled = format!("{}.txt", gbk_mojibake("中文"));
    write(&dir.path().join(&mangled), "x");
    write(&dir.path().join("普通.txt"), "x");

    bin()
        .args(["rename", "-r", "-v", "-d"])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("auto: gbk"))
        .stdout(predicate::str::contains("中文.txt"))
        .stderr(predicate::str::contains("skip"))
        .stderr(predicate::str::contains("no plausible source encoding"));

    bin()
        .args(["rename", "-r", "--apply", "-d"])
        .arg(dir.path())
        .assert()
        .success();

    assert!(dir.path().join("中文.txt").is_file());
    assert!(dir.path().join("普通.txt").is_file());
    assert!(!dir.path().join(&mangled).exists());
}

#[test]
fn auto_repairs_utf8_names_across_scripts() {
    let dir = tempdir().unwrap();
    let cases = [
        ("日本語.txt", WINDOWS_1252),
        ("한국어.txt", WINDOWS_1252),
        ("繁體中文測試.txt", WINDOWS_1251),
        ("привет.txt", WINDOWS_1251),
        ("中文文档.txt", GBK),
    ];
    for (name, wrong) in cases {
        let mangled = mangle_bytes(name, UTF_8, wrong);
        write(&dir.path().join(&mangled), name);
    }

    bin()
        .args(["rename", "-r", "--apply", "-d"])
        .arg(dir.path())
        .assert()
        .success();

    for (name, wrong) in cases {
        let mangled = mangle_bytes(name, UTF_8, wrong);
        assert!(dir.path().join(name).is_file(), "missing {name}");
        assert!(!dir.path().join(&mangled).exists(), "left behind {mangled}");
        assert_eq!(fs::read_to_string(dir.path().join(name)).unwrap(), name);
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), cases.len());
}

#[test]
fn explicit_repairs_shift_jis_names_misread_as_windows_1252() {
    let dir = tempdir().unwrap();
    let name = "日本語.txt";
    let mangled = mangle_bytes(name, SHIFT_JIS, WINDOWS_1252);
    write(&dir.path().join(&mangled), "x");

    bin()
        .args([
            "rename",
            "--from",
            "windows-1252",
            "--to",
            "shift_jis",
            "-r",
            "--apply",
            "-d",
        ])
        .arg(dir.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("windows-1252 -> shift_jis"));

    assert!(dir.path().join(name).is_file());
    assert!(!dir.path().join(&mangled).exists());
}

#[test]
fn explicit_repairs_big5_names_misread_as_windows_1252() {
    let dir = tempdir().unwrap();
    let name = "繁體中文測試.txt";
    let mangled = mangle_bytes(name, BIG5, WINDOWS_1252);
    write(&dir.path().join(&mangled), "x");

    bin()
        .args([
            "rename",
            "--from",
            "windows-1252",
            "--to",
            "big5",
            "-r",
            "--apply",
            "-d",
        ])
        .arg(dir.path())
        .assert()
        .success();

    assert!(dir.path().join(name).is_file());
    assert!(!dir.path().join(&mangled).exists());
}

#[test]
fn explicit_repairs_euc_kr_names_misread_as_windows_1252() {
    let dir = tempdir().unwrap();
    let name = "한국어.txt";
    let mangled = mangle_bytes(name, EUC_KR, WINDOWS_1252);
    write(&dir.path().join(&mangled), "x");

    bin()
        .args([
            "rename",
            "--from",
            "windows-1252",
            "--to",
            "euc-kr",
            "-r",
            "--apply",
            "-d",
        ])
        .arg(dir.path())
        .assert()
        .success();

    assert!(dir.path().join(name).is_file());
    assert!(!dir.path().join(&mangled).exists());
}

#[test]
fn auto_mode_requires_utf8_target() {
    let dir = tempdir().unwrap();
    bin()
        .args(["rename", "--to", "gbk", "-d"])
        .arg(dir.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("requires --to utf-8"));
}

#[test]
fn auto_reports_ambiguous_names_without_renaming() {
    let dir = tempdir().unwrap();
    // UTF-8 "café.txt" misread as ISO-8859-4 has several equally plausible repairs.
    let iso_8859_4 = ecd::encodings::lookup_encoding("iso-8859-4").unwrap();
    let mangled = iso_8859_4
        .decode_without_bom_handling_and_without_replacement("café.txt".as_bytes())
        .unwrap()
        .into_owned();
    assert_ne!(mangled, "café.txt");
    write(&dir.path().join(&mangled), "x");

    bin()
        .args(["rename", "-r", "-v", "--apply", "-d"])
        .arg(dir.path())
        .assert()
        .success()
        .stderr(predicate::str::contains("ambiguous"))
        .stderr(predicate::str::contains("café.txt"));

    assert!(dir.path().join(&mangled).is_file());
    assert!(!dir.path().join("café.txt").exists());
}
