//! Pure repair logic: strict encode/decode, name repair (explicit and auto),
//! candidate scoring, name validation and case-folding. No filesystem access.

use std::cmp::Ordering;

use encoding_rs::Encoding;

use super::SkipReason;
use crate::detect::normalize_encoding_name;
use crate::encodings;

#[derive(Debug, Clone)]
pub enum NameDecision {
    Changed {
        new_name: String,
        /// Source encoding chosen by auto-detection (`None` in explicit mode).
        from_label: Option<String>,
    },
    Skipped(SkipReason),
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
    // Always enforce Windows file-name rules, regardless of the host: the
    // point of `rename` is to produce names that also work on Windows file
    // systems, and stricter-than-host validation only ever skips a repair.
    if let Err(msg) = validate_component(&decoded, true) {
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

// `Ord` follows the quality ordering above; `Eq` is score-based (two matches
// with equal scores compare equal even when their fields differ).
impl PartialEq for AutoMatch {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_score(other) == Ordering::Equal
    }
}

impl Eq for AutoMatch {}

impl PartialOrd for AutoMatch {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for AutoMatch {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_score(other)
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
        // Windows file-name rules apply on every platform (see repair_name).
        if validate_component(&candidate, true).is_err() {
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
            Some(current) => match candidate_match.cmp(current) {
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

/// Collation key for a name: case-folded when `case_insensitive` (the parent
/// directory's filesystem), exact otherwise.
pub fn name_key(name: &str, case_insensitive: bool) -> String {
    if case_insensitive {
        name.to_lowercase()
    } else {
        name.to_string()
    }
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

    #[test]
    fn name_key_folds_case_only_when_requested() {
        assert_eq!(name_key("Abc", true), "abc");
        assert_eq!(name_key("Abc", false), "Abc");
    }
}
