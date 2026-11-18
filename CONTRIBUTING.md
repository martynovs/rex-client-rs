# Contributing

Install the pinned Rust toolchain, Node.js 22+, and `just`, then run:

```sh
just ci
```

No live Rex server is needed for CI. `just verify`, `just live-test`, and `just inspect` are opt-in, read-only live checks.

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
