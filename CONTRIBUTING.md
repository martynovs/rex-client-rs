# Contributing

Install Rust with `rustup`, Node.js 22+, and mise. The Rust toolchain file pins the compiler and LLVM coverage tools; `mise.toml` pins `just`, `jq`, `cargo-llvm-cov`, and `cargo-crap`.

```sh
mise install
mise exec -- just ci
```

No live Rex server is needed for CI. `just verify`, `just live-test`, and `just inspect` are opt-in, read-only live checks.

## Quality checks

- `just lint` checks formatting and runs workspace Clippy with warnings treated as errors.
- `just crap` reports Change Risk Anti-Patterns scores from workspace test coverage. `just crap-ci` fails on new functions above 30 or regressions against `.cargo-crap.json`. The baseline records existing debt; use `just crap-baseline` only to accept it deliberately, and review the diff. Generated bindings and integration test sources are not scored.
- `just large-files` fails if a handwritten Rust file exceeds 30 KiB. The generated API export is exempt.

`just ci` runs these checks alongside the offline tests and generated API reproducibility check. Coverage reports and logs are written under `tmp/`.

## Module layout

Keep `lib.rs` and `mod.rs` limited to module declarations, imports, and re-exports. Crate and module docs can stay there; put types, implementations, tests, and generated includes in named modules.

## Generated code

Do not edit `generated/api.rs` by hand. Change the generator or pinned schema, run `just generate`, and include the updated export and manifest in your change.

For a server update:

1. `just capture` creates a candidate without overwriting the baseline.
2. `just schema-check` reports contract and revision changes.
3. Review the changes; use `just promote` or explicitly `just promote-reviewed`.
4. Run `just generate` and `just ci`.

Keep capture files free of local runtime metadata or credentials. The capture command omits creator host IDs automatically.

## Type safety

Prefer generated request types, constructors, and typed client methods. Add compile-fail coverage when introducing nominal ID or enum boundaries. Preserve absent/null distinctions and unknown open-enum values.

New JSON Schema features must be supported by both the compiler and runtime validator, with regression tests. Do not replace unsupported constructs with silent JSON fallbacks. Semantic refinements belong in `codegen/src/semantic.rs` and must use explicit, reviewable rules.

## Formatting

Use `just fmt` rather than rustfmt alone: it also inserts blank lines between items and before attributes following fields. `just ci` checks both formatting and reproducible generated output.

Contributions are licensed under the project's MIT license.
