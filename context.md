# Domain Context -- codefeed

Defines domain terms, invariants, and functional-core / imperative-shell boundaries. Threat model and non-goals: [`SECURITY.md`](SECURITY.md); policy constants and exclusion lists: [`src/core/policy.rs`](src/core/policy.rs).

## 1. Purpose

Converts a local directory or public/authenticated GitHub, GitLab (`gitlab.com`), or Codeberg (`codeberg.org`) repository into a single text digest for LLMs. Collection and rendering must finish before delivery. File replacement is atomic; stdout delivery follows the [README contract](README.md#output).

## 2. Glossary

### Inputs and Configuration

- `Source`: `Local(PathBuf)` or `Remote(RemoteSource)`. `RemoteSource { host, repo, reference }` is a plain struct: `host: RemoteHost` (`Github(UrlSegment) | Gitlab(GitlabNamespace) | Codeberg(UrlSegment)`), `repo: UrlSegment`, optional `reference: Option<GitRef>`. Parsed via `Source::parse_os` / `FromStr`.
- `UrlSegment` / `GitlabNamespace`: Validated URL path segments (`Deref<Target = str>`): non-empty, not `.`/`..`, no `/`, `\`, `?`, `#`, `%`, whitespace, or ASCII controls (`GitlabNamespace` allows `/`-separated segments). `UrlSegment::repo_owner` / `UrlSegment::repo_name` ([`source.rs`](src/core/source.rs)).
- `GitRef`: Validated, trimmed revision rejecting `.` and `..` (`Deref<Target = str>`).
- `Subpath`: Validated relative directory scope (`I-07`, `Deref<Target = str>`), collapsing empty and `.` segments.
- `OutputTarget`: `File(PathBuf)` or `Stdout`.
- `ResolvedOutput`: Filesystem-resolved target (`shell`-private, from `output::resolve`), holding `Stdout` or `File(ResolvedFile)` with canonical parent and target path.
- `DigestFormat`: `Text` or `Xml`.
- `ExcludePatterns`: Case-sensitive `.gitignore` user rules relative to source root, layered after defaults (`.*`, `NOISE`) so `!` can re-include hidden segments or lockfiles. Blanks and `#` comments are identity rules; leading UTF-8 BOMs stripped; `\` matches U+FFFD on all platforms. `try_combine` merges in rule order; exact duplicates collapse to their last occurrence.
- `Limits`: Configurable finite resource limits (`max_file_size`, `max_output_size`, `max_file_count`, `max_path_depth`, `max_dir_entries`), defaulting to the constants in [`src/core/policy.rs`](src/core/policy.rs).
- `RunConfig`: Aggregate of `source`, `output`, `format`, `exclude`, `limits`, and optional `subpath`.

### Candidate Collection

- `Candidate`: `Valid(NormalizedPath)` or `Unstorable`. Unstorable entries (non-UTF-8 or `> MAX_PATH_BYTES`) are counted in `unstorable_skipped` outside storable candidate budgets. Ignored entries are `None` at classification and discarded before selection.
- `NormalizedPath`: Non-empty, slash-separated UTF-8 relative path without empty, `.`, or `..` segments, within `MAX_PATH_BYTES` (I-03).
- `Selector`: Linear state holding `entries: HashMap<NormalizedPath, Option<String>>` (`Some(content)` stored, `None` skipped), `stored_bytes`, `unstorable_skipped`, and `limits`. `admit` checks uniqueness (`entries.contains_key`), then `limits.max_file_count` (overflow tallies tie-broken by `cmp_path`), returning linear `PendingFile`; `observe` checks `max_file_size` (`O(1)`) before scanning for NUL and stores UTF-8 text or `None`. `finish` partitions `entries` into sorted `files` and `skipped` (`None` + `unstorable_skipped`), enforces `I-01`, and returns [`Collection`].
- `Collection`: `label`, optional `revision`/`subpath`, `files: Vec<(NormalizedPath, String)>`, `stored_bytes`, `skipped` (`selector.rs`), built by `Selector::finish`; `iter` yields `FileRecord`.

### Storage

- `FileRecord<'a>`: Borrowed `path` and `content` view, yielded by `Collection::iter`.

### Rendering and Results

- Rendering: `render::collection_with` streams rendered bytes through a callback sink (`FnMut(&[u8]) -> Result<(), E>`) with a chunk-split-invariant `TokenCounter`, returning `estimated_tokens` or `RenderError<E>` (`Domain(DomainError) | Sink(E)`), enforcing `max_output_size` via `BoundedSink`. `render::collection` shares the same rendering core into a `Vec<u8>` buffer for stdout delivery.
- `IngestReport`: `included_files`, `skipped_files`, `estimated_tokens` (`#[non_exhaustive]`).

### Errors

- `DomainError` / `IngestError`: Layered ingestion failures (`#[non_exhaustive]`): pure `DomainError` (`src/core/error.rs`) carries `Usage(ErrorDetail)`, `CandidateLimitExceeded(Box<LimitExceededError>)`, `InvalidSource(ErrorDetail)`, `UnsupportedSource(ErrorDetail)`, `InvalidMetadata(ErrorDetail)`, `OutputTooLarge(Box<LimitExceededError>)`; shell `IngestError` (`src/shell/error.rs`) wraps `Domain(DomainError)` plus `Io(IoError)` (private `io::Error` newtype), `Http(ErrorDetail)`, `Archive(ErrorDetail)`, `Api(Box<RemoteApiError>)`. `ErrorDetail` and `IoError` enforce single-line control-character-free text at construction (I-04), and `IngestError` implements `Error::source()`.

## 3. Invariants

### 3.0 Overarching Laws

All domain invariants derive from five overarching laws (extending [AGENTS.md § 1.3](AGENTS.md) SSOT and [coding convention § 3](docs/coding_convention.md#3-architecture-functional-core-imperative-shell)):

- **L1 (Boundary Construction & Algebraic Closure):** Untrusted inputs, tainted text, paths, and credentials pass once through a single encapsulated constructor or boundary resolver; invalid combinations are unrepresentable via sum types and typestates.
- **L2 (Canonical Path & Native Boundary Identity):** OS-path CLI boundaries (`<SOURCE>`, `--output=<PATH>`) preserve native `OsStr` encodings; repository path identity, deduplication, and diagnostic tie-break sorting operate on canonical `NormalizedPath` values, while unstorable entries are counted separately without raw-byte identity tracking.
- **L3 (Pre-Charge & Bounded Metering):** Resource slots, depths, allocations, and stream budgets are checked and charged *before* reading, expanding, or allocating.
- **L4 (Bounded I/O, Deterministic Serial Settlement):** Shell reads bounded entries without mutating output; Core admits and settles slots serially (`Selector`), sorts deterministically (`Selector::finish`), renders within `max_output_size` (streaming to a temporary file for `-o <PATH>`, buffering in `Vec<u8>` for `-o -`), and delivers atomically only on success.
- **L5 (Runtime Delegation for Cross-Entry & Opaque-Crate Bounds):** Cross-entry relations (uniqueness, prefix-freedom, cumulative budget) and opaque external-crate reads (`tar`) that per-entry types cannot express are enforced by stateful runtime accumulators and shared meters.

### 3.1 Invariant Registry

| ID | Law | Mechanism | Owner | Irreducible Contract |
| :--- | :--- | :--- | :--- | :--- |
| **I-01** | L4, L5 | `runtime` | `Selector::finish` | No stored path is a directory prefix of another; enforced on adjacent pairs after `cmp_path` sorting. |
| **I-02** | L2, L5 | `runtime` | `Selector` admission | No two storable candidates share a `NormalizedPath` (`entries`); `Unstorable` entries are counted separately in `unstorable_skipped` without consuming storable candidate slots. |
| **I-03** | L1, L3 | `boundary`, `type` | `src/core/path.rs` (`admit_dir`, `classify_leaf`, `NormalizedPath`, `Candidate`) | `NormalizedPath` is private and `classify_leaf` is its sole non-test constructor, guaranteeing non-empty, slash-separated relative UTF-8 without empty, `.`, or `..` segments within `MAX_PATH_BYTES` (returning `Valid` or `Unstorable`). Segment validity (`.`/`..`/empty/`/`) is enforced structurally in `admit_dir` and `classify_leaf`, independent of policy exclusion rules. |
| **I-04** | L1 | `type` | `ErrorDetail::new`, `IoError`, `DomainError` / `IngestError` / `RemoteApiError` constructors, `sanitize_single_line` | Idempotent sanitizing map ($\sigma \circ \sigma = \sigma$) for untrusted error/path diagnostics; `ErrorDetail` and `IoError` enforce sanitized text at construction (`DomainError`, `IngestError::Io`/`Http`/`Archive`, `RemoteApiError`) and shell warnings/`Wrote <PATH>` sanitize through `sanitize_single_line`. |
| **I-05** | L3, L5 | `shell-adapter` | `core/remote/archive.rs` (`MeterState`, `Overrun`), `shell/remote/archive.rs` (`StreamMeter`, `Metered`, `drain_entry`) | Shell/adapter DoS defense: one `Entries::next` call admits `<= MAX_ARCHIVE_HEADER_BYTES` (allowing one probe byte past the limit so `record` latches overrun without failing exact-boundary EOF) via a shared-reader meter, and each entry body is drained before the next call to bound `tar` extension reads; the archive budget includes bytes synthesized by `tar`'s sparse reader. |
| **I-06** | L1 | `shell-adapter` | `core/remote/mod.rs` (`RequestAuth::resolve`, `provider_spec`), `api_error` | Shell/adapter boundary: only the active provider's API origin (checked internally by `RequestAuth::resolve` via `is_api_url(provider, url)` against `provider_spec(provider).api_base_url`) triggers token lookup or receives tokens (lookup closures return `Option<Zeroizing<String>>`); `Authorization`, `X-Github-Api-Version` (GitHub only), and `authenticated: bool` passed to `api_error` derive from one origin-bound `RequestAuth`, showing `provider_spec(provider).token_env_vars` hints only when absent. |
| **I-07** | L1, L2 | `boundary`, `type` | `Subpath` (`path.rs`), `Walk` (`walk.rs`), `archive.rs` | `Subpath` guarantees a non-empty, slash-separated relative path without leading `/`, trailing `/`, `\`, Windows drive prefixes (`#[cfg(windows)]`), NUL, ASCII control characters, or empty/`.`/`..` segments (normalizing `\` to `/` and collapsing empty and `.` segments at construction). Local and remote pipelines re-root `AdmittedDir::root()`, exclusions, and `max_path_depth` at `Subpath`, failing fast if `Subpath` is missing or not a directory while allowing empty digests when all entries inside are filtered out. |

### 3.2 Non-Reducible Domain & Pipeline Contracts

- **Input & Exclusions:** `--ref` rejected for local sources; scalar flags (`--output`, `--ref`, `--format`) defer validation to `finish` (last wins; empty `--output`/`-o` rejected); unknown `-`-prefixed tokens fail regardless of UTF-8 validity. `-x`/`--exclude` accumulates in order and compiles once via `ExcludePatterns::new` (case-sensitive `.gitignore` relative to root, after `.*`/`NOISE`; unescaped trailing whitespace trimmed; leading UTF-8 BOMs stripped; blanks, `#` comments, bare `!`/`/` are identity rules; invalid globs and POSIX named classes fail with `DomainError::Usage`; `\` matches `U+FFFD`; `!` cannot re-include under an excluded ancestor dir). URL grammar: [README Sources](README.md#sources).
- **Classification, Evaluation Order & Accounting:** Both pipelines run `[Physical/Stream Bounds] -> [Early Exclusion] -> [Candidate Observation] -> [Depth Check] -> [Prefix-Free Assembly (I-01)]`:
  - *Local walk:* Prunes (`.gitignore`, default/user `--exclude`) before directory listing (`> max_dir_entries`, hidden/ignored included → `InvalidMetadata`). Empty or all-ignored dirs past `max_path_depth` do not abort; `max_path_depth` (`> max_path_depth` → `InvalidMetadata`) is checked at non-ignored candidate files.
  - *Tar stream:* Header reads (`MAX_ARCHIVE_HEADER_BYTES`, including GNU `L`/`K`, PAX `x`, padding, sparse blocks) and decompressed bytes (`MAX_ARCHIVE_BYTES`, including sparse holes per `I-05`) fail with `InvalidMetadata` even for dropped entries. Without `--path`, non-regular entries drop silently before decoding/normalization; regular entries use `classify_regular_entry` (`Option<Candidate>`). With `--path`, `Regular`/`Directory`/`Symlink` use `classify_scoped_entry` (`ScopedEntryKind`), checking NUL/`..` traversal before matching `subpath`. Embedded NUL, `..` root segments, or `..` escaping archive root fail (`InvalidMetadata`); otherwise leading `.` and first root segment strip and `..` cancels via free-group reduction.
  - *Path classification & accounting:* Directory segments run structural (`I-03`) and exclusion checks. Leaf segments run `I-03`, exclusion, and ASCII case-insensitive `SENSITIVE_PREFIXES`/`SENSITIVE_EXTENSIONS` (incl. `.env*`, independent of UTF-8 validity), returning `Ignored` (no slot, uncounted, unread); non-ignored candidates past `max_path_depth` fail (`InvalidMetadata`). Non-UTF-8 or `> MAX_PATH_BYTES` paths yield `Candidate::Unstorable` (`unstorable_skipped`, outside `max_file_count`/`entries`; `I-02`, `I-03`). Storable entries take one slot (`max_file_count` overflow aborts without partial output); duplicate `NormalizedPath` fails (`InvalidMetadata`, `I-02`). Lazy bounded read (`max_file_size`) runs iff `Candidate::Valid` and declared size `<= max_file_size`; `Included` iff NUL-free valid UTF-8 `<= max_file_size`, else `Skipped = skipped entries + Unstorable`.
- **Storage, Ordering & Diagnostics:** `Selector::push_file` rejects before storing if `stored_bytes` would exceed `limits.max_output_size`; `Selector::finish` sorts by `cmp_path`. Error-path diagnostics ([README Limits](README.md#limits)): `MAX_OUTPUT_SIZE` lists `OVERFLOW_LARGEST_FILES` (path+content desc, then `cmp_path`); `MAX_FILE_COUNT` lists `OVERFLOW_LARGEST_DIRS` (count desc, then `cmp_path`), before sanitization.
- **Rendering & Delivery:** Single-pass escaping (`I-04`): `text` escapes `\`, `\r`, `\n` and maps controls (`0x00`–`0x08`, `0x0B`, `0x0C`, `0x0E`–`0x1F`, `0x7F`) → `\u{FFFD}` in headers/paths (file bodies verbatim, ANSI preserved); `xml` element content escapes `&`, `<`, `>` and maps disallowed XML 1.0 chars (C0 controls, `U+FFFE`/`U+FFFF`) → `\u{FFFD}` (`"`, `'`, whitespace verbatim); XML attributes escape `&`, `<`, `"`, encode `\t`/`\n`/`\r` as `&#9;`/`&#10;`/`&#13;`, and map disallowed chars → `\u{FFFD}` (`'`, `>` verbatim); XML tree labels escape `&`, `<`, `>`, `\n` (`&#10;`), `\r` (`&#13;`); stderr diagnostics and `Wrote <PATH>` map `\t`/`\r`/`\n` → `' '` and other controls → `\u{FFFD}`. One-pass tree (`render.rs`) relies on non-empty, slash-free-trailing `NormalizedPath` (local root: `root`). `output::resolve` rejects directory-suffixed paths (`out/`, `out/.`) and directory destinations (`DomainError::Usage`) upfront, resolves canonical destination (`ResolvedFile`), and excludes it from traversal. For file targets, `output::deliver_file` streams `render::collection_with` through a `BufWriter<File>` into a temporary file (`.codefeed.{nanos}.{counter}.tmp`, flush, `sync_all`, rename, cleanup on error; Unix preserves mode and warns on parent sync error; [README Output](README.md#output)). For stdout, `render::collection` buffers in a bounded `Vec<u8>` before `output::deliver_stdout`.
- **Local Traversal Pipeline:** (1) `Walk` (`walk.rs`) traverses depth-first in file-name order without following symlinks beneath root (symlinked root followed once; non-regular/non-dir dropped); excluded dirs prune before reading `.gitignore` (in-tree only, read once per dir; symlink, non-regular/non-dir, `> MAX_FILE_SIZE`, invalid UTF-8, invalid globs, or POSIX classes like `[[:digit:]]` fail with `DomainError::InvalidMetadata`; OS read errors fail with `IngestError::Io`; `.gitignore` dir adds no rules). (2) `local::collect` reads each yielded candidate sequentially (reusing one `READ_CHUNK_BYTES` buffer) with metadata and bounded body reads (`limits.max_file_size + 1`), skipping declared sizes `> limits.max_file_size` and stopping at the first NUL byte (I/O errors past that NUL are unobserved); `NotFound`, `PermissionDenied`, and Windows errors 32/33 skip the file; other I/O errors abort in walk order. (3) Each entry settles immediately in walk order via `Selector::admit_unstorable` / `Selector::admit` → `PendingFile::observe_nul_free` / `observe`.
- **Network & Archive Mechanics:** Streams GitHub `/repos/{owner}/{repo}/tarball/{ref}`, GitLab `/projects/{namespace}%2F{repo}/repository/archive.tar.gz?sha={ref}&path={subpath}` (omitting absent params), and Codeberg `/repos/{owner}/{repo}/archive/{ref}.tar.gz` (omitted `ref` via `GET /repos/{owner}/{repo}` `default_branch`, `REMOTE_METADATA_BODY_BYTES`, `parse_default_branch`) through gzip/tar without disk spooling (`L3`, `L4`). **Complete-Stream Integrity (S5):** concatenated gzip members form one tar stream; `shell/remote/archive.rs::collect` drains remaining members after tar termination within `MAX_ARCHIVE_BYTES` before `Selector::finish` (stream/gzip/tar errors → `IngestError::Archive`; post-tar bytes charge `MAX_ARCHIVE_BYTES`, not `MAX_ARCHIVE_HEADER_BYTES`). Revision SHA comes from the first `ARCHIVE_PAX_GLOBAL_BYTES` of the PAX header, else requested ref. `shell/remote/client.rs` forwards headers to `RateLimitHeaders::from_response` (`src/core/remote/retry.rs`). 2xx `Content-Type: text/html` aborts with `IngestError::Http` before streaming. TLS uses bundled Mozilla roots (`rustls-webpki-roots`), rejecting OS/proxy CAs; blank token env vars are ignored; tokens, env buffers, and error bodies (`REMOTE_ERROR_BODY_BYTES`) zeroize on drop. Retries (`MAX_ATTEMPTS`, `RETRY_INITIAL_DELAY_MS`..`MAX_RETRY_DELAY_MS`, timeouts `REMOTE_TIMEOUT_SECS`/`MAX_ARCHIVE_SECS`) cover transport errors/timeouts, 429, 5xx, and 403 with `Retry-After` or zero quota. **Monotonic Saturating Server-Wait (S6):** hints (decimal seconds, HTTP-date, or `x-ratelimit-reset`/`ratelimit-reset` epoch seconds via `saturating_sub(now)`) map monotonically to `Duration` (overflowing digits saturate to `u64::MAX`), precedence `valid Retry-After > reset (remaining == 0) > local backoff`; wait `> MAX_RETRY_DELAY_MS` aborts immediately.

## 4. Limits and Tunables

[`src/core/policy.rs`](src/core/policy.rs) is the single source of truth for shared domain policy limits and sensitive exclusion lists (`SENSITIVE_PREFIXES`, `SENSITIVE_EXTENSIONS`). Single-owner constants live beside their owners: `NOISE` in `src/core/policy.rs`, `OVERFLOW_LARGEST_FILES`/`OVERFLOW_LARGEST_DIRS` in `src/core/selector.rs`, `ASCII_BYTES_PER_TOKEN` in `src/core/render.rs`, `ARCHIVE_PAX_GLOBAL_BYTES` in `src/core/remote/archive.rs`, `MAX_ATTEMPTS`/`RETRY_INITIAL_DELAY_MS`/`MAX_RETRY_DELAY_MS` in `src/core/remote/retry.rs`, and the unified HTTP provider spec table (`label`, `token_env_vars`, `api_base_url`, `api_headers`) plus `REMOTE_ERROR_BODY_BYTES`/`REMOTE_METADATA_BODY_BYTES` in `src/core/remote/mod.rs`. Shell-local tuning constants live beside their users (`READ_CHUNK_BYTES` in `src/shell/local/mod.rs`, `ARCHIVE_BUFFER_BYTES` in `src/shell/remote/archive.rs`, `REMOTE_TIMEOUT_SECS`/`MAX_ARCHIVE_SECS` in `src/shell/remote/client.rs`). Domain-policy limit relations are verified by compile-time assertions at their owners (`policy.rs`, `selector.rs`, `render.rs`, `remote/archive.rs`, `remote/retry.rs`); shell tuning-constant relations are asserted at their homes (e.g. `REMOTE_TIMEOUT_SECS <= MAX_ARCHIVE_SECS` in `src/shell/remote/client.rs`) ([coding convention § 3.3](docs/coding_convention.md#33-type-invariants)); user-facing outcomes at each limit are in [`README.md`](README.md#limits).

## 5. Functional Core and Imperative Shell

Purity rules and one-way Shell-to-Core dependency: [coding convention § 3](docs/coding_convention.md#3-architecture-functional-core-imperative-shell).

### Core (`src/core/`)

- `cli.rs`: CLI argument parsing, help, and version text.
- `config.rs`: `RunConfig`, `OutputTarget`, `DigestFormat`, and `IngestReport`.
- `error.rs`: Pure `DomainError`, `ErrorDetail`, `LimitExceededError`, and `sanitize_single_line`.
- `remote/`: Provider HTTP spec table, download plan (`FetchPlan`, `PendingCodebergUrl`), `is_html_content_type`, and origin-bound request auth policy (`RequestAuth::resolve`) (`mod.rs`), tar entry path normalization, PAX revision parsing, `ScopedEntryKind`, `classify_regular_entry`, `classify_scoped_entry`, and archive byte-budget state (`MeterState`, `Overrun`) (`archive.rs`), `parse_default_branch` (`metadata.rs`), retry policy, rate-limit header parsing, and `RemoteApiError` (`retry.rs`).
- `path.rs`: `Subpath` (`I-07`), `NormalizedPath`, non-generic `Candidate`, `AdmittedDir`, and segment classification (lexical output path splitting lives in `shell/output.rs`).
- `policy.rs`: `Limits`, shared limit constants, sensitive filename exclusions, user exclude patterns (`NOISE`), `.gitignore` compilation (returning sanitized `ErrorDetail`), and layered `.gitignore` matching (`compile_gitignore`, `is_ignored_by_layers`; the shell walk uses `ignore::gitignore::Gitignore` directly).
- `render.rs`: Text/XML formatting, escaping, tree rendering, `BoundedSink` output budget, `RenderError`, streaming `TokenCounter`, and `collection_with`/`collection`.
- `selector.rs`: Candidate settlement (`Selector`, `PendingFile`), budget accounting, and encapsulated `Collection`.
- `source.rs`: `Source`, `RemoteSource`, `RemoteHost`, `RemoteProvider` (host identity only), `UrlSegment`, `GitlabNamespace`, `GitRef`, and remote URL parsing.

### Shell (`src/shell/`)

- `mod.rs`: Shell module facade and `ingest` pipeline orchestration.
- `io.rs`: Shared leaf I/O helpers (`read_capped`, `write_stderr_line`).
- `cli.rs`: CLI orchestration, stream selection, stdout/stderr reporting, and exit codes.
- `error.rs`: Shell `IngestError` wrapping `Domain(DomainError)`, `Io(IoError)`, `Http(ErrorDetail)`, `Archive(ErrorDetail)`, and `Api(Box<RemoteApiError>)`.
- `local/`: Local walk (`walk.rs`), `.gitignore` loading, and sequential bounded reads (`mod.rs`).
- `remote/`: Collection orchestration in `mod.rs`; HTTP configuration, credentials, request execution, retries, and response errors in `client.rs`; metered tarball ingestion (`StreamMeter`, `Metered`, `drain_entry`) and entry admission in `archive.rs`.
- `output.rs`: Destination resolution, streaming atomic file writes (`deliver_file`), and stdout delivery (`deliver_stdout`).
- `testing/`: Test helpers in `mod.rs` and shared `TempDirGuard` in `temp_dir.rs`.

### Public API (`src/lib.rs`)

Exports: `ingest`, `RunConfig`, `Limits`, `ExcludePatterns`, `Source`, `RemoteSource`, `RemoteHost`, `GitRef`, `Subpath`, `UrlSegment`, `GitlabNamespace`, `OutputTarget`, `DigestFormat`, `IngestReport`, `DomainError`, `ErrorDetail`, `IngestError`, `IoError`, `LimitExceededError`, `RemoteApiError`, and hidden `cli::run_cli`. All other items are `pub(crate)`.
