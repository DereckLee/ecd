# ecd — justfile
#
# Run `just` or `just help` to list all recipes.

# Use cmd.exe on Windows (only applies on Windows; other platforms use sh).
set windows-shell := ["cmd.exe", "/c"]

# Override the cargo binary via the CARGO environment variable.
cargo := env_var_or_default("CARGO", "cargo")

# Show all available targets
help:
    @just --list --unsorted

# Build optimized release binary (target/release/ecd)
build:
    {{cargo}} build --release

# Run unit and integration tests
test:
    {{cargo}} test

# Check formatting and run clippy with warnings denied
check:
    {{cargo}} fmt --check
    {{cargo}} clippy --all-targets -- -D warnings

# Generate man pages into man/ via cargo xtask
man:
    {{cargo}} xtask man

# Generate shell completions into completions/ via cargo xtask
completions:
    {{cargo}} xtask completions

# Regenerate man pages and shell completions
gen: man completions

# Install ecd binary to ~/.cargo/bin
install:
    {{cargo}} install --path . --force

# Verify crates.io package without uploading
publish-dry-run:
    {{cargo}} publish --dry-run --registry crates-io --allow-dirty

# Remove build artifacts (target/)
clean:
    {{cargo}} clean

# Regenerate per-encoding test fixtures and manifest
fixtures:
    {{cargo}} test --test encodings write_encoding_fixtures -- --ignored
