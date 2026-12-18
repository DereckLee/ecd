# ecd

[![crates.io](https://img.shields.io/crates/v/ecd.svg)](https://crates.io/crates/ecd)
[![license](https://img.shields.io/crates/l/ecd.svg)](https://github.com/DereckLee/ecd/blob/main/LICENSE)

**ecd** is a fast, cross-platform command-line tool for detecting the character encoding of text files. It is designed to be quicker on large trees, easier to script, and free of external tools like `file(1)` or `find(1)`.

```bash
ecd check -f man.txt    # gbk
ecd check -d ./src      # [UTF-8] src/main.rs
```

## Why ecd?

|                   | encoding-checker           | ecd                         |
| ----------------- | -------------------------- | --------------------------- |
| Runtime           | Node.js                    | Single native binary        |
| Large directories | Serial, slow               | Parallel (`rayon`)          |
| Cross-platform    | Depends on `file` / `find` | Pure Rust                   |
| Script output     | Always `[ENC] path`        | Single file → encoding only |

## Features

- **38 encodings** from the [WHATWG Encoding Standard](https://encoding.spec.whatwg.org/) — UTF-8, GBK, Big5, Shift_JIS, EUC-KR, Windows code pages, ISO-8859, KOI8, and more
- **Script-friendly output** — one file prints `gbk`, not `[GBK] path`
- **Recursive directory scan** with glob filters and `.gitignore` support
- **BOM fast-path** for UTF-8 / UTF-16
- **Parallel detection** with configurable worker threads
- **Encoding conversion** between any two supported encodings (`ecd convert`)
- **Fix garbled file/directory names** — rename mis-decoded names back to readable text, with explicit `--from`/`--to` or per-name auto-detection (`ecd rename`)

## Install

```bash
cargo install ecd
```

From source:

```bash
git clone https://github.com/DereckLee/ecd.git
cd ecd

cargo install --path .
```

## Usage

```bash
# Single file — prints encoding only (ideal for pipes)
ecd check -f man.txt
# gbk

# Scan a directory recursively
ecd check -d ./src
# [UTF-8] src/main.rs
# [GBK] docs/readme.txt
# [SKIP] assets/logo.dat

# Only Rust files
ecd check -d . -p "*.rs"

# Skip ASCII files
ecd check -d . -i ascii

# Stats on stderr
ecd check -d . -v

# List valid encoding names (one per line)
ecd encodings
# ascii
# big5
# ...
# utf-8

# Convert between supported encodings (stdout when -o is omitted)
ecd convert -f man.txt --from utf-8 --to gbk
ecd convert -f man.txt --from gbk --to utf-8 -o man.utf8.txt

# Preview fixing garbled names under ./a (dry run: nothing is renamed)
ecd rename -r -d ./a
# [auto: gbk] a/涓枃.txt -> a/中文.txt

# Explicit encodings, then actually rename
ecd rename --from gbk --to utf-8 -r -d ./a --apply
```

### Fixing garbled file names (`ecd rename`)

Windows stores file names as UTF-16, so a garbled name is repaired by treating the
**current name as bytes that were wrongly decoded with `--from`**:

1. encode the current name back with `--from` to recover the original bytes
2. strictly decode those bytes with `--to` (default `utf-8`)
3. rename the entry if the result differs and is a valid file name

| Garbled name | Cause | Command |
| ------------ | ----- | ------- |
| `涓枃.txt` | UTF-8 name decoded as GBK | `ecd rename --from gbk --to utf-8 -r -d ./a` |
| `ÖÐÎÄ.txt` | GBK name decoded as Windows-1252 | `ecd rename --from windows-1252 --to gbk -r -d ./a` |
| `“ú–{Œê.txt` | Shift_JIS name decoded as Windows-1252 | `ecd rename --from windows-1252 --to shift_jis -r -d ./a` |
| `ÁcÅé¤¤¤å´ú¸Õ.txt` | Big5 name decoded as Windows-1252 | `ecd rename --from windows-1252 --to big5 -r -d ./a` |
| `ÇÑ±¹¾î.txt` | EUC-KR name decoded as Windows-1252 | `ecd rename --from windows-1252 --to euc-kr -r -d ./a` |

Both `--from` and `--to` accept **any of the 38 supported encodings**, so the same
rule handles Simplified/Traditional Chinese, Japanese, Korean, Cyrillic and
Western names — with one exception: `--from` rejects `utf-8`, `utf-16le` and
`utf-16be`, which can never repair a name (`utf-8` only turns clean text into
mojibake; the UTF-16 codecs have no native encoder). The WHATWG codecs used here
cover the common Windows codepages:
`shift_jis` includes Windows-31J/CP932, `euc-kr` includes CP949, `gbk` includes
GB18030. (CP437/CP850 are not WHATWG encodings and remain on the planned list.)

**Auto-detection** — omit `--from` (with `--to utf-8`, the default) and `ecd`
tries every usable source encoding per name, keeps only results that strictly
decode as UTF-8 and pass Windows file-name validation, then ranks them by text
plausibility plus the built-in charset detector. The chosen encoding is shown as
`[auto: gbk]`. When two different encodings produce equally plausible but
different names (common for very short Latin-1 names such as `café`), auto-mode
does **not** guess: the entry is skipped as ambiguous and `-v` lists the
alternatives. Auto-detection is only offered for `--to utf-8`; for other targets
specify `--from` explicitly, which is fully deterministic.

`ecd rename` is a **dry run by default** — it only prints the plan, conflicts, and
skips. Add `--apply` to rename. It never overwrites existing entries: target
collisions are reported as conflicts and left untouched (exit code 1). Renaming
is recursive with `-r` (direct children only otherwise), processes children
before their parent directories, skips symlinks/junctions, and honors the same
default excludes (`.git`, `node_modules`, `target`) as `check`.

Names that already contain `�` (U+FFFD) lost information when the damage happened
and cannot be restored; they are skipped and reported with `-v`. Source encodings
with duplicate byte-to-character mappings (e.g. some Big5 and Shift_JIS pairs)
can also lose information when the name was garbled; such names are either
skipped or shown with a different result in the dry-run preview, so review the
preview before passing `--apply`.

**Known limitations**

- Target names are validated against **Windows file-name rules on every
  platform** (forbidden characters, trailing space/dot, reserved device names,
  255-code-unit limit), since the point of `rename` is to produce names that
  also work on Windows file systems.
- `--dir` roots that are symlinks or junctions are refused; pass the real
  directory instead.
- Case collisions are detected with a per-directory, runtime probe of the
  filesystem's case sensitivity (cached), so case-only renames work correctly
  on both case-insensitive (Windows, default macOS) and case-sensitive
  (Linux) volumes. When the probe cannot decide, it falls back to the
  platform default and errs on the safe side (spurious conflicts, never an
  overwrite).
- On Unix, `rename(2)` silently replaces an existing target. ecd checks
  targets before renaming, but a file created by *another process* between
  that check and the rename could still be overwritten.

### Options

| Flag                     | Description                                    |
| ------------------------ | ---------------------------------------------- |
| `-f`, `--file <PATH>`    | File to check (repeatable)                     |
| `-d`, `--dir <PATH>`     | Directory to scan recursively (repeatable)     |
| `-p`, `--pattern <GLOB>` | File glob when scanning dirs (default: `**/*`) |
| `-i`, `--ignore <ENC>`   | Skip files with this encoding                  |
| `-e`, `--exclude <NAME>` | Extra directory names to exclude               |
| `--no-default-excludes`  | Do not skip `.git`, `node_modules`, `target`   |
| `-j`, `--jobs <N>`       | Parallel worker threads                        |
| `-v`, `--verbose`        | Print stats to stderr                          |
| `-q`, `--quiet`          | Suppress normal output                         |
| `-h`, `--help`           | Show help                                      |
| `-V`, `--version`        | Show version                                   |

### Rename options

| Flag                     | Description                                    |
| ------------------------ | ---------------------------------------------- |
| `-d`, `--dir <PATH>`     | Directory to rename entries in (repeatable, required — never defaults to cwd) |
| `-r`, `--recursive`      | Recurse into subdirectories                    |
| `--from <ENC>`           | Encoding names were mis-decoded as (auto-detect per name when omitted; `utf-8`/`utf-16*` rejected) |
| `--to <ENC>`             | Encoding to decode recovered bytes as (default: `utf-8`) |
| `--apply`                | Actually rename (default: dry run)             |
| `-e`, `--exclude <NAME>` | Extra directory names to exclude               |
| `--no-default-excludes`  | Do not skip `.git`, `node_modules`, `target`   |
| `-v`, `--verbose`        | Print per-entry skip reasons                   |
| `-q`, `--quiet`          | Suppress plan output (errors and conflicts only) |

## Supported Encodings

Detection is powered by [charset-normalizer-rs](https://crates.io/crates/charset-normalizer-rs) over the WHATWG / IANA encodings from the Rust `encoding` crate.

| Group      | Encodings                                                     |
| ---------- | ------------------------------------------------------------- |
| Unicode    | `utf-8`, `utf-16le`, `utf-16be`                               |
| East Asian | `gbk`, `big5`, `shift_jis`, `euc-jp`, `euc-kr`, `iso-2022-jp` |
| Cyrillic   | `koi8-r`, `koi8-u`, `windows-1251`, `x-mac-cyrillic`          |
| ISO 8859   | `iso-8859-2` … `iso-8859-16` (incl. `iso-8859-8-i`)           |
| Windows    | `windows-1250` … `windows-1258`, `windows-874`                |
| Other      | `ibm866`, `macintosh`, `ascii`                                |

**Normalization notes**

- `gb18030` is reported as `gbk`
- UTF-8 with BOM is reported as `utf-8`
- Similar single-byte encodings (e.g. ISO-8859 vs Windows code pages) can be ambiguous on very short files — use longer samples when accuracy matters

**Planned** (not yet supported): `tis-620`, `cp437`, `cp850`, `cp932`, `gb2312`, `hz-gb-2312`, `utf-32le`, `utf-32be`, `utf-7`

The canonical list lives in [`src/encodings.rs`](src/encodings.rs). Run `ecd encodings` to print all valid names (supported + planned). **`ecd convert` accepts only the 38 supported encodings** (not planned).

## Shell completion

Tab completion for **bash**, **zsh**, and **fish** is available via static scripts in [`completions/`](completions/) or generated from your installed binary.

### Option A — static scripts (from a clone)

```bash
# Bash
mkdir -p ~/.local/share/bash-completion/completions
cp completions/ecd.bash ~/.local/share/bash-completion/completions/ecd

# Zsh
mkdir -p ~/.zfunc
cp completions/_ecd ~/.zfunc/_ecd
# Add to ~/.zshrc:
#   fpath=(~/.zfunc $fpath)
#   autoload -Uz compinit && compinit

# Fish
mkdir -p ~/.config/fish/completions
cp completions/ecd.fish ~/.config/fish/completions/ecd.fish
```

Restart your shell or start a new session, then try `ecd <TAB>`.

### Option B — from installed `ecd` (matches your binary version)

```bash
ecd complete bash > ~/.local/share/bash-completion/completions/ecd
ecd complete zsh  > ~/.zfunc/_ecd
ecd complete fish > ~/.config/fish/completions/ecd.fish
```

Completions cover subcommands (`check`, `encodings`, `convert`), flags, supported encoding names (`--from`, `--to`, `-i`), and file/directory paths.

## Man Page

```bash
make man
man ./man/ecd.1
```

Install system-wide:

```bash
sudo cp man/ecd.1 /usr/local/share/man/man1/
```

## Development

```bash
make help         # list targets
make test         # run tests
make check        # fmt + clippy
make build        # release build
make gen          # regenerate man pages and shell completions
make man          # regenerate man pages only
make completions  # regenerate shell completions only
make fixtures     # regenerate per-encoding test fixtures
```

After adding or changing subcommands or flags, run `make gen` and commit updates under `man/` and `completions/`.

Every supported encoding has a fixture under `tests/fixtures/encodings/` and a test in `tests/encodings.rs`.

## License

MIT — see [LICENSE](LICENSE).
