# shellcheck disable=all
# Default recipe (runs when just is called without arguments)
default:
    @just --list

# Read the pinned Rust channel from rust-toolchain.toml.
rust_toolchain := `sed -nE 's/^channel[[:space:]]*=[[:space:]]*"([^"]+)"/\1/p' rust-toolchain.toml | grep -E '^.+$'`

# Format Rust code
format:
    cargo +nightly-2026-07-30 fmt --all

# Check if code is formatted
format-check:
    cargo +nightly-2026-07-30 fmt --all -- --check

# Verify Cargo.lock is in sync with workspace manifests.
lockfile-check:
    cargo fetch --locked

# Lint Rust code using clippy (macOS omits --all-features).
lint: lockfile-check
    #!/usr/bin/env bash
    set -euo pipefail
    if [ "$(uname -s)" = "Darwin" ]; then
        cargo +{{rust_toolchain}} clippy --workspace --all-targets --timings
    else
        cargo +{{rust_toolchain}} clippy --workspace --all-features --all-targets --timings
    fi

# Build Tailwind CSS for the web UI.
build-css:
    cd crates/web/ui && ./build.sh

# Build Vite frontend JS (TS/TSX -> dist/).
build-frontend:
    cd crates/web/ui && npm run build

# Build the service worker (sw.ts -> sw.js).
build-sw:
    cd crates/web/ui && npm run build:sw

# Build all web assets (Vite JS + Tailwind CSS + service worker).
build-web-assets:
    ./scripts/build-web-assets.sh

# Ad-hoc codesign debug binaries (macOS only, requires MACOS_CODESIGN_IDENTITY).
# Signs the main binary and all test binaries in target/debug/deps/ so Little
# Snitch doesn't prompt on every rebuild during local dev.
codesign-debug:
    #!/usr/bin/env bash
    [ "$(uname -s)" = "Darwin" ] || exit 0
    [ -n "${MACOS_CODESIGN_IDENTITY:-}" ] || exit 0
    id="${MACOS_CODESIGN_IDENTIFIER:-org.chelix.dev}"
    sign() { codesign --force --sign "$MACOS_CODESIGN_IDENTITY" --identifier "$id" "$1" 2>/dev/null || true; }
    # Main binary
    if [ -f target/debug/chelix ]; then sign target/debug/chelix; fi
    # Test binaries (Mach-O executables, skip .d/.fingerprint/dylib)
    for bin in target/debug/deps/chelix*; do
        if [ -f "$bin" ] && [ -x "$bin" ] && [ "${bin##*.}" != "d" ]; then sign "$bin"; fi
    done

# Build the project
build: build-web-assets
    cargo build
    just codesign-debug

# Build in release mode
build-release:
    ./scripts/cargo-build-chelix.sh --release

# Run local dev server with workspace-local config/data dirs.
dev-server: build-web-assets
    cargo build --bin chelix
    just codesign-debug
    CHELIX_CONFIG_DIR="{{justfile_directory()}}/.chelix/config" CHELIX_DATA_DIR=.chelix/ cargo run --bin chelix

# Run all CI checks (format, lint, build, test)
ci: format-check build-web-assets lint i18n-check build test

# Compile once, then run Rust tests.
# Uses the same Rust toolchain as clippy/local-validate so the build cache
# is shared — no double-compilation.
build-test: build-web-assets
    #!/usr/bin/env bash
    set -euo pipefail
    echo "==> Building all workspace targets (bins + tests)..."
    if [ "$(uname -s)" = "Darwin" ]; then
        cargo +{{rust_toolchain}} build --workspace --all-targets
    else
        cargo +{{rust_toolchain}} build --workspace --all-features --all-targets
    fi
    just codesign-debug
    echo "==> Build complete. Running Rust tests..."
    if [ "$(uname -s)" = "Darwin" ]; then
        cargo +{{rust_toolchain}} nextest run --workspace
    else
        cargo +{{rust_toolchain}} nextest run --workspace --all-features
    fi

# Run the same Rust preflight gates used before release packaging.
release-preflight: lint
    cargo +nightly-2026-07-30 fmt --all -- --check

# Dispatch release workflow from GitHub Actions (normal mode).
release-workflow ref='main':
    gh workflow run release.yml --ref {{ref}} -f dry_run=false

# Dispatch release workflow from GitHub Actions (dry-run mode).
release-workflow-dry ref='main':
    gh workflow run release.yml --ref {{ref}} -f dry_run=true

# Dispatch both release workflow modes for the same ref (dry-run then normal).
release-workflow-both ref='main':
    gh workflow run release.yml --ref {{ref}} -f dry_run=true
    gh workflow run release.yml --ref {{ref}} -f dry_run=false

# Regenerate CHANGELOG.md from git history and tags.
changelog:
    git-cliff --config cliff.toml --output CHANGELOG.md

# Preview unreleased changelog entries from commits since the last tag.
changelog-unreleased:
    git-cliff --config cliff.toml --unreleased

# Generate release entries for unreleased commits under the provided version.
changelog-release version:
    git-cliff --config cliff.toml --unreleased --tag "{{version}}" --strip all

# Commit all changes, push branch, create/update PR, and run local validation.
# All args are optional; defaults are auto-generated from branch + changed files.
ship commit_message='' pr_title='' pr_body='':
    ./scripts/ship-pr.sh {{ quote(commit_message) }} {{ quote(pr_title) }} {{ quote(pr_body) }}

# Run all tests with the shared Clippy build cache and OS-specific features.
# On macOS: build and nextest use the default features.
# On Linux: nextest uses --all-features.
# Builds first so codesign can run before test execution (prevents Little Snitch prompts).
test: build-web-assets
    #!/usr/bin/env bash
    set -euo pipefail
    if [ "$(uname -s)" = "Darwin" ]; then
        cargo +{{rust_toolchain}} build --workspace --all-targets
        just codesign-debug
        cargo +{{rust_toolchain}} nextest run --workspace
    else
        cargo +{{rust_toolchain}} nextest run --workspace --all-features
    fi

# Run contract test suites (channel, provider, memory, tools)
contract-tests:
    cargo test -p chelix-channels contract
    cargo test -p chelix-providers contract
    cargo test -p chelix-memory contract
    cargo test -p chelix-tools contract

# Verify locale key parity across frontend i18n bundles.
i18n-check:
    ./scripts/i18n-check.sh

# Build the APNS push relay.
courier-build:
    cargo build -p chelix-courier --release

# Cross-compile courier for linux/x86_64.
courier-cross:
    cargo build -p chelix-courier --release --target x86_64-unknown-linux-gnu

# Deploy courier to remote server(s) via Ansible.
courier-deploy:
    cd apps/courier/deploy && ansible-playbook playbook.yml

# Run the APNS push relay (dev).
courier-run *ARGS:
    cargo run -p chelix-courier -- {{ARGS}}

