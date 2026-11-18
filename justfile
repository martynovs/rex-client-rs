# Development commands. Node.js 22+ and the pinned Rust toolchain are required.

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

# Run all checks used in CI. No live Rex server is needed.
ci: fmt-check generate-check clippy test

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
