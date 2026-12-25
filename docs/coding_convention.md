# Coding Conventions

**Scope:** Rust rules, architecture, and coupling. Domain, security, filesystem, and network contracts are in [`context.md`](../context.md) and [`SECURITY.md`](../SECURITY.md); verification commands are in [`CONTRIBUTING.md`](../CONTRIBUTING.md#verification-checklist).

**Governing Laws & Enforcement:**

- **CI Lints (`-D warnings`):** `src/lib.rs` (`forbid(unsafe_code)`, `missing_docs`, `unreachable_pub`, `clippy::unwrap_used`, `clippy::missing_errors_doc`, `clippy::missing_panics_doc`), `clippy.toml` (`disallowed-macros`, `allow-unwrap-in-tests`), and `RUSTDOCFLAGS="-D warnings" cargo doc`.
- **Baseline Principles:** Rust API Guidelines, Functional Core / Imperative Shell (FCIS), Parse Don't Validate (unrepresentable invalid states), acyclic SSOT modules without hollow indirection, and deterministic isolated tests.
- This document specifies only **project-specific contracts, thresholds, exceptions, and conventions not enforced by tooling**.

---

## 1. Naming

Follow [Rust API Guidelines](https://rust-lang.github.io/api-guidelines/naming.html) (`C-CASE`, `C-GETTER`, `C-CTOR`, `C-ITER`; RFC 430). Spell out domain terms (`extension`, not `ext`). Unless established by convention, choose names that are neither overly verbose nor overly abbreviated.

Canonical internal terms and prefixes: `dir` (not `directory`), `repo` (not `repository`), `archive` (not `tarball`), `MAX_*` for upper-bound constants (`MAX_ARCHIVE_BYTES`, `MAX_RETRY_DELAY_MS`), `sensitive` for T1 credential filenames, `ignore` for `.gitignore` rules, and `exclude` for user `--exclude` patterns.

## 2. Conversions

Follow `C-CONV` and `C-CONV-TRAITS` (`From`, `TryFrom`, `AsRef`, `AsMut`) on the most specific invariant-bearing type. Non-panicking unwrap uses `into_inner()`.

---

## 3. Architecture (Functional Core, Imperative Shell)

### 3.1 `src/core/` (Functional Core)

Referentially transparent and pure: no I/O, clock, environment, network, `crate::shell` imports, `&mut self`, interior mutability, or `static mut`. Pass parameters explicitly and transition state by value (`self -> Self`).

**Permitted exceptions:**

1. `Display::fmt(&self, f: &mut Formatter<'_>)`.
2. Local `let mut` variables and owned value parameters (`mut self`, `mut val`).
3. Internal dependency buffers unobservable through APIs.
4. `&mut` parameters on private functions confined to a single `src/core/` module.

### 3.2 `src/shell/` (Imperative Shell)

Encapsulates all I/O and process boundaries. Drives candidate traversal, bounded reads, and settlement through `Selector` in walk order.

### 3.3 Type Invariants

Parse untrusted input at the boundary into valid-by-construction types (enums/newtypes over sentinels, linear typestates, closed value transitions, immutable invariant wrappers).

- **`#[must_use]`:** Required on phase types (`Selector`, `Collection`) and pure non-mutating query functions (omitted on `Result`; `clippy::double_must_use`).
- **Limit Relations:** Enforce via `const _: () = { assert!(...); };`.

### 3.4 Cohesion and Coupling

A module is a direct child of `src/core/` or `src/shell/`. Precedence on conflict: purity (§ 3.1) > coupling > cohesion > size.

- **Boundary-Driven Modularization:** Split modules by architectural boundary—effect/failure domain, invariant/typestate ownership, SSOT authority, or external protocol/format—rather than by feature or algorithm step. Keep shared invariants and private representations in one module; never split a module if doing so creates a cycle or forces `pub(crate)`/`pub(super)` leakage. Subdirectories (`dir/mod.rs`) are permitted only when an independent dependency or protocol axis forms a strict DAG (e.g. `remote/{client,archive}.rs`, `local/walk.rs`).
- **Coupling & Visibility:** Acyclic DAG, single rule owner ([`src/core/policy.rs`](../src/core/policy.rs)), no hollow indirection (single-impl traits or pass-through wrappers in `src/core/`), and minimal visibility (`unreachable_pub`). All `src/core/` submodules stay private (`mod`), and `src/shell/` and `src/lib.rs` import exclusively from the `crate::core::*` facade in [`src/core/mod.rs`](../src/core/mod.rs) (`#[cfg(test)]` re-exports limited to SSOT constants/helpers needed by shell tests). Use `crate::` paths (no `super::super`).
- **Single-Caller Items:** Move `pub(crate)`/`pub(super)` items with one caller file into that caller (exempt: `src/core/policy.rs`, same-directory helpers, `shell` -> `core` calls, `src/lib.rs` exports).
- **Review Thresholds:** Fan-out `>5` internal modules (`src/core/`) or `>6` (`src/shell/`); file size `>400` non-test lines is a review signal only, never a reason to split across an invariant boundary.
- **Checks:** `grep` over `src/` for direction, `super::super`, and visibility; import graph for cycles and fan-out.

---

## 4. Dependencies

Prefer `std`. Every `Cargo.toml` dependency requires an explanatory rationale comment.

---

## 5. Errors and Panics

- Structured domain errors ([`context.md`](../context.md) § 2); `shell` decorates I/O errors with the associated path or operation.
- `unwrap()` is forbidden outside tests (`clippy::unwrap_used`). `expect()` is permitted solely for provably unreachable invariant branches with explanatory messages.

---

## 6. Documentation and Comments

Enforced by `rustc` (`missing_docs`), `clippy` (`missing_errors_doc`, `missing_panics_doc`), and `cargo doc` (`-D warnings`).

- **Rustdoc Style:** `///` for items (`//!` for modules and crate root). First line is a single third-person declarative sentence ending with a period, English only.
- **Examples:** Public APIs require `# Examples` verified as doctests (`no_run` when external state is required).
- **Comments:** Explain non-obvious rationale, not syntax; number multi-phase algorithm steps; never commit dead code.

---

## 7. Testing

Prefer deterministic, table-driven tests (`cases = [...]`) asserting behavioral contracts (exact text only for README-specified output; unique variant or fragment otherwise).

- **Property Tests:** Open input spaces (escaping, sanitization, path normalization, exclude patterns) use `proptest` with `crate::core::proptest_config()` in `core` `properties` modules.
- **Formal Verification (Kani):** Pure core invariants (e.g. retry-timing bounds in `src/core/remote/retry.rs`) are proven with `#[kani::proof]` harnesses gated on `#[cfg(kani)]`, run via `cargo kani` (`scripts/verify-kani.sh`; on Windows this runs in WSL).
- **In-Memory Limits:** Validate `MAX_FILE_COUNT` and `MAX_OUTPUT_SIZE` via `Selector` without disk I/O.
- **Isolation & Mocking:** Shell tests use `crate::shell::testing::TempDirGuard`; mock HTTP via local `TcpListener` on `127.0.0.1:0` (`MockServer`), never external network calls.
