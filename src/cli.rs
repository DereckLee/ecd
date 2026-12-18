use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueHint};

use crate::color::ColorWhen;
use crate::encodings;

pub const DEFAULT_EXCLUDES: &[&str] = &[".git", "node_modules", "target"];

pub const CHECK_AFTER_HELP: &str = "\
EXAMPLES:
  ecd check -f man.txt              Detect encoding of one file
  ecd check -d ./src                Scan directory (top level only)
  ecd check -r -p \"*.java\"          Find Java files under current directory
  ecd check -r -d . -p \"*.java\"     Recursively find Java files in a path
  ecd check -d . -p \"*.rs\"          Filter by glob pattern
  ecd check -f a.txt -f b.txt       Multiple files
  ecd check -d . -i ascii -v        Skip ASCII, show stats
";

pub const ENCODINGS_AFTER_HELP: &str = "\
EXAMPLES:
  ecd encodings                     List valid encoding names
  ecd encodings -l                  Same as above
";

pub const CONVERT_AFTER_HELP: &str = "\
EXAMPLES:
  ecd convert -f a.txt --from utf-8 --to gbk   Convert encoding
";

pub const RENAME_AFTER_HELP: &str = "\
EXAMPLES:
  ecd rename -r -d ./a              Preview name fixes (dry run, auto-detect source encoding)
  ecd rename --from gbk --to utf-8 -r -d ./a --apply   Rename gbk-misread names to UTF-8

EXIT STATUS:
  0   Success (including a dry run with no conflicts)
  1   Conflicts or rename errors occurred; conflicting entries are left untouched
";

#[derive(Parser, Debug)]
#[command(
    name = "ecd",
    version,
    about = "Detect text file character encodings",
    long_about = "Detect text file character encodings.\n\n\
                  Supports 38 encodings including UTF-8, GBK, Big5, Shift_JIS, and Windows code pages.\n\
                  Scan files or directories in parallel; single-file mode prints the encoding name only."
)]
pub struct Cli {
    /// When to colorize encoding labels (`[UTF-8]`, `[SKIP]`, …) in batch output
    #[arg(
        long = "color",
        value_name = "WHEN",
        default_value = "never",
        global = true
    )]
    pub color: ColorWhen,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Detect file encoding(s)
    #[command(after_help = CHECK_AFTER_HELP)]
    Check(CheckArgs),
    /// List valid encoding names
    #[command(after_help = ENCODINGS_AFTER_HELP)]
    Encodings(EncodingsArgs),
    /// Convert file encoding
    #[command(after_help = CONVERT_AFTER_HELP)]
    Convert(ConvertArgs),
    /// Rename file and directory names that were mis-decoded between encodings
    #[command(after_help = RENAME_AFTER_HELP)]
    Rename(RenameArgs),
    /// Generate shell completions to stdout
    #[command(hide = true)]
    Complete(CompleteArgs),
}

#[derive(Args, Debug)]
pub struct CompleteArgs {
    /// Target shell (bash, zsh, fish, …)
    pub shell: clap_complete::Shell,
}

#[derive(Args, Debug)]
pub struct ConvertArgs {
    /// File to convert
    #[arg(short = 'f', long = "file", value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub file: PathBuf,

    /// Source encoding
    #[arg(
        long = "from",
        value_name = "ENC",
        value_parser = encodings::supported_encoding_parser()
    )]
    pub from_encoding: String,

    /// Target encoding
    #[arg(
        long = "to",
        value_name = "ENC",
        value_parser = encodings::supported_encoding_parser()
    )]
    pub to_encoding: String,

    /// Output file (stdout when omitted)
    #[arg(
        short = 'o',
        long = "output",
        value_name = "PATH",
        value_hint = ValueHint::FilePath
    )]
    pub output: Option<PathBuf>,

    /// Fail on decode/encode errors (no replacement characters)
    #[arg(long = "strict")]
    pub strict: bool,

    /// Write BOM for UTF-8 / UTF-16 output
    #[arg(long = "bom")]
    pub write_bom: bool,

    /// Overwrite existing output file
    #[arg(long = "force")]
    pub force: bool,
}

#[derive(Args, Debug)]
pub struct RenameArgs {
    /// Directory/directories whose entries to rename (repeatable; required — renaming never
    /// defaults to the current directory)
    #[arg(
        short = 'd',
        long = "dir",
        value_name = "PATH",
        value_hint = ValueHint::DirPath,
        required = true
    )]
    pub dirs: Vec<PathBuf>,

    /// Recurse into subdirectories (only direct children are considered when omitted)
    #[arg(short = 'r', long = "recursive")]
    pub recursive: bool,

    /// Encoding the current names were mis-decoded as (auto-detect per name when omitted; requires --to utf-8)
    #[arg(
        long = "from",
        value_name = "ENC",
        value_parser = encodings::rename_from_parser()
    )]
    pub from_encoding: Option<String>,

    /// Encoding to decode the recovered bytes as
    #[arg(
        long = "to",
        value_name = "ENC",
        default_value = "utf-8",
        value_parser = encodings::supported_encoding_parser()
    )]
    pub to_encoding: String,

    /// Actually rename entries (default is a dry run)
    #[arg(long = "apply")]
    pub apply: bool,

    /// Additional directory names to exclude
    #[arg(short = 'e', long = "exclude", value_name = "NAME")]
    pub excludes: Vec<String>,

    /// Disable default directory excludes (.git, node_modules, target)
    #[arg(long = "no-default-excludes")]
    pub no_default_excludes: bool,

    /// Print per-entry skip reasons
    #[arg(short = 'v', long = "verbose")]
    pub verbose: bool,

    /// Suppress plan output (errors and conflicts only)
    #[arg(short = 'q', long = "quiet")]
    pub quiet: bool,
}

impl RenameArgs {
    pub fn effective_excludes(&self) -> Vec<String> {
        merge_excludes(self.no_default_excludes, &self.excludes)
    }
}

#[derive(Args, Debug)]
pub struct EncodingsArgs {
    /// List valid encoding names (default action)
    #[arg(short = 'l', long = "list")]
    pub list: bool,
}

#[derive(Args, Debug, Clone)]
pub struct CheckArgs {
    /// File(s) to check (repeatable)
    #[arg(
        short = 'f',
        long = "file",
        value_name = "PATH",
        value_hint = ValueHint::FilePath
    )]
    pub files: Vec<PathBuf>,

    /// Directory/directories to scan (repeatable); defaults to `.` when `-r` or `-p` is given alone
    #[arg(
        short = 'd',
        long = "dir",
        value_name = "PATH",
        value_hint = ValueHint::DirPath
    )]
    pub dirs: Vec<PathBuf>,

    /// Recursively scan into subdirectories (used with `-d`, or current directory when `-d` is omitted)
    #[arg(short = 'r', long = "recursive")]
    pub recursive: bool,

    /// Glob pattern to filter files (`*.java`; with `-r` matches at any depth)
    #[arg(short = 'p', long = "pattern", value_name = "GLOB")]
    pub pattern: Option<String>,

    /// Ignore files with this encoding (case-insensitive)
    #[arg(
        short = 'i',
        long = "ignore",
        value_name = "ENC",
        value_parser = encodings::supported_encoding_parser()
    )]
    pub ignore_encoding: Option<String>,

    /// Additional directory names to exclude
    #[arg(short = 'e', long = "exclude", value_name = "NAME")]
    pub excludes: Vec<String>,

    /// Disable default directory excludes (.git, node_modules, target)
    #[arg(long = "no-default-excludes")]
    pub no_default_excludes: bool,

    /// Number of parallel jobs
    #[arg(short = 'j', long = "jobs", value_name = "N")]
    pub jobs: Option<usize>,

    /// Print statistics to stderr
    #[arg(short = 'v', long = "verbose")]
    pub verbose: bool,

    /// Suppress normal output (errors only)
    #[arg(short = 'q', long = "quiet")]
    pub quiet: bool,
}

/// Default excludes (unless disabled) plus user-supplied directory names.
pub fn merge_excludes(no_default_excludes: bool, extra: &[String]) -> Vec<String> {
    let mut excludes = Vec::new();
    if !no_default_excludes {
        excludes.extend(DEFAULT_EXCLUDES.iter().map(|s| (*s).to_string()));
    }
    excludes.extend(extra.iter().cloned());
    excludes
}

impl CheckArgs {
    pub fn effective_excludes(&self) -> Vec<String> {
        merge_excludes(self.no_default_excludes, &self.excludes)
    }

    /// Glob pattern for file filtering; `*` when `-p` is omitted.
    pub fn effective_pattern(&self) -> &str {
        self.pattern.as_deref().unwrap_or("*")
    }

    /// Scan roots: explicit `-d` paths, or `.` when `-r`/`-p` is used without `-d`.
    pub fn effective_dirs(&self) -> Vec<PathBuf> {
        if !self.dirs.is_empty() {
            return self.dirs.clone();
        }
        if self.files.is_empty() && (self.recursive || self.pattern.is_some()) {
            vec![PathBuf::from(".")]
        } else {
            vec![]
        }
    }

    pub fn is_single_file_mode(&self) -> bool {
        self.files.len() == 1 && self.effective_dirs().is_empty()
    }
}
