# Domain Context -- codefeed

Defines domain terms, invariants, and functional-core / imperative-shell boundaries. Threat model and non-goals: [`SECURITY.md`](SECURITY.md); policy constants and exclusion lists: [`src/core/policy/mod.rs`](src/core/policy/mod.rs).

## 1. Purpose

Converts a local directory or public GitHub repository into a single text digest for LLMs. Collection and rendering must finish before delivery. File replacement is atomic; stdout delivery follows the [README contract](README.md#output).

## 2. Glossary

### Inputs and Configuration

- `Source`: `Local(PathBuf)` or `Github { owner, repo, reference }` (`#[non_exhaustive]`). Parsed via `Source::parse_os` / `FromStr`.
- `GithubOwner` and `GithubName`: Distinct validated types for the GitHub owner and repository name, respectively (`Deref<Target = str>`). Constructors live in [`source.rs`](src/core/source.rs); length limits live in [`src/core/policy/mod.rs`](src/core/policy/mod.rs).
- `GitRef`: Validated, trimmed revision rejecting `.` and `..` (`Deref<Target = str>`).
- `OutputTarget`: `File(PathBuf)` or `Stdout`.
- `ResolvedOutput`: Filesystem-resolved target (`shell`-private, from `resolve_output_target`).
- `DigestFormat`: `Text` or `Xml`.
- `ExcludePatterns`: Validated user patterns in `.gitignore` syntax, relative to source root, case-sensitive. Each pattern yields one rule. `\` matches as U+FFFD on all platforms. Validated sets can be combined in rule order with `ExcludePatterns::try_combine`.
- `RunConfig`: Aggregate of `source`, `output`, `format`, and `exclude`.

### Candidate Collection

- `Candidate<B = ()>`: `Valid(NormalizedPath, B)` or `Unstorable(UnstorablePath)` (`()` at classification, `PathBuf` for local walk results, `Receiver<WorkerReply>` in local pipeline slots). Ignored entries are `None` at classification and discarded before selection.
- `UnstorablePath`: Classification-owned value retaining complete normalized raw-byte identity, used to derive its bounded directory accounting key (I-05).
- `NormalizedPath`: Non-empty, slash-separated UTF-8 relative path without empty or `.` segments, within `MAX_PATH_BYTES` (I-10).
- `Selector`: Linear state managing `FileStorage` and `seen_paths` (`HashSet<Vec<u8>>`, unified raw-byte identity set). Admission checks the candidate budget from the set length, derives per-directory tallies on overflow, and checks path uniqueness. `finish` derives the skipped tally as set length minus stored file count.
- `PendingFile`: A storable path that passed `Selector::admit_file`. Owns the selector until `settle` records the body outcome.
- `CollectionResult`: `label`, optional `revision`, `files: SortedFiles`, and `skipped` (`selector.rs`).

### Storage

- `FileStorage`: Private arena in `selector.rs` (`path_arena` and `content_arena` indexed by `spans` vector). Read via `SortedFiles::iter` yielding `FileRecord`.
- `FileRecord<'a>`: Borrowed `path` and `content` view.
- `SortedFiles`: Sorted by `cmp_path` where no stored path is a directory prefix of another (I-01). Uniqueness enforced upstream at selector admission.

### Rendering and Results

- `BoundedBuffer`: In-memory writer aborting when output exceeds `MAX_OUTPUT_SIZE`.
- `RenderedDigest`: Struct of `bytes` and `estimated_tokens` without delivery target knowledge.
- `IngestReport`: `output` (from `RunConfig`), `included_files`, `skipped_files`, `estimated_tokens` (`#[non_exhaustive]`).

### Errors

- `ErrorDetail`: Sanitized error text constructed exclusively via `ErrorDetail::new` (`Deref<Target = str>`).
- `DomainError`: Core failures (`Usage`, `InvalidSource`, `UnsupportedSource`, `InvalidMetadata` carrying `ErrorDetail`; `CandidateLimitExceeded(LimitExceededError)`; `OutputTooLarge(LimitExceededError)`).
- `IngestError`: Shell error wrapping `DomainError`, `Io`, `Http(ErrorDetail)`, and `Api(GithubApiError)`.

## 3. Invariants

### 3.0 Overarching Laws

All domain invariants derive from five overarching laws (extending [AGENTS.md § 1.3](AGENTS.md) SSOT and [coding convention § 3](docs/coding_convention.md#3-architecture-functional-core-imperative-shell)):

- **L1 (Boundary Construction & Algebraic Closure):** Untrusted inputs, tainted text, paths, and credentials pass once through a single encapsulated constructor or boundary resolver; invalid combinations are unrepresentable via sum types and typestates.
- **L2 (Lossless Raw-Byte Identity):** OS-path CLI boundaries (`<SOURCE>`, `--output=<PATH>`) preserve native `OsStr` encodings; repository path identity, deduplication, and diagnostic tie-break sorting operate on normalized raw bytes—never lossy UTF-8 or truncated accounting prefixes.
- **L3 (Pre-Charge & Bounded Metering):** Resource slots, depths, allocations, and stream budgets are checked and charged *before* reading, expanding, or allocating; worker pools and channels remain bounded.
- **L4 (Concurrent I/O, Deterministic Serial Settlement):** Shell workers/streams perform bounded reads without mutating output; Core admits and settles slots serially (`Selector`), sorts deterministically (`SortedFiles::new`), buffers (`BoundedBuffer`), and delivers atomically only on success.
- **L5 (Runtime Delegation for Cross-Entry & Opaque-Crate Bounds):** Cross-entry relations (uniqueness, prefix-freedom, cumulative budget) and opaque external-crate reads (`tar`) that per-entry types cannot express are enforced by stateful runtime accumulators and shared meters.

### 3.1 Invariant Registry

| ID | Law | Mechanism | Owner | Irreducible Contract |
| :--- | :--- | :--- | :--- | :--- |
| **I-01** | L4, L5 | `runtime` | `SortedFiles::new` | No stored path is a directory prefix of another; enforced on adjacent pairs after `cmp_path` sorting. |
| **I-02** | L1 | `boundary` | `admit_dir`, `classify_leaf` | No classified path or unstorable prefix has a first segment starting with `.` (hidden dirs/files dropped, empty/`.` stripped); root entries key as `"./"`. |
| **I-03** | L3, L5 | `runtime` | `shell/github/archive.rs` | One `Entries::next` call reads `<= ARCHIVE_MAX_HEADER_BYTES` via a shared-reader meter; each entry body is drained before the next call so `tar` extension reads are bounded. |
| **I-04** | L1 | `type` | `ErrorDetail::new` | Sole sanitizing constructor for untrusted error/path diagnostics; `Display` does not re-sanitize; shell effects (`io::Error`, `GithubApiError`, warnings, `Wrote <PATH>`) also sanitize through it. |
| **I-05** | L1, L3 | `boundary` | `budget_dir_from_bytes` | Candidate budget keys are `<= MAX_PATH_BYTES` ending on a UTF-8 char boundary, constructed from the first segment (or `"./"`) at `path.rs` (bounds key map to `candidates × MAX_PATH_BYTES`). |
| **I-06** | L1 | `type` | `Auth`, `api_error` | `api_error` is the sole constructor of token hints and requires `Auth`; requests bearing a token (including redirect targets) never receive hints. |
| **I-07** | L1 | `boundary` | `is_github_api_url`, `RequestPolicy` | Only GitHub API origins receive tokens; `Authorization`, `X-Github-Api-Version`, and error `Auth` derive from a single `RequestPolicy` (private to `client.rs`). |
| **I-08** | SSOT | `boundary` | `TOKEN_ENV_VARS` | Token env var names exist solely in `TOKEN_ENV_VARS` (`src/core/policy/mod.rs`), read by both lookup order and token hints. |
| **I-09** | L2, L5 | `runtime` | `Selector` admission | No two candidates share a path: both storable and unstorable paths share a single exact raw-byte `seen_paths` set distinct from accounting prefixes. |
| **I-10** | L1 | `type` | `NormalizedPath`, `classify_leaf` | `Valid` paths are `<= MAX_PATH_BYTES`; `NormalizedPath` is private and `classify_leaf` is its sole non-test constructor returning `Unstorable` on overflow. |
| **I-11** | L1 | `type` | `Candidate<B>` | Unstorable paths carry no body; storable paths carry `B` (`PathBuf` for local walks, `Receiver<WorkerReply>` for local pipeline slots). |
| **I-12** | L3, L5 | `runtime` | `StreamMeter`, `drain_entry` | Archive budget includes bytes synthesized by `tar`'s sparse reader; logical size is checked against remaining budget before draining untouched sparse entries, then only synthesized bytes are added. |

### 3.2 Non-Reducible Domain & Pipeline Contracts

- **Input & Exclusions:** `--ref` is rejected for local sources; `-x`/`--exclude` patterns accumulate in argument order and compile once via `ExcludePatterns::new` (case-sensitive `.gitignore` syntax relative to source root; trailing unescaped whitespace trimmed; blank lines, comments, bare `!`, unclosed `[`, invalid globs, and POSIX named character classes fail with `DomainError::Usage`; `\` matches `U+FFFD` on all platforms; `!` re-includes only paths excluded by other user patterns and never under an excluded ancestor directory). GitHub URL grammar: [README Sources](README.md#sources).
- **Classification, Evaluation Order & Accounting:** Both pipelines follow `[Physical/Stream Bounds] -> [Early Exclusion] -> [Structural/Depth Check] -> [Candidate Observation] -> [Prefix-Free Assembly (I-01)]`:
  - *Local walk:* Pruning (hidden, `.gitignore`, `--exclude`) runs before depth checks (`> MAX_PATH_DEPTH` -> `InvalidMetadata`) and directory listing (`> MAX_DIR_ENTRIES`, hidden/ignored included -> `InvalidMetadata`).
  - *Tar stream:* Header reads (`ARCHIVE_MAX_HEADER_BYTES`, including GNU `L`/`K`, PAX `x`, padding, sparse blocks) and decompressed stream bytes (`ARCHIVE_MAX_DECOMPRESSED_BYTES`, including reconstructed sparse holes per `I-12`) fail with `InvalidMetadata` even for entries that would be dropped. Non-regular entries drop silently before path normalization; paths with embedded NUL, `..`, or `.` root segments fail (`InvalidMetadata`), otherwise the first segment is stripped.
  - *Path classification & accounting:* Directory segments run hidden and `--exclude` checks before `MAX_PATH_DEPTH`. Leaf segments run hidden, `--exclude`, `NOISE` lockfiles, and ASCII case-insensitive `SENSITIVE_PREFIXES`/`SENSITIVE_EXTENSIONS` (evaluated on ASCII bytes regardless of UTF-8 validity), returning `Ignored` (`Slot = No`, omitted from skipped counts, never read). Non-UTF-8 or `> MAX_PATH_BYTES` paths become `UnstorablePath` candidates retaining lossless raw-byte identity (`L2`, `I-05`, `I-09`, `I-10`, `I-11`). Every non-ignored entry consumes one candidate slot (`MAX_FILE_COUNT` overflow aborts without partial output); duplicate normalized raw-byte paths fail (`InvalidMetadata`, `I-09`). Lazy bounded body read (`MAX_FILE_SIZE`) runs iff path is valid UTF-8 `<= MAX_PATH_BYTES` and declared size `<= MAX_FILE_SIZE`; `Included` iff non-binary (no NUL) valid UTF-8 `<= MAX_FILE_SIZE`, else counted skipped (`Skipped = Candidates - Included`).
- **Storage, Ordering & Diagnostics:** `FileStorage::push` rejects before allocation if raw arena bytes exceed `MAX_OUTPUT_SIZE`. `SortedFiles::new` sorts component-wise (`cmp_path`). Arena `u32` bounds (`MAX_OUTPUT_SIZE + MAX_FILE_SIZE + MAX_PATH_BYTES <= u32::MAX`) are verified by `const` assertions in `policy/mod.rs`. Overflow diagnostics generate only on error paths ([README Limits](README.md#limits)): `MAX_OUTPUT_SIZE` lists `OVERFLOW_LARGEST_FILES` (size desc, then path); `MAX_FILE_COUNT` lists `OVERFLOW_LARGEST_DIRECTORIES` (count desc, then name), sorted on raw names before `ErrorDetail` sanitization.
- **Rendering & Delivery:** Single-pass contextual escaping per `I-04`: `text` escapes `\`, `\r`, `\n` and maps controls (`0x00`–`0x08`, `0x0B`, `0x0C`, `0x0E`–`0x1F`, `0x7F`) to `\u{FFFD}` in headers/paths while emitting file bodies verbatim (ANSI preserved); `xml` escapes `&`, `<`, `>`, `"`, `'`, encodes attribute whitespace (`\t`, `\n`, `\r`) as `&#9;`, `&#10;`, `&#13;`, and maps disallowed XML 1.0 chars (C0 controls, `U+FFFE`/`U+FFFF`) to `\u{FFFD}`; tree labels follow the active format; single-line stderr diagnostics and stdout `Wrote <PATH>` map `\t`, `\r`, `\n` to `' '` and other controls to `\u{FFFD}`. One-pass tree (`render.rs`) relies on `NormalizedPath` non-empty segments without trailing `/`; local root uses `root`. `resolve_output_target` rejects directory-suffixed output paths (`out/`, `out/.`) before resolution, resolves the canonical destination upfront, and excludes it from traversal; `CollectionResult::render` buffers in `BoundedBuffer` and `deliver` writes atomically (`.codefeed.{nanos}.{counter}.tmp`, flush, rename, cleanup on error; Unix preserves permissions and warns without failing on parent dir sync error; [README Output](README.md#output)).
- **Local Traversal Pipeline:** (1) `Walk` (`walk.rs`) traverses depth-first in file-name order without following symlinks beneath root (symlinked source root is followed once; non-regular/non-dir entries are dropped), yielding paths only for storable candidates; excluded dirs are pruned before reading `.gitignore` (in-tree only, read once per dir; symlink, non-regular/non-dir, `> MAX_FILE_SIZE`, unreadable, invalid UTF-8, or POSIX named character class like `[[:digit:]]` fails with `IngestError::Io`; a `.gitignore` directory adds no rules; other invalid globs are skipped). (2) Up to `MAX_LOCAL_WORKERS` workers inspect metadata and read bounded bodies (`MAX_FILE_SIZE + 1`) on `LOCAL_CHANNEL_CAPACITY` channels, capping in-memory bodies at `LOCAL_CHANNEL_CAPACITY + 2` (skipping reads when declared size `> MAX_FILE_SIZE`; `NotFound`, `PermissionDenied`, and Windows sharing 32 / locking 33 mark files unavailable/skipped; other I/O errors or unreadable dirs abort deterministically in walk order). (3) Main thread settles slots in walk order via `Selector::admit_unstorable` and `Selector::admit_file`/`PendingFile::settle`, signaling walker/workers and disconnecting the slot receiver on error.
- **Network & Archive Mechanics:** Streams `/repos/{owner}/{repo}/tarball/{ref}` through gzip/tar into candidate observation without disk spooling (`L3`, `L4`). By **Complete-Stream Integrity (S5)**, concatenated gzip members form one tar stream and remaining members are drained after tar termination to validate every trailer within `ARCHIVE_MAX_DECOMPRESSED_BYTES` before delivery (stream/gzip/tar failures abort with `IngestError::Http`; post-tar bytes charge `ARCHIVE_MAX_DECOMPRESSED_BYTES`, not `ARCHIVE_MAX_HEADER_BYTES`). Revision SHA extracts from the first `ARCHIVE_PAX_GLOBAL_BYTES` of the PAX header, falling back to the requested ref. `shell/github/archive.rs::collect` drains the metered multi-member decoder after tar termination before `Selector::finish`; `shell/github/client.rs::read_rate_limit_headers` forwards raw header bytes to `RateLimitHeaders::parse` in `src/core/github.rs`. TLS enforces bundled Mozilla root certificates (`rustls-webpki-roots`), rejecting OS/proxy CAs; empty/whitespace-only token env values are ignored; tokens, env buffers, and error bodies (`GITHUB_ERROR_BODY_BYTES`) are zeroized on drop. Retries (up to `MAX_ATTEMPTS`, `RETRY_INITIAL_DELAY_MS`..`RETRY_MAX_DELAY_MS`, timeouts `GITHUB_TIMEOUT_SECS` / `ARCHIVE_MAX_SECS`) cover transport timeouts/errors, HTTP 429, HTTP 5xx, and HTTP 403 with `Retry-After` or zero quota. By **Monotonic Saturating Server-Wait (S6)**, server wait hints (decimal seconds or HTTP-date, or `x-ratelimit-reset` Unix epoch seconds resolved via `saturating_sub(now)`) map monotonically to `Duration` (overflowing all-digit integers saturate to `u64::MAX`), with precedence `valid Retry-After > x-ratelimit-reset (when x-ratelimit-remaining == 0) > local backoff`, and any server wait `> RETRY_MAX_DELAY_MS` aborts immediately.

## 4. Limits and Tunables

[`src/core/policy/mod.rs`](src/core/policy/mod.rs) is the single source of truth for all numerical limits, exclusion lists (`NOISE`, `SENSITIVE_PREFIXES`, `SENSITIVE_EXTENSIONS`), and `TOKEN_ENV_VARS`. Limit relations are verified by compile-time assertions in `policy/mod.rs` and `github.rs` ([coding convention § 3.3](docs/coding_convention.md#33-type-invariants)); user-facing outcomes at each limit are in [`README.md`](README.md#limits).

## 5. Functional Core and Imperative Shell

Purity rules and one-way Shell-to-Core dependency: [coding convention § 3](docs/coding_convention.md#3-architecture-functional-core-imperative-shell).

### Core (`src/core/`)

- `cli.rs`: CLI argument parsing, help, and version text.
- `path.rs`: Path types, classification, and tar entry path normalization.
- `policy/`: Limits, exclusions, user exclude patterns, `.gitignore` compilation, `TOKEN_ENV_VARS`.
- `source.rs`: `Source`, `GithubOwner`, `GithubName`, `GitRef`, GitHub URL parsing, configuration (`RunConfig`, `OutputTarget`, `DigestFormat`), and `IngestReport`.
- `selector.rs`: Candidate settlement, budget accounting, `CollectionResult`, `SortedFiles`, and private arena storage (`FileStorage`).
- `error.rs`: Domain errors and `ErrorDetail`.
- `github.rs`: API/tarball URL helpers, PAX revision parsing, retry policy, API error types.
- `render.rs`: Text/XML formatting, escaping, tree rendering, output budget, and token estimation.

### Shell (`src/shell/`)

- `mod.rs`: `ingest` pipeline, `IngestError`, and I/O error sanitization.
- `cli.rs`: CLI orchestration, stream selection, exit codes.
- `local/`: Local walk (`walk.rs`), `.gitignore` loading, and ordered producer/worker pipeline (`mod.rs`).
- `github/`: Collection orchestration in `mod.rs`; HTTP configuration, credentials, request execution, retries, and response errors in `client.rs`; metered tarball ingestion in `archive.rs`.
- `output.rs`: Destination resolution, atomic file writes, and delivery.
- `testing.rs`, `testing/temp_dir.rs`: Test helpers and shared `TempDirGuard`.

### Public API (`src/lib.rs`)

Exports: `ingest`, `RunConfig`, `ExcludePatterns`, `Source`, `GitRef`, `GithubName`, `GithubOwner`, `OutputTarget`, `DigestFormat`, `IngestReport`, `IngestError`, `DomainError`, `ErrorDetail`, `LimitExceededError`, `GithubApiError`, and hidden `cli::run_cli`. All other items are `pub(crate)`.
