# Domain Context -- codefeed

Defines domain terms, invariants, and functional-core / imperative-shell boundaries. Threat model and non-goals: [`SECURITY.md`](SECURITY.md); policy constants and exclusion lists: [`src/core/policy/mod.rs`](src/core/policy/mod.rs).

## 1. Purpose

Converts a local directory or public/authenticated GitHub, GitLab (`gitlab.com`), or Codeberg (`codeberg.org`) repository into a single text digest for LLMs. Collection and rendering must finish before delivery. File replacement is atomic; stdout delivery follows the [README contract](README.md#output).

## 2. Glossary

### Inputs and Configuration

- `Source`: `Local(PathBuf)` or `Remote(RemoteSource)` (`RemoteSource` has `#[non_exhaustive]` variants `Github { owner, repo, reference }`, `Gitlab { namespace, repo, reference }`, and `Codeberg { owner, repo, reference }`). Parsed via `Source::parse_os` / `FromStr`.
- `RepoOwner`, `GitlabNamespace`, and `RepoName`: Distinct validated types for GitHub/Codeberg/GitLab repository coordinates (`Deref<Target = str>`), enforcing URL path safety (non-empty, not `.`/`..`, no `/`, `\`, `?`, `#`, `%`, whitespace, or ASCII control characters per segment; `GitlabNamespace` allows one or more `/`-separated segments) in [`source.rs`](src/core/source.rs).
- `GitRef`: Validated, trimmed revision rejecting `.` and `..` (`Deref<Target = str>`).
- `Subpath`: Validated relative directory scope (`I-07`, `Deref<Target = str>`), collapsing empty and `.` segments.
- `OutputTarget`: `File(PathBuf)` or `Stdout`.
- `ResolvedOutput`: Filesystem-resolved target (`shell`-private, from `output::resolve`).
- `DigestFormat`: `Text` or `Xml`.
- `ExcludePatterns`: Validated user patterns in `.gitignore` syntax, relative to source root, case-sensitive, layered after default exclusions (`.*` and `NOISE`) so `!` can re-include hidden segments or lockfiles. Blank lines and `#` comments act as identity rules; `\` matches as U+FFFD on all platforms. Validated sets can be combined in rule order with `ExcludePatterns::try_combine`.
- `Limits`: Configurable finite resource limits (`max_file_size`, `max_output_size`, `max_file_count`, `max_path_depth`, `max_dir_entries`), defaulting to the constants in [`src/core/policy/mod.rs`](src/core/policy/mod.rs).
- `RunConfig`: Aggregate of `source`, `output`, `format`, `exclude`, `limits`, and optional `subpath`.

### Candidate Collection

- `Candidate`: `Valid(NormalizedPath)` or `Unstorable`. Unstorable entries (non-UTF-8 or `> MAX_PATH_BYTES`) are counted in `unstorable_skipped` outside storable candidate budgets. Ignored entries are `None` at classification and discarded before selection.
- `NormalizedPath`: Non-empty, slash-separated UTF-8 relative path without empty, `.`, or `..` segments, within `MAX_PATH_BYTES` (I-03).
- `Selector`: Linear state managing contiguous path/content arenas (`spans`, `path_arena`, `content_arena`), `seen_paths` (`HashSet<NormalizedPath>`), `unstorable_skipped`, and `limits`. Admission checks the storable candidate budget from `seen_paths.len()` against `limits.max_file_count`, derives per-directory tallies on overflow via `first_dir_key`, and checks path uniqueness. `finish` derives the skipped tally as `(seen_paths.len() - spans.len()) + unstorable_skipped`.
- `PendingFile`: A storable path that passed `Selector::admit_file`. Owns the selector until `settle` records the body outcome.
- `Collection`: `label`, optional `revision`, optional `subpath`, `files: SortedFiles`, and `skipped` (`selector.rs`).

### Storage

- `FileRecord<'a>`: Borrowed `path` and `content` view.
- `SortedFiles`: Contiguous `path_arena` and `content_arena` indexed by `spans`, sorted by `cmp_path` where no stored path is a directory prefix of another (I-01). Uniqueness enforced upstream at selector admission; read via `SortedFiles::iter` yielding `FileRecord`.

### Rendering and Results

- `BoundedBuffer`: In-memory writer aborting when output exceeds `limits.max_output_size`.
- `RenderedDigest`: Struct of `bytes` and `estimated_tokens` without delivery target knowledge.
- `IngestReport`: `output` (from `RunConfig`), `included_files`, `skipped_files`, `estimated_tokens` (`#[non_exhaustive]`).

### Errors

- `ErrorDetail`: Sanitized error text constructed exclusively via `ErrorDetail::new` (`Deref<Target = str>`).
- `DomainError`: Core failures (`Usage`, `InvalidSource`, `UnsupportedSource`, `InvalidMetadata` carrying `ErrorDetail`; `CandidateLimitExceeded(Box<LimitExceededError>)`; `OutputTooLarge(Box<LimitExceededError>)`).
- `IngestError`: Shell error wrapping `DomainError`, `Io`, `Http(ErrorDetail)`, and `Api(Box<RemoteApiError>)`.

## 3. Invariants

### 3.0 Overarching Laws

All domain invariants derive from five overarching laws (extending [AGENTS.md § 1.3](AGENTS.md) SSOT and [coding convention § 3](docs/coding_convention.md#3-architecture-functional-core-imperative-shell)):

- **L1 (Boundary Construction & Algebraic Closure):** Untrusted inputs, tainted text, paths, and credentials pass once through a single encapsulated constructor or boundary resolver; invalid combinations are unrepresentable via sum types and typestates.
- **L2 (Canonical Path & Native Boundary Identity):** OS-path CLI boundaries (`<SOURCE>`, `--output=<PATH>`) preserve native `OsStr` encodings; repository path identity, deduplication, and diagnostic tie-break sorting operate on canonical `NormalizedPath` values, while unstorable entries are counted separately without raw-byte identity tracking.
- **L3 (Pre-Charge & Bounded Metering):** Resource slots, depths, allocations, and stream budgets are checked and charged *before* reading, expanding, or allocating; worker pools and channels remain bounded.
- **L4 (Concurrent I/O, Deterministic Serial Settlement):** Shell workers/streams perform bounded reads without mutating output; Core admits and settles slots serially (`Selector`), sorts deterministically (`SortedFiles::new`), buffers (`BoundedBuffer`), and delivers atomically only on success.
- **L5 (Runtime Delegation for Cross-Entry & Opaque-Crate Bounds):** Cross-entry relations (uniqueness, prefix-freedom, cumulative budget) and opaque external-crate reads (`tar`) that per-entry types cannot express are enforced by stateful runtime accumulators and shared meters.

### 3.1 Invariant Registry

| ID | Law | Mechanism | Owner | Irreducible Contract |
| :--- | :--- | :--- | :--- | :--- |
| **I-01** | L4, L5 | `runtime` | `SortedFiles::new` | No stored path is a directory prefix of another; enforced on adjacent pairs after `cmp_path` sorting. |
| **I-02** | L2, L5 | `runtime` | `Selector` admission | No two storable candidates share a `NormalizedPath` (`seen_paths`); `Unstorable` entries are counted separately in `unstorable_skipped` without consuming storable candidate slots. |
| **I-03** | L1, L3 | `boundary`, `type` | `src/core/path.rs` (`admit_dir`, `classify_leaf`, `NormalizedPath`, `Candidate`) | `NormalizedPath` is private and `classify_leaf` is its sole non-test constructor, guaranteeing non-empty, slash-separated relative UTF-8 without empty, `.`, or `..` segments within `MAX_PATH_BYTES` (returning `Valid` or `Unstorable`). Segment validity (`.`/`..`/empty/`/`) is enforced structurally in `admit_dir` and `classify_leaf`, independent of policy exclusion rules. |
| **I-04** | L1 | `type` | `ErrorDetail::new`, `sanitize_single_line` | Idempotent sanitizing map ($\sigma \circ \sigma = \sigma$) for untrusted error/path diagnostics; `ErrorDetail::new` sanitizes at construction and shell effects (`io::Error`, `RemoteApiError`, warnings, `Wrote <PATH>`) sanitize through it. |
| **I-05** | L3, L5 | `shell-adapter` | `core/remote/archive.rs` (`MeterState`, `Overrun`), `shell/remote/meter.rs` (`StreamMeter`, `Metered`, `drain_entry`) | Shell/adapter DoS defense: one `Entries::next` call reads `<= MAX_ARCHIVE_HEADER_BYTES` via a shared-reader meter and each entry body is drained before the next call to bound `tar` extension reads; the archive budget includes bytes synthesized by `tar`'s sparse reader. |
| **I-06** | L1 | `shell-adapter` | `core/remote/mod.rs` (`RequestPolicy`, `resolve_token_with`), `core/remote/provider.rs`, `Auth`, `api_error` | Shell/adapter boundary: only the active provider's API origin (`is_api_url(provider, url)` for `GITHUB_API_BASE_URL`, `GITLAB_API_BASE_URL`, or `CODEBERG_API_BASE_URL`) receives tokens; `Authorization`, `X-Github-Api-Version` (GitHub only), and error `Auth` derive from a single `RequestPolicy`. `api_error` constructs provider-specific token hints (`GITHUB_TOKEN_ENV_VARS`, `GITLAB_TOKEN_ENV_VARS`, or `CODEBERG_TOKEN_ENV_VARS` from `core/remote/provider.rs`) only when `Auth` is absent. |
| **I-07** | L1, L2 | `boundary`, `type` | `Subpath` (`path.rs`), `Walk` (`walk.rs`), `archive.rs` | `Subpath` guarantees a non-empty, slash-separated relative path without leading `/`, trailing `/`, `\`, NUL, ASCII control characters, or empty/`.`/`..` segments (collapsing empty and `.` segments at construction). Local and remote pipelines re-root `AdmittedDir::root()`, exclusions, and `max_path_depth` at `Subpath`, failing fast if `Subpath` is missing or not a directory while allowing empty digests when all entries inside are filtered out. |

### 3.2 Non-Reducible Domain & Pipeline Contracts

- **Input & Exclusions:** `--ref` is rejected for local sources; CLI flags (`--output`, `--ref`, `--format`, `--exclude`) defer domain validation to `finish` (last scalar value wins; `--exclude` accumulates in order); `-`-prefixed unknown tokens are rejected as unknown options regardless of UTF-8 validity; `-x`/`--exclude` patterns accumulate in argument order and compile once via `ExcludePatterns::new` (case-sensitive `.gitignore` syntax relative to source root, layered after default `.*` and `NOISE` exclusions; trailing unescaped whitespace trimmed; blank lines, `#` comments, and bare `!` or `/` act as identity rules; invalid globs and POSIX named character classes fail with `DomainError::Usage`; `\` matches `U+FFFD` on all platforms; `!` re-includes paths excluded by default or earlier user patterns and never under an excluded ancestor directory). Remote URL grammar: [README Sources](README.md#sources).
- **Classification, Evaluation Order & Accounting:** Both pipelines follow `[Physical/Stream Bounds] -> [Early Exclusion] -> [Candidate Observation] -> [Depth Check] -> [Prefix-Free Assembly (I-01)]`:
  - *Local walk:* Pruning (`.gitignore`, default/user `--exclude`) runs before directory listing (`> max_dir_entries`, hidden/ignored included -> `InvalidMetadata`, shell DoS defense). Empty or all-ignored directories past `max_path_depth` do not abort; `max_path_depth` (`> max_path_depth` -> `InvalidMetadata`) is checked when a non-ignored candidate file is reached.
  - *Tar stream:* Header reads (`MAX_ARCHIVE_HEADER_BYTES`, including GNU `L`/`K`, PAX `x`, padding, sparse blocks) and decompressed stream bytes (`MAX_ARCHIVE_BYTES`, including reconstructed sparse holes per `I-05`) fail with `InvalidMetadata` even for entries that would be dropped. Non-regular entries drop silently before path normalization, except `Directory`/`Symlink` entries probed for `--path` (`classify_tar_entry`); paths with embedded NUL, `..` root segments, or `..` escaping the archive root fail (`InvalidMetadata`), otherwise leading `.` segments and the first root segment are stripped and `..` segments cancel via free-group reduction.
  - *Path classification & accounting:* Directory segments run structural (`I-03`) and exclusion (default + user) checks. Leaf segments run structural (`I-03`), exclusion (default + user), and ASCII case-insensitive `SENSITIVE_PREFIXES`/`SENSITIVE_EXTENSIONS` (including `.env*`, evaluated on ASCII bytes regardless of UTF-8 validity), returning `Ignored` (`Slot = No`, omitted from skipped counts, never read); non-ignored candidates past `max_path_depth` fail (`InvalidMetadata`). Non-UTF-8 or `> MAX_PATH_BYTES` paths become `Candidate::Unstorable` entries counted in `unstorable_skipped` outside storable `max_file_count` and `seen_paths` (`I-02`, `I-03`). Every storable entry consumes one candidate slot (`max_file_count` overflow aborts without partial output); duplicate `NormalizedPath` entries fail (`InvalidMetadata`, `I-02`). Lazy bounded body read (`max_file_size`) runs iff path is `Candidate::Valid` and declared size `<= max_file_size`; `Included` iff non-binary (no NUL) valid UTF-8 `<= max_file_size`, else counted skipped (`Skipped = (Seen - Included) + Unstorable`).
- **Storage, Ordering & Diagnostics:** `Selector::push_file` rejects before allocation if raw arena bytes exceed `limits.max_output_size`. `SortedFiles::new` sorts component-wise (`cmp_path`). Overflow diagnostics generate only on error paths ([README Limits](README.md#limits)): `MAX_OUTPUT_SIZE` lists `OVERFLOW_LARGEST_FILES` (size desc, then path); `MAX_FILE_COUNT` lists `OVERFLOW_LARGEST_DIRS` (count desc, then name), sorted on raw names before `ErrorDetail` sanitization.
- **Rendering & Delivery:** Single-pass contextual escaping per `I-04`: `text` escapes `\`, `\r`, `\n` and maps controls (`0x00`–`0x08`, `0x0B`, `0x0C`, `0x0E`–`0x1F`, `0x7F`) to `\u{FFFD}` in headers/paths while emitting file bodies verbatim (ANSI preserved); `xml` escapes `&`, `<`, `>`, `"`, `'`, encodes attribute whitespace (`\t`, `\n`, `\r`) as `&#9;`, `&#10;`, `&#13;`, and maps disallowed XML 1.0 chars (C0 controls, `U+FFFE`/`U+FFFF`) to `\u{FFFD}`; tree labels follow the active format; single-line stderr diagnostics and stdout `Wrote <PATH>` map `\t`, `\r`, `\n` to `' '` and other controls to `\u{FFFD}`. One-pass tree (`render.rs`) relies on `NormalizedPath` non-empty segments without trailing `/`; local root uses `root`. `output::resolve` rejects directory-suffixed output paths (`out/`, `out/.`) before resolution, resolves the canonical destination upfront, and excludes it from traversal; `render::collection` buffers in `BoundedBuffer` and `deliver` writes atomically (`.codefeed.{nanos}.{counter}.tmp`, flush, rename, cleanup on error; Unix preserves permissions and warns without failing on parent dir sync error; [README Output](README.md#output)).
- **Local Traversal Pipeline:** (1) `Walk` (`walk.rs`) traverses depth-first in file-name order without following symlinks beneath root (symlinked source root is followed once; non-regular/non-dir entries are dropped), yielding candidates in walk order; excluded dirs are pruned before reading `.gitignore` (in-tree only, read once per dir; symlink, non-regular/non-dir, `> MAX_FILE_SIZE`, unreadable, invalid UTF-8, invalid globs, or POSIX named character class like `[[:digit:]]` fails with `IngestError::Io`; a `.gitignore` directory adds no rules). (2) Up to `MAX_LOCAL_WORKERS` workers inspect metadata and read bounded bodies (`limits.max_file_size + 1`) on `LOCAL_CHANNEL_CAPACITY` channels, capping in-memory bodies at `LOCAL_CHANNEL_CAPACITY + 2` (skipping reads when declared size `> limits.max_file_size`, stopping body reads at the first NUL byte (binary bodies are skipped without reading the remainder); `NotFound`, `PermissionDenied`, and Windows sharing 32 / locking 33 mark files unavailable/skipped; other I/O errors or unreadable dirs abort deterministically in walk order (reads stop at the first NUL, so I/O errors past that point are not observed)). (3) Main thread settles slots in walk order via `Selector::admit_unstorable` and `Selector::admit_file`/`PendingFile::settle`, signaling walker/workers and disconnecting the slot receiver on error.
- **Network & Archive Mechanics:** Streams GitHub `/repos/{owner}/{repo}/tarball/{ref}`, GitLab `/projects/{namespace}%2F{repo}/repository/archive.tar.gz?sha={ref}`, and Codeberg `/repos/{owner}/{repo}/archive/{ref}.tar.gz` (resolving omitted `ref` via `GET /repos/{owner}/{repo}` `default_branch` within `REMOTE_METADATA_BODY_BYTES` via `parse_default_branch`) through gzip/tar into candidate observation without disk spooling (`L3`, `L4`). By **Complete-Stream Integrity (S5)**, concatenated gzip members form one tar stream and remaining members are drained after tar termination to validate every trailer within `MAX_ARCHIVE_BYTES` before delivery (stream/gzip/tar failures abort with `IngestError::Http`; post-tar bytes charge `MAX_ARCHIVE_BYTES`, not `MAX_ARCHIVE_HEADER_BYTES`). Revision SHA extracts from the first `ARCHIVE_PAX_GLOBAL_BYTES` of the PAX header, falling back to the requested ref. `shell/remote/archive.rs::collect` drains the metered multi-member decoder after tar termination before `Selector::finish`; `shell/remote/client.rs` forwards header lookups to `RateLimitHeaders::from_response` in `src/core/remote/retry.rs`. 2xx responses with `Content-Type: text/html` (such as GitLab login redirects) abort before archive streaming with `IngestError::Http`. TLS enforces bundled Mozilla root certificates (`rustls-webpki-roots`), rejecting OS/proxy CAs; empty/whitespace-only token env values are ignored; tokens, env buffers, and error bodies (`REMOTE_ERROR_BODY_BYTES`) are zeroized on drop. Retries (up to `MAX_ATTEMPTS`, `RETRY_INITIAL_DELAY_MS`..`MAX_RETRY_DELAY_MS`, timeouts `REMOTE_TIMEOUT_SECS` / `MAX_ARCHIVE_SECS`) cover transport timeouts/errors, HTTP 429, HTTP 5xx, and HTTP 403 with `Retry-After` or zero quota. By **Monotonic Saturating Server-Wait (S6)**, server wait hints (decimal seconds or HTTP-date, or `x-ratelimit-reset`/`ratelimit-reset` Unix epoch seconds resolved via `saturating_sub(now)`) map monotonically to `Duration` (overflowing all-digit integers saturate to `u64::MAX`), with precedence `valid Retry-After > reset (when remaining == 0) > local backoff`, and any server wait `> MAX_RETRY_DELAY_MS` aborts immediately.

## 4. Limits and Tunables

[`src/core/policy/mod.rs`](src/core/policy/mod.rs) is the single source of truth for domain policy limits and sensitive exclusion lists (`SENSITIVE_PREFIXES`, `SENSITIVE_EXTENSIONS`; `NOISE` lockfiles live in [`src/core/policy/exclude.rs`](src/core/policy/exclude.rs), and `*_TOKEN_ENV_VARS`/`*_API_BASE_URL` live in [`src/core/remote/provider.rs`](src/core/remote/provider.rs)). Shell-local tuning constants live beside their users (`LOCAL_CHANNEL_CAPACITY`/`MAX_LOCAL_WORKERS` in `src/shell/local/mod.rs`, `ARCHIVE_BUFFER_BYTES` in `src/shell/remote/archive.rs`, `REMOTE_TIMEOUT_SECS`/`MAX_ARCHIVE_SECS` in `src/shell/remote/client.rs`). Domain-policy limit relations are verified by compile-time assertions in `policy/mod.rs` and `remote/retry.rs`; shell tuning-constant relations are asserted at their homes (e.g. `REMOTE_TIMEOUT_SECS <= MAX_ARCHIVE_SECS` in `src/shell/remote/client.rs`) ([coding convention § 3.3](docs/coding_convention.md#33-type-invariants)); user-facing outcomes at each limit are in [`README.md`](README.md#limits).

## 5. Functional Core and Imperative Shell

Purity rules and one-way Shell-to-Core dependency: [coding convention § 3](docs/coding_convention.md#3-architecture-functional-core-imperative-shell).

### Core (`src/core/`)

- `cli.rs`: CLI argument parsing, help, and version text.
- `config.rs`: `RunConfig`, `OutputTarget`, `DigestFormat`, and `IngestReport`.
- `error.rs`: Domain errors, `ErrorDetail`, and `sanitize_single_line`.
- `remote/`: Remote fetch planning (`archive_plan`, `ArchivePlan`, `DefaultBranchPlan`), request header/token policy (`RequestPolicy`, `resolve_token_with`) (`mod.rs`), provider HTTP protocol metadata (`token_env_vars`, `api_base_url`) (`provider.rs`), tar entry path normalization, PAX revision parsing, and archive byte-budget state (`MeterState`, `Overrun`) (`archive.rs`), `parse_default_branch` (`metadata.rs`), retry policy, rate-limit header parsing, and `RemoteApiError` (`retry.rs`).
- `path.rs`: `NormalizedPath`, `Candidate`, `AdmittedDir`, `Subpath`, segment classification, and lexical output path splitting (`output_parent_dir`, `split_output_path`).
- `policy/`: `Limits`, limit constants, exclusions, user exclude patterns, opaque `IgnoreRules`, `.gitignore` compilation, and layered `.gitignore` matching (`is_ignored_by_layers`).
- `render.rs`: Text/XML formatting, escaping, tree rendering, output budget, and token estimation.
- `selector.rs`: Candidate settlement, budget accounting, `Collection`, and arena-backed `SortedFiles`.
- `source.rs`: `Source`, `RemoteSource`, `RemoteProvider`, `RepoOwner`, `GitlabNamespace`, `RepoName`, `GitRef`, and remote URL parsing.

### Shell (`src/shell/`)

- `mod.rs`: `ingest` pipeline orchestration.
- `io.rs`: Shared leaf I/O and stdio line helpers (`read_capped`, `write_stdout_line`, `write_stderr_line`).
- `cli.rs`: CLI orchestration, stream selection, stdout/stderr reporting, and exit codes.
- `error.rs`: `IngestError` and sanitized I/O error constructors.
- `local/`: Local walk (`walk.rs`), `.gitignore` loading, and ordered producer/worker pipeline (`mod.rs`).
- `remote/`: Collection orchestration in `mod.rs`; HTTP configuration, credentials, request execution, retries, and response errors in `client.rs`; metered tarball ingestion in `archive.rs` and `meter.rs`.
- `output.rs`: Destination resolution, atomic file writes, and delivery.
- `testing.rs`, `testing/temp_dir.rs`: Test helpers and shared `TempDirGuard`.

### Public API (`src/lib.rs`)

Exports: `ingest`, `RunConfig`, `Limits`, `ExcludePatterns`, `Source`, `RemoteSource`, `GitRef`, `Subpath`, `RepoOwner`, `GitlabNamespace`, `RepoName`, `OutputTarget`, `DigestFormat`, `IngestReport`, `IngestError`, `DomainError`, `ErrorDetail`, `LimitExceededError`, `RemoteApiError`, and hidden `cli::run_cli`. All other items are `pub(crate)`.
