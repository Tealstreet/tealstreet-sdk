# Derive replay reference

Test-only TypeScript adapter, retained as the Rust replay oracle for Derive v3
perpetuals (TEAL-229) and recorded public option data (TEAL-432). Production registries use `RustEngineExchange`; keep this
out of production imports. The wire mapping both sides implement is the "Public
data mapping" section of `docs/plans/DERIVE_RUST_PORT.md`; change the spec, this
reference and the Rust venue together. Private accounts refuse until PR 3.
