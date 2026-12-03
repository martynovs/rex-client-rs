# Development commands. See CONTRIBUTING.md for tool requirements.
set shell := ["bash", "-euo", "pipefail", "-c"]

crap_args := "--lcov ./tmp/lcov.info --exclude 'generated/**' --exclude 'codegen/tests/**'"

# List available commands.
default:
    @just --list

# Build the client and generator.
build:
    cargo build --workspace --locked

# Format Rust sources and enforce readable item/attribute spacing.
fmt:
    node tools/format.mjs

# Verify formatting without editing files.
fmt-check:
    node tools/format.mjs --check

# Regenerate the inspectable API and manifest from the pinned schema.
generate:
    node tools/codegen.mjs

# Verify checked-in generated files are reproducible.
generate-check:
    node tools/codegen.mjs --check

# Run all offline Rust, compile-fail, generator, and JavaScript tests.
test:
    cargo test --workspace --locked
    node --test tools/*.test.mjs

# Run Clippy with warnings treated as errors.
clippy:
    cargo clippy --workspace --all-targets --locked -- -D warnings

# Check formatting and run Clippy with warnings treated as errors.
lint: fmt-check clippy

# Reject handwritten Rust files over 30 KiB; generated bindings are exempt.
large-files:
    #!/usr/bin/env bash
    set -euo pipefail
    oversized=$(find build.rs src codegen/src tests codegen/tests examples -type f -name '*.rs' -size +30720c -exec wc -lc {} +)
    if [[ -n "$oversized" ]]; then
        printf 'Rust files over 30 KiB (lines, bytes, path):\n%s\n' "$oversized" >&2
        exit 1
    fi

# Report Change Risk Anti-Patterns scores for handwritten Rust code.
crap: _collect-coverage
    cargo crap {{ crap_args }} 2>&1 | tee ./tmp/crap.log

# Reject new over-threshold functions and regressions against the baseline.
crap-ci: _collect-coverage
    #!/usr/bin/env bash
    set -euo pipefail
    cargo crap {{ crap_args }} --baseline .cargo-crap.json --format json --output ./tmp/crap-delta.json 2>&1 | tee ./tmp/crap-ci.log
    threshold=$(awk -F ' *= *' '$1 == "threshold" { print $2 }' .cargo-crap.toml)
    jq -e --argjson threshold "$threshold" '
        if (.diagnostics.matched_files // 0) == 0 or (.entries | length) == 0 then error("No covered source in CRAP report") else
            [.entries[] | select(.status == "regressed" or (.status == "new" and .crap > $threshold))]
            | if length == 0 then "CRAP gate passed" else .[] | halt_error(1) end
        end
    ' ./tmp/crap-delta.json

# Snapshot existing over-threshold functions only. Review any baseline diff.
crap-baseline: _collect-coverage
    #!/usr/bin/env bash
    set -euo pipefail
    cargo crap {{ crap_args }} --format json --output ./tmp/crap-full.json 2>&1 | tee ./tmp/crap-baseline.log
    threshold=$(awk -F ' *= *' '$1 == "threshold" { print $2 }' .cargo-crap.toml)
    jq -e --argjson threshold "$threshold" --arg prefix "$PWD/" '
        if (.diagnostics.matched_files // 0) == 0 or (.entries | length) == 0 then error("No covered source in CRAP report") else
            .entries |= (map(select(.crap > $threshold)) | map(.file |= ltrimstr($prefix)))
            | .diagnostics.source_only.examples |= map(ltrimstr($prefix))
            | .diagnostics.lcov_only.examples |= map(ltrimstr($prefix))
        end
    ' ./tmp/crap-full.json > ./tmp/crap-baseline.json
    mv ./tmp/crap-baseline.json .cargo-crap.json

# Run all checks used in CI. No live Rex server is needed.
ci: lint generate-check test large-files crap-ci

[private]
_collect-coverage:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p ./tmp
    # Use the pinned toolchain's LLVM tools even if Homebrew Rust is first on PATH.
    toolchain=$(rustup show active-toolchain | cut -d ' ' -f 1)
    export CARGO_LLVM_COV_TARGET_DIR="$PWD/tmp/llvm-cov-target"
    rustup run "$toolchain" cargo llvm-cov --workspace --locked --include-build-script --lcov --output-path ./tmp/lcov.info 2>&1 | tee ./tmp/llvm-cov.log

# Capture a live server's schema into a candidate, leaving the baseline unchanged.
capture:
    cargo run --locked --bin rex-codegen -- capture --out schema/candidate.json

# Report schema drift against the current candidate.
schema-check:
    cargo run --locked --bin rex-codegen -- check --old schema/snapshot.json --new schema/candidate.json

# Promote a compatible candidate. Existing-contract or revision changes are refused.
promote:
    cargo run --locked --bin rex-codegen -- promote --snapshot schema/candidate.json --out schema/snapshot.json

# Promote after explicitly reviewing changed contracts/revision. Unsupported schemas still fail.
promote-reviewed:
    cargo run --locked --bin rex-codegen -- promote --snapshot schema/candidate.json --out schema/snapshot.json --accept-breaking

# Verify the live server matches the pinned schema (read-only).
verify:
    cargo run --locked --bin rex-codegen -- verify

# Run read-only integration tests against a live matching Rex server.
live-test:
    cargo test --locked --test transport live_read_only_contract_and_concurrent_calls -- --ignored

# Print server version and sessions using the strongly typed client (read-only).
inspect:
    cargo run --locked --example inspect
