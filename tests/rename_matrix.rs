//! Cross-encoding repair matrix covering CJK (Simplified/Traditional Chinese,
//! Japanese, Korean), Cyrillic and Latin names. The same engine handles every
//! supported encoding; these tests make that claim falsifiable.

use ecd::encodings::lookup_encoding;
use ecd::rename::{
    NameDecision, SkipReason, auto_repair_name, decode_strict, encode_strict, repair_name,
    usable_source_encodings, validate_component,
};
use encoding_rs::{Encoding, UTF_8};

const NAMES: &[&str] = &[
    // Simplified Chinese
    "中文文档.txt",
    "项目计划书.doc",
    "中文.txt",
    // Traditional Chinese
    "繁體中文測試.txt",
    "臺灣文件.txt",
    // Japanese
    "日本語のファイル.txt",
    "テスト資料.txt",
    "日本語.txt",
    // Korean
    "한국어문서.txt",
    "테스트파일.txt",
    "한국어.txt",
    // Cyrillic
    "привет.txt",
    "документ.txt",
    // Latin with diacritics
    "café.txt",
    "zażółć.txt",
];

/// Clean (non-mojibake) names that auto-detection must leave untouched.
const CLEAN_NAMES: &[&str] = &[
    "中文",
    "日本語",
    "한국어",
    "繁體中文",
    "北京",
    "東京",
    "서울",
    "Москва",
    "привет",
    "café",
    "résumé",
    "straße",
    "hello",
    "file-1.txt",
];

fn target_encodings() -> Vec<(&'static str, &'static Encoding)> {
    [
        "utf-8",
        "gbk",
        "big5",
        "shift_jis",
        "euc-jp",
        "euc-kr",
        "windows-1252",
        "windows-1251",
    ]
    .iter()
    .map(|name| (*name, lookup_encoding(name).unwrap()))
    .collect()
}

fn script_group(name: &str) -> &'static str {
    if name.chars().any(|c| ('\u{3040}'..='\u{30FF}').contains(&c)) {
        "japanese"
    } else if name.chars().any(|c| ('\u{AC00}'..='\u{D7AF}').contains(&c)) {
        "korean"
    } else if name.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)) {
        "cyrillic"
    } else if name.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c)) {
        "chinese"
    } else {
        "latin"
    }
}

/// Build the mojibake name: original bytes in `target` mis-decoded as `wrong`.
/// Returns `None` when the mismatch cannot exist as a Windows name or loses
/// information (non-injective decode) — those are not recoverable in principle.
fn utf8_mojibake(name: &str, wrong: &'static Encoding) -> Option<String> {
    let mangled = decode_strict(name.as_bytes(), wrong)?;
    if mangled == name || validate_component(&mangled, true).is_err() {
        return None;
    }
    if encode_strict(&mangled, wrong).as_deref() != Some(name.as_bytes()) {
        return None;
    }
    Some(mangled)
}

/// Explicit `--from`/`--to` is the deterministic core: every injective mismatch
/// across every supported source and all eight target encodings must restore
/// the original name exactly.
#[test]
fn explicit_restores_every_injective_mismatch() {
    let sources = usable_source_encodings();
    let mut checked = 0usize;
    let mut per_group: std::collections::BTreeMap<&'static str, usize> =
        std::collections::BTreeMap::new();

    for (target_label, target) in target_encodings() {
        for (source_label, source) in &sources {
            if std::ptr::eq(target, *source) {
                continue;
            }
            for &name in NAMES {
                let Some(bytes) = encode_strict(name, target) else {
                    continue;
                };
                let Some(mangled) = decode_strict(&bytes, source) else {
                    continue;
                };
                if mangled == name || validate_component(&mangled, true).is_err() {
                    continue;
                }
                // Skip non-injective decodes: the original bytes are unrecoverable.
                if encode_strict(&mangled, source).as_deref() != Some(&bytes[..]) {
                    continue;
                }
                checked += 1;
                *per_group.entry(script_group(name)).or_default() += 1;
                match repair_name(&mangled, source, target) {
                    NameDecision::Changed { new_name, .. } => assert_eq!(
                        new_name, name,
                        "to={target_label} from={source_label} mangled={mangled:?}"
                    ),
                    other => panic!(
                        "to={target_label} from={source_label} name={name:?} mangled={mangled:?}: {other:?}"
                    ),
                }
            }
        }
    }

    assert!(
        checked > 1000,
        "expected a broad matrix, only checked {checked}"
    );
    for group in ["chinese", "japanese", "korean", "cyrillic", "latin"] {
        let count = per_group.get(group).copied().unwrap_or(0);
        assert!(count > 0, "no matrix coverage for {group}: {per_group:?}");
    }
}

/// Auto mode (target UTF-8) may restore a name or decline to decide, but it
/// must never return a different name than the original.
#[test]
fn auto_to_utf8_never_guesses_wrong() {
    let sources = usable_source_encodings();
    let mut injective = 0usize;
    let mut recovered = 0usize;
    let mut ambiguous = 0usize;

    for (source_label, source) in &sources {
        for &name in NAMES {
            let Some(mangled) = decode_strict(name.as_bytes(), source) else {
                continue;
            };
            if mangled == name || validate_component(&mangled, true).is_err() {
                continue;
            }
            let is_injective = encode_strict(&mangled, source).as_deref() == Some(name.as_bytes());
            match auto_repair_name(&mangled, UTF_8, &sources) {
                NameDecision::Changed {
                    new_name,
                    from_label,
                } => {
                    assert_eq!(
                        new_name, name,
                        "auto guessed wrong: source={source_label} name={name:?} \
                         mangled={mangled:?} chose={from_label:?}"
                    );
                    assert!(
                        is_injective,
                        "unexpectedly recovered a non-injective case: {source_label} {name:?}"
                    );
                    recovered += 1;
                }
                NameDecision::Skipped(SkipReason::Ambiguous(_)) => ambiguous += 1,
                NameDecision::Skipped(_) => {}
            }
            if is_injective {
                injective += 1;
            }
        }
    }

    assert!(
        injective > 150,
        "expected broad injective coverage, got {injective}"
    );
    assert!(
        recovered * 10 >= injective * 9,
        "auto recovered only {recovered}/{injective} injective cases (ambiguous: {ambiguous})"
    );
}

/// Auto mode restores UTF-8 names mis-read as legacy encodings for every script.
#[test]
fn auto_recovers_utf8_mojibake_across_scripts() {
    let sources = usable_source_encodings();
    let cases: &[(&str, &str)] = &[
        ("中文文档.txt", "gbk"),
        ("繁體中文測試.txt", "windows-1251"),
        ("日本語.txt", "windows-1252"),
        ("日本語のファイル.txt", "gbk"),
        ("한국어문서.txt", "windows-1251"),
        ("테스트파일.txt", "windows-1251"),
        ("привет.txt", "windows-1251"),
        ("документ.txt", "koi8-r"),
        ("café.txt", "windows-1252"),
        ("zażółć.txt", "windows-1252"),
    ];
    for &(name, wrong_label) in cases {
        let wrong = lookup_encoding(wrong_label).unwrap();
        let mangled = utf8_mojibake(name, wrong)
            .unwrap_or_else(|| panic!("{name:?} is not repairable from {wrong_label}"));
        match auto_repair_name(&mangled, UTF_8, &sources) {
            NameDecision::Changed { new_name, .. } => assert_eq!(new_name, name),
            other => panic!("auto failed for {name:?} from {wrong_label}: {other:?}"),
        }
    }
}

/// Auto mode must not touch clean names in any script.
#[test]
fn auto_leaves_clean_names_alone() {
    let sources = usable_source_encodings();
    for &name in NAMES.iter().chain(CLEAN_NAMES.iter()) {
        if let NameDecision::Changed {
            new_name,
            from_label,
        } = auto_repair_name(name, UTF_8, &sources)
        {
            panic!("false positive: {name:?} -> {from_label:?} -> {new_name:?}");
        }
    }
}

/// When two different encodings yield equally plausible but different names,
/// auto mode reports ambiguity instead of picking one.
#[test]
fn auto_reports_ambiguity_instead_of_guessing() {
    let sources = usable_source_encodings();
    let iso_8859_4 = lookup_encoding("iso-8859-4").unwrap();
    let mangled = decode_strict("café.txt".as_bytes(), iso_8859_4).unwrap();
    match auto_repair_name(&mangled, UTF_8, &sources) {
        NameDecision::Skipped(SkipReason::Ambiguous(options)) => {
            assert!(options.len() >= 2, "{options:?}");
            assert!(
                options.iter().any(|option| option.ends_with("-> café.txt")),
                "{options:?}"
            );
        }
        other => panic!("expected ambiguous skip, got {other:?}"),
    }
}
