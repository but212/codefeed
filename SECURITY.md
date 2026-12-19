# Security Policy

## Supported Versions

Only the latest release receives security fixes.

## Reporting a Vulnerability

- **Do not open public GitHub issues for security vulnerabilities.**
- Report privately through [GitHub Security Advisories](https://github.com/but212/codefeed/security/advisories/new).

## Threat Model

| # | Threat | Mitigation |
| :--- | :--- | :--- |
| T1 | Secret disclosure in digest | Path/name exclusion ([`src/core/policy/mod.rs`](src/core/policy/mod.rs)). Content is not scanned (see Non-Goals). |
| T2 | Resource exhaustion | Size, count, depth, and path limits; bounded reads and channels; timeouts ([`context.md`](context.md) § 3.2, § 4). |
| T3 | Credential forwarding across origins | Origin validation; redirects strip authorization headers ([`context.md`](context.md) `I-06`). |
| T4 | Injection into terminals, XML, or LLM boundaries | Contextual output escaping ([`context.md`](context.md) `I-04`, § 3.2). XML isolates file bodies; text isolates headers/paths while emitting bodies verbatim. |
| T5 | Traversal outside source root | Symlinks ignored; metadata checked prior to open ([`context.md`](context.md) § 3.2). |

### Assumptions

- **Quiescent tree:** Local source files remain unchanged during scanning. Concurrent modifications or symlink swaps are outside the threat model.
- **Data-only remote archives:** GitHub, GitLab, and Codeberg tarballs are processed strictly as untrusted data under local path-classification rules.

### Non-Goals

- **No secret/entropy scanning:** Filtering matches paths and names only. Hard-coded secrets in source files are not redacted.
- **In-memory token lifetime:** Zeroization is limited to tokens, environment buffers, and error responses on drop; copies in HTTP client internals, OS process environment, or error formatters are not zeroized.
- **Text format delimiter and ANSI isolation:** `--format text` emits file bodies as verbatim UTF-8 without delimiter rewriting or ANSI stripping. Strict isolation requires `--format xml`.
