# Changelog

All notable changes are listed here.

Format: [Keep a Changelog](https://keepachangelog.com/en/1.0.0/). Versioning: [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Scope: `### Library consumers and CLI users` lists observable behavior. `### Contributors` lists contract changes (`pub` and `pub(crate)`), invariant (`I-xx`) changes, and contributor workflow changes only.

---

## [Unreleased]

### Library consumers and CLI users

#### Fixed

- **Case-insensitive `--path` canonicalization**: Canonicalizes validated local `--path` directories on Windows and macOS before output self-exclusion and ancestor `.gitignore` evaluation (`src/shell/local/walk.rs`).
- **Remote HTTP timeouts and HTTPS redirect enforcement**: Bounds `send_request` (`REMOTE_TIMEOUT_SECS`) and `global` (`MAX_ARCHIVE_SECS`) timeouts on the `ureq` agent, and enforces `https_only(true)` on `https://` requests so 3xx redirects cannot downgrade to `http://` (`src/shell/remote/client.rs`, `src/shell/remote/mod.rs`).
- **Local `EINTR` read retry**: Retries `io::ErrorKind::Interrupted` when reading local file bodies instead of aborting (`src/shell/local/mod.rs`).

### Contributors

- **Core `NulFreeBuf` value transition & dead export cleanup**: Switched `NulFreeBuf::push_checked` to consume `self` by value (`mut self -> Option<Self>`), replaced `NulFreeBuf::with_capacity` with `NulFreeBuf::new`, narrowed `PendingFile::observe_nul_free` to take `&NulFreeBuf`, and removed the redundant `check_render_budget` facade export (`src/core/selector.rs`, `src/core/render.rs`, `src/core/mod.rs`, `src/shell/mod.rs`, `src/shell/local/mod.rs`).
- **Compile-time assertion & contributor docs parity**: Added `const _: () = assert!(ASCII_BYTES_PER_TOKEN > 0);` (`src/core/render.rs`), fixed `crate::shell::testing::TempDirGuard` in `docs/coding_convention.md`, and added `cargo kani` to `.github/PULL_REQUEST_TEMPLATE.md`.

---

## [0.12.0]

### Library consumers and CLI users

#### Breaking

- **`GithubApiError` renamed to `RemoteApiError`**: Replaced with `RemoteApiError` (`src/lib.rs`) and `IngestError::Api(Box<RemoteApiError>)` (`src/shell/error.rs`); `IngestError::Http` and `IngestError::Api` use provider-neutral prefixes (`remote request failed` / `remote API error`).
- **`GithubOwner`/`GithubName` replaced by `UrlSegment`; `Source` consolidated**: Merged owner/name newtypes into `UrlSegment` (`UrlSegment::repo_owner`, `UrlSegment::repo_name`) and consolidated provider variants under `Source::Remote(RemoteSource)` (`RemoteSource { host: RemoteHost, repo: UrlSegment, reference: Option<GitRef> }`; `RemoteHost::{Github(UrlSegment), Gitlab(GitlabNamespace), Codeberg(UrlSegment)}`) (`src/core/source.rs`, `src/lib.rs`). Removes the compile-time owner/repo swap guard (`compile_fail` example).
- **`RunConfig::subpath` added**: Added `pub subpath: Option<Subpath>` (initialized to `None` by `RunConfig::new`, `src/core/config.rs`).
- **`RunConfig::new` drops `format`**: Signature is now `RunConfig::new(source, output)`, defaulting to `DigestFormat::Text` (`src/core/config.rs`); use struct-update syntax for other formats.
- **`IngestReport.output` removed**: Report now holds only `included_files`, `skipped_files`, and `estimated_tokens` (`src/core/config.rs`, `src/shell/mod.rs`); CLI summary reads destination from `RunConfig` (`src/core/cli.rs`, `src/shell/cli.rs`).
- **Minimal XML escaping**: Element content escapes `&`, `<`, `>` (disallowed chars → `\u{FFFD}`); attributes additionally escape `"` and `\t`/`\n`/`\r` (`&#9;`/`&#10;`/`&#13;`); tree labels additionally escape `\n`/`\r`. Quotes stay literal in element content, `'`/`>` in attributes, and `\t` in tree labels (`src/core/render.rs`).
- **`IngestError` boundary realignment**: Wrapped `IngestError::Io` in `IoError` (re-exported from `src/lib.rs`, private `io::Error` enforcing I-04 sanitization at construction), added `IngestError::Archive(ErrorDetail)` (`invalid archive: ...`) for gzip/tar decoding errors, implemented `Error::source()` for `IngestError`, classified `.gitignore` policy/size/compile rejections as `DomainError::InvalidMetadata`, and classified directory output destinations as `DomainError::Usage` (`src/shell/error.rs`, `src/shell/local/walk.rs`, `src/shell/output.rs`, `src/shell/remote/archive.rs`).
- **`Source::with_reference` takes `Option<GitRef>`**: Accepts a pre-validated `Option<GitRef>` instead of `Option<impl Into<String>>`; `GitRef::new` runs at the call site (`src/core/source.rs`, `src/core/cli.rs`). Domain errors drop `--ref` (`reference cannot be empty`, `reference is only valid for remote sources`); empty `--ref` on a local source now reports `reference cannot be empty`.

#### Added

- **Codeberg (`codeberg.org`) support**: Parses `https://codeberg.org/<owner>/<repo>` (optional `.git`) via `Source::codeberg` / `RemoteHost::Codeberg` (`src/core/source.rs`, `src/lib.rs`), authenticates via `CODEBERG_TOKEN` only to `https://codeberg.org/api/v1` (`I-06`), resolves omitted `--ref` via `GET /api/v1/repos/{owner}/{repo}` `default_branch` (`parse_default_branch`, `REMOTE_METADATA_BODY_BYTES`), and fetches `/api/v1/repos/{owner}/{repo}/archive/{ref}.tar.gz`.
- **GitLab (`gitlab.com`) support**: Parses `https://gitlab.com/<namespace>/<repo>` (nested subgroups, optional `.git`; rejects `/-/` web paths), authenticates via `GITLAB_TOKEN` / `GL_TOKEN` only to `https://gitlab.com/api/v4` (`I-06`), parses unprefixed `RateLimit-Remaining` / `RateLimit-Reset` headers, and rejects `text/html` 2xx login redirects.
- **Root scoping (`-p` / `--path`)**: Added `Subpath` (`I-07`, `src/core/path.rs`, `src/lib.rs`) and `-p`/`--path <SUBPATH>` (`src/core/cli.rs`) for local (inherits ancestor `.gitignore`) and remote (re-roots tarballs, uses GitLab `path=`) sources; fails fast when missing or non-directory, and emits `Subpath: <path>` (Text) / `subpath="<path>"` (XML) (`src/core/render.rs`).

#### Fixed

- **Empty `--output`/`-o` rejected**: `--output=`/`-o=` and separate empty values fail with `--output cannot be empty` (`src/core/cli.rs`).
- **Singular/plural summary grammar**: `completion_message` outputs `1 file`/`1 token` instead of `1 files`/`1 tokens` (`src/core/cli.rs`).
- **Extended `--help`**: Lists short flags (`-o`, `-r`, `-p`, `-f`, `-x`, `-h`, `-V`), `--help`/`--version`, `--`, and notes `<SOURCE>` may appear anywhere (`src/core/cli.rs`).
- **PAX revision parsing**: `parse_pax_comment` scans length-prefixed `<len> <key>=<value>\n` records at the byte level (rejecting truncation and embedded-newline spoofing; unframed fallback for unframed inputs only) and validates UTF-8/hex only on `comment=` records, so non-UTF-8 sibling records no longer void a valid 40-/64-hex revision (`src/core/remote/archive.rs`).
- **API origin traversal & retry warning sanitization**: `is_api_url` rejects `..` and percent-encoded dot-segments before `?`/`#` (`src/core/remote/mod.rs`); `retry_warning` sanitizes `url` via `sanitize_single_line` (`I-04`, `src/core/remote/retry.rs`); `scripts/verify-kani.sh` forwards `"$@"` and safely quotes Windows paths on WSL re-exec.
- **ASCII-only Content-Type trimming**: `is_html_content_type` uses `trim_ascii()` (HTTP OWS) instead of `trim()`, avoiding misclassifying `\u{00A0}text/html` as HTML (`src/core/remote/mod.rs`).
- **ASCII-only rate-limit header trimming**: `parse_saturating_u64` and `RateLimitHeaders::parse` use `trim_ascii()` instead of Unicode `trim()`, avoiding accepting non-ASCII whitespace such as `\u{00A0}` (`src/core/remote/retry.rs`).
- **Windows drive prefixes rejected by `Subpath::new`**: On Windows, `Subpath::new` rejects any segment beginning with `Component::Prefix(_)` (e.g. `C:`, `C:foo`, `C:/Windows`, `a/C:`) at the core boundary (`src/core/path.rs`, `I-07`).
- **Duplicate path at capacity**: Duplicate `NormalizedPath` at `max_file_count` now returns `InvalidMetadata ("duplicate entry path")` instead of `CandidateLimitExceeded` (`src/core/selector.rs`).
- **Overflow diagnostics aligned**: `MAX_OUTPUT_SIZE` ranks by `path.len() + content.len()`; `MAX_FILE_COUNT` breaks directory ties with `cmp_path` instead of raw byte order (`src/core/selector.rs`).
- **Remote URL parsing**: `git@…` requires `:` (`git@host:path`) so paths like `git@notes` or `GIT@backup/repo` parse as `Source::Local`; trailing root-label host dots (e.g. `https://github.com./owner/repo`) are accepted (`src/core/source.rs`).
- **Size gate before NUL scan**: `PendingFile::observe` checks `max_file_size` before scanning for NUL bytes (`src/core/selector.rs`).
- **Output symlink consistency**: `output::resolve` and `output::write_atomic` now use `symlink_metadata` consistently (atomic replacement of leaf symlinks, including loops, without copying target permissions; Unix `canonicalize` skipped outside Windows/macOS); `write_atomic` reports `temp.path()` for all temp-file write/permission/sync errors (`src/shell/output.rs`, `src/shell/local/mod.rs`).

#### Changed

- **Single-threaded local collection**: Removed the producer/worker thread pool (`MAX_LOCAL_WORKERS`, `LOCAL_CHANNEL_CAPACITY`, `SequenceWindow`, `mpsc`, `BTreeMap` reorder buffer) and `Walk`'s cross-thread cancellation flag; `local::collect` now walks and reads candidates sequentially into one reused chunk buffer (`src/shell/local/mod.rs`, `src/shell/local/walk.rs`).
- **Streaming atomic file delivery**: Added pure callback-sink rendering (`render::collection_with`, `RenderError`, associative `TokenCounter`, `BoundedSink`) and streamed `-o <PATH>` output directly through a `BufWriter<File>` into the temporary file before atomic rename, eliminating the full-digest `Vec<u8>` buffer for file targets while keeping `-o -` stdout buffered (`src/core/render.rs`, `src/shell/output.rs`, `src/shell/mod.rs`).
- **Fixed-size `top_largest` diagnostic ranking**: Replaced `Vec::collect` + `select_nth_unstable_by` + `sort_by` with an `O(limit)` insertion buffer (`src/core/selector.rs`).
- **Early NUL abort**: Local body reads stop at the first NUL byte without reading the remainder (`src/shell/local/mod.rs`); counts unchanged.
- **Selection storage**: Replaced `SortedFiles`/`FileSpan`/dual arenas and later `Vec`/`HashSet` storage with `entries: HashMap<NormalizedPath, Option<String>>` (`I-02`), sizing initial capacity to `limits.max_file_count.min(512)` and deriving skipped count from `None` entries + `unstorable_skipped`; `Selector::finish` sorts component-wise and enforces `I-01` (`src/core/selector.rs`).
- **Exclude rule normalization**: Exact duplicate `--exclude` rules collapse to their last occurrence and leading UTF-8 BOMs are stripped, matching `.gitignore` (`ExcludePatterns::new`, `ExcludePatterns::try_combine`, `src/core/policy.rs`).
- **`Subpath` separator and whitespace normalization**: Normalizes `\` separators to `/` (e.g. `.\src\shell` → `src/shell`; leading `\`, `..`, and control characters remain rejected), accepts whitespace-only segments (e.g. `"   "`, `"   /   "`), and rejects structurally empty paths (`""`, `"."`, `"./."`) and leading `/` (`src/core/path.rs`).
- **Remote & shell cleanup**: Removed opaque `IgnoreRules` (uses `ignore::gitignore::Gitignore` directly); merged `shell/pipeline.rs` → `shell/mod.rs`, `shell/remote/meter.rs` → `shell/remote/archive.rs`, `shell/stdio.rs` → `shell/io.rs`, `core/policy/{mod,exclude}.rs` → `core/policy.rs`, and `core/remote/provider.rs` → `core/source.rs`; removed `TarEntryKind`'s `tar::EntryType` dep (`src/core/remote/archive.rs`).

### Contributors

- **Module & constant ownership**: Kept `Subpath` in `src/core/path.rs` (`I-07`), `NOISE` beside `ExcludePatterns` in `src/core/policy.rs`, HTTP provider spec (`label`, `token_env_vars`, `api_base_url`, `api_headers`) + `REMOTE_ERROR_BODY_BYTES`/`REMOTE_METADATA_BODY_BYTES` in `src/core/remote/mod.rs`, `RemoteProvider` as web-host identity only in `src/core/source.rs`, and single-module constants/assertions with their owners (`ASCII_BYTES_PER_TOKEN`, `OVERFLOW_LARGEST_*`, `ARCHIVE_PAX_GLOBAL_BYTES`, `MAX_ATTEMPTS`/`RETRY_INITIAL_DELAY_MS`/`MAX_RETRY_DELAY_MS`, shell tunables). Moved `local_repository_name` → `src/shell/local/mod.rs`, `output_parent_dir`/`split_output_path` → `src/shell/output.rs`, `DEFAULT_OUTPUT_FILE` → `src/core/cli.rs`, `core/archive.rs` → `core/remote/archive.rs` (removed redundant `validate_local_subpath` once `Subpath::new` enforced Windows drive-prefix rejection across all segments).
- **Core boundary & type hardening**:
  - `compile_gitignore` returns `Result<Gitignore, ErrorDetail>` (`I-04`); `ExcludePatterns::default()` fails closed with `.expect(...)`; `shell::remote::client::fetch_bytes` takes `&Agent` and returns `Result<Vec<u8>, IngestError>`.
  - `RequestAuth::resolve(provider, url, lookup)` binds auth/headers directly to `is_api_url` (`I-06`) and requires `Option<Zeroizing<String>>` (`src/core/remote/mod.rs`); `FetchPlan::ResolveDefaultBranch(PendingCodebergUrl)` removes `archive_url`'s `.expect`; `is_html_content_type` lives in `src/core/remote/mod.rs` and `retry.rs` stays acyclic.
  - Split `classify_tar_entry` into `classify_regular_entry` (`Option<Candidate>`) and `classify_scoped_entry` (`ScopedEntryKind` → `TarEntry`, single `subpath` strip); `Candidate` is non-generic; `Collection::{label, revision, subpath, skipped}` are behind getters; `render.rs` capacity math uses saturating ops.
  - `MeterState::header_remaining` widened to `Option<u64>` (drops `HEADER_BUDGET_U32`/16-byte layout assert); `read_limit` is a pure query using the same one-byte probe and `record` latch as the decompressed total, so exact header boundaries at EOF no longer overrun.
  - `RateLimitHeaders::from_response` pairs `x-ratelimit-*` and `ratelimit-*` headers by prefix (`src/core/remote/retry.rs`); `skip_json_value` uses non-allocating `skip_json_string`; `parse_hex_u16` drops unreachable `u16::try_from`; `MAX_ARCHIVE_HEADER_BYTES` assert reuses `ARCHIVE_PAX_GLOBAL_BYTES`; `admit_dir` requires `saturating_add(2) <= MAX_PATH_BYTES` when extending `output_prefix`.
  - `src/core/policy.rs` `const _:` asserts only domain invariants (positivity, `MAX_ARCHIVE_HEADER_BYTES <= MAX_ARCHIVE_BYTES`, `usize` representability), dropping cross-limit coupling (`MAX_FILE_SIZE <= MAX_OUTPUT_SIZE`, `MAX_ARCHIVE_BYTES >= MAX_OUTPUT_SIZE`); `MAX_OUTPUT_SIZE_USIZE` documented as test-only.
  - Removed unreachable `IntErrorKind::PosOverflow` branch (`retry.rs`), `trim_json_whitespace` (`metadata.rs`), `RemoteSource::reference` (`source.rs`), `IngestError::usage` (`shell/error.rs`), `WorkerReply`/`worker_stopped` (`shell/local/mod.rs`), `AdmittedDir::{match_prefix, output_prefix}` accessors, `Arg::Flag::spelling`, and `push_file`'s production-unreachable duplicate guard (`selector.rs`).
- **Kani & CI**: Added `#[kani::proof]` harnesses (`retry_delay_is_bounded_and_monotonic`, `wait_until_is_saturating`) in `src/core/remote/retry.rs`, `cfg(kani)` in `Cargo.toml`, CI `kani` job (`model-checking/kani-github-action` v1.1), and `scripts/verify-kani.sh` (WSL re-exec on Windows). CI `self::`/`super::` check permits only glob `use super::*;` and scans indented lines (`.github/workflows/ci.yml`).
- **Docs synced**: `context.md` (`DomainError::Usage`, GitLab `path={subpath}`, `--path` vs. unscoped traversal, `Selector`/`Collection`/`I-01`/`I-02`), `AGENTS.md` § 1.5 (`cargo kani`), and path references across `AGENTS.md`, `context.md`, `docs/coding_convention.md`, `README.md`, `docs/README.ko.md`, and `SECURITY.md`.

---

## [0.11.0]

### Library consumers and CLI users

#### Breaking

- **`Source::Github::owner` is now `GithubOwner`**: Rejects `GithubName` so repository names cannot bypass owner validation; construct replacements with `GithubOwner::new` (`Source::github` still accepts strings).
- **String inputs use `Into<String>`**: `ErrorDetail::new`, `GitRef::new`, and `Source::with_reference` take `Into<String>` instead of `Into<Cow<'a, str>>`; callers satisfying only the old bound must convert to `Cow` or update their bound.
- **URL-like local sources need an explicit path**: Unrecognized URL schemes and scheme-less leading `://` error instead of selecting a local directory, including in non-Unicode CLI arguments; pass `./://repo` for a local `://repo` path. See [Sources](README.md#sources).
- **`ExcludePatterns::empty` removed**: Removed from `src/core/policy/exclude.rs`; use `ExcludePatterns::default()`.
- **Boxed large error variants**: `DomainError::CandidateLimitExceeded(Box<LimitExceededError>)`, `DomainError::OutputTooLarge(Box<LimitExceededError>)` (`src/core/error.rs`), and `IngestError::Api(Box<GithubApiError>)` (`src/shell/io.rs`) box their payloads to shrink `DomainError`, `IngestError`, and local pipeline channel messages.
- **`RunConfig::limits` added (`Limits`)**: Added `pub limits: Limits` to `RunConfig` (`src/core/config.rs`, `src/core/policy/mod.rs`, re-exported in `src/lib.rs`) to configure `max_file_size`, `max_output_size`, `max_file_count`, `max_path_depth`, and `max_dir_entries` (defaulting to policy constants); `RunConfig` struct literals must set `limits`.

#### Added

- **`FromStr` for `Source`**: Implemented `std::str::FromStr` for `Source` (`src/core/source.rs`), enabling `.parse::<Source>()`.

#### Fixed

- **Percent-encode `owner` and `repo` in GitHub tarball URLs**: `tarball_url` (`src/core/github.rs`) percent-encodes `GithubOwner` and `GithubName` like `reference`, preventing `BadUri` errors on non-ASCII or RFC 3986-disallowed characters accepted by `is_url_path_segment`.
- **Accurate `OutputTooLarge` limit formatting**: `DomainError::OutputTooLarge` formats its limit with `fmt_size` instead of integer MiB division (`src/core/error.rs`).
- **Reject non-UTF-8 GitHub URLs**: `Source::parse_os` rejects non-UTF-8 `https://github.com/...` URLs instead of accepting lossy `U+FFFD` replacements (`src/core/source.rs`).

#### Changed

- **Stricter GitHub URL and identifier validation**: `Source` parsing rejects empty ports (`https://github.com:/...`), strips one trailing `.git` as URL syntax, and omits input from GitHub URL parse errors (`src/core/source.rs`). `GithubOwner::new` and `GithubName::new` enforce URL path-segment safety instead of GitHub account-length or Enterprise Managed User shortcode policies (`GithubName::new` accepts `.git`-suffixed names; hyphenated owners are handled uniformly) (`src/core/github.rs`, `src/core/source.rs`).
- **Uniform `max_path_depth` enforcement on candidate files**: Local and tar pipelines both check `max_path_depth` in `classify_leaf` only on non-ignored candidate files, reporting `"path exceeds maximum directory depth"` (`src/core/path.rs`).
- **CLI flag parsing and validation**: `--output`, `--ref`, `--format`, and `--exclude` defer domain and UTF-8 validation to `Parsed::finish` (last scalar value wins), accept `-`-prefixed values symmetrically in space-separated and `=`-joined forms, and classify `-`-prefixed unknown tokens as `Arg::Unknown` regardless of UTF-8 validity (`src/core/cli.rs`).
- **Exclusion pattern rules and defaults**: `ExcludePatterns::new` accepts blank lines, `#` comments, bare `!` or `/` as identity rules, and unclosed `[` (matching `.gitignore` compilation), canonicalizes trailing whitespace before equality comparison, and rejects invalid globs. Default `.*` and `NOISE` lockfile exclusions are layered into `ExcludePatterns` so `!` negation rules can re-include them while `.env*` remains protected (`src/core/policy/exclude.rs`, `src/core/policy/mod.rs`).
- **Flexible `Limits` and `.gitignore` size cap**: `Limits` allows `0` for `max_file_count`, `max_path_depth`, and `max_dir_entries` and treats `max_file_size` and `max_output_size` orthogonally (`src/core/policy/mod.rs`); `.gitignore` reads are bounded by `MAX_FILE_SIZE` rather than `limits.max_file_size` (`src/shell/local/walk.rs`).
- **Tar archive path normalization and unstorable accounting**: Tar entry paths strip leading `.` and collapse internal `..` within the archive root (rejecting only root-escaping `..`). Unstorable entries (non-UTF-8 or `> MAX_PATH_BYTES`) count as skipped outside `max_file_count` and duplicate-path tracking.

### Contributors

#### Changed

- **Structural path, exclusion, and rate-limit invariants**: Enforced `I-03` segment validation (`.`, `..`, empty, `/`) structurally in `src/core/path.rs`; moved `.env*` protection under `SENSITIVE_PREFIXES` (`T1`); updated `Selector::admit_unstorable` to count `Unstorable` entries without a separate `MAX_FILE_COUNT` cap (`src/core/selector.rs`); made `parse_saturating_u64` reject `+`-prefixed numbers monotonically (`src/core/github.rs`); updated `context.md` to match.
- **Boundary-driven module realignment**: Moved shell leaf I/O (`IngestError`, `io_error_at`, `sanitized_io_error`, `read_capped`, stdio) to `src/shell/io.rs` (breaking `shell`/`local/walk` cycles), `NOISE` to `src/core/policy/exclude.rs` (breaking `policy` ↔ `exclude`), tar helpers (`parse_pax_comment`, `normalize_tar_entry_path`) to `src/core/archive.rs`, `GithubOwner`/`GithubName`/`GitRef`/`parse_github_url` to `src/core/source.rs`, and `OutputTarget`/`DigestFormat`/`RunConfig`/`IngestReport` to `src/core/config.rs`; replaced `CollectionResult::render` with `render_collection` in `src/core/render.rs` (`src/lib.rs` exports unchanged); updated `Selector` wording in [`docs/coding_convention.md`](docs/coding_convention.md#32-srcshell-imperative-shell).
- **Internal module consolidation**: Merged `core/render/{mod,formats,tree}.rs` into `core/render.rs` (breaking `formats ↔ tree` and `pub(super)` exposure), `core/storage.rs` + `CollectionResult` into `core/selector.rs` (`FileStorage` private; `shell/github/archive.rs` fan-out `6`), `core/model.rs` into `core/source.rs`, `core/policy/{exclusions,limits}.rs` into `core/policy/mod.rs`, `shell/local/pipeline.rs` into `shell/local/mod.rs`, and `shell/error.rs` into `shell/mod.rs` (`src/lib.rs` exports unchanged); codified boundary-driven modularization in [`docs/coding_convention.md`](docs/coding_convention.md#34-cohesion-and-coupling).
- **Core abstraction simplification**: Removed `FileStorage` (inlining arena fields into `Selector` and `SortedFiles`), `UnstorablePath` (`Candidate::Unstorable(Vec<u8>)`), `ErrorDetail::into_inner` (extracted `sanitize_single_line`), `RateLimitHeaders::is_rate_limited`, and `AttemptState`/`Transition` (replaced by `next_retry_delay` in `src/core/github.rs` and `src/shell/github/client.rs`); merged `ExcludePatterns` compilation into `compile_patterns` and overflow error construction into `output_too_large_error` (`context.md` updated to match).

---

## [0.10.0]

### Library consumers and CLI users

#### Breaking

- **Unified `LimitExceededError`**: Replaces `CandidateLimitExceededError` and `OutputTooLargeError` with [`LimitExceededError`](src/core/error.rs) (`{ limit: u64, largest: Vec<(ErrorDetail, usize)> }`) on `DomainError::{CandidateLimitExceeded, OutputTooLarge}` (re-exported in `src/lib.rs`).
  - **Action:** Migrate to `LimitExceededError` and rename `largest_directories` / `largest_files` to `largest`.
- **`ErrorDetail::new`, `GitRef::new`, `Source::with_reference` take `Into<Cow<'a, str>>`**: Changed from `impl Into<String>` to `<'a>(impl Into<Cow<'a, str>>)` (`src/core/error.rs`, `src/core/source.rs`); breaks `Box<str>`, custom `Into<String>`, and turbofish callers (`String`, `&str`, `Cow<'_, str>` unaffected).
  - **Action:** Pass `String`, `&str`, or `Cow<'_, str>` without turbofish arguments.

#### Added

- **`ExcludePatterns` composition**: Added `ExcludePatterns::empty()`, `is_empty()`, and `try_combine(other)` (compiles validated sets in `.gitignore` order; returns a usage error on matcher build failure) (`src/core/policy/exclude.rs`).

#### Fixed

- **Escaped trailing spaces in ignore rules**: `.gitignore` and `--exclude` preserve backslash-escaped spaces followed by unescaped whitespace.
- **Archive admission before body reads**: Duplicate or over-budget candidates report metadata/count errors before reading bodies.
- **Non-UTF-8 output paths**: Inline `--output=<PATH>` preserves native Unix/Windows paths; separate values still reject leading `-` except the stdout sentinel.
- **Parallel local reads**: Workers release the job receiver lock before reading files.
- **POSIX ignore classes fail closed**: Patterns like `[[:digit:]]` fail in `.gitignore` and `--exclude`, even with an unclosed `[`; ordinary ranges (`[0-9]`, ranges ending in `[`) still work.
- **Local traversal depth and cancellation**: Unpruned directories past the depth limit fail before entry, even if empty; settlement failure stops the walker between entries (including ignored/non-candidate ones).
- **Stdout delivery**: Collection and rendering failures emit no digest bytes; stdout write failures may leave a partial stream; file replacement remains atomic.
- **Complete multi-member gzip validation**: GitHub archive ingestion decodes all concatenated gzip members as one tar stream and drains the metered decoder after tar termination within the decompressed stream budget, rejecting corrupt payloads or invalid/missing checksum/size trailers before writing output.
- **Long `Retry-After` delays**: HTTP-date and overflowing decimal delays no longer fall back to short retries; valid dates override quota resets, and waits above the retry cap fail on the original response without retrying.
- **Sparse archive expansion is bounded**: Reconstructed GNU sparse holes consume the cumulative archive stream budget; entries whose logical bodies exceed remaining budget fail before expansion.
- **Duplicate unstorable paths**: Overlong and non-UTF-8 paths keep full normalized byte identity for duplicate detection; distinct paths sharing an accounting prefix or lossy UTF-8 spelling stay separate.
- **Directory-suffixed output paths**: `--output` (`-o`) paths ending in a separator (`out/`) or `/.` (`out/.`) fail with a usage error before filesystem resolution instead of writing to the stripped path.
- **Empty file rendering**: Empty files (`""`) no longer get a synthetic trailing newline in Text or XML output, keeping `""` distinct from `"\n"`.

#### Changed

- **Uniform directory depth enforcement**: Tar classification enforces `MAX_PATH_DEPTH` at each directory admission step (after hidden/`--exclude` checks), matching local traversal. Ignored files past `MAX_PATH_DEPTH` (e.g. `Cargo.lock`, hidden entries) now fail with `InvalidMetadata` instead of being ignored.
- **Unified `x-ratelimit-reset` resolution**: With `x-ratelimit-remaining: 0`, due/past `x-ratelimit-reset` timestamps resolve to 0s and overflowing all-digit timestamps saturate to `u64::MAX` (aborting without backoff), matching `Retry-After` HTTP-date and decimal-seconds semantics.
- **Help/version documentation**: English and Korean READMEs clarify precedence exceptions for option-value positions and arguments after `--`; CLI behavior is unchanged.
- **Install docs**: `README.md` and `docs/README.ko.md` lead with `cargo install codefeed` (source build); `cargo binstall codefeed` remains optional.
- **Unix release archive extension**: Linux and macOS GitHub Release archives now use `.tgz` instead of `.tar.gz`, matching `cargo-binstall` metadata (`.github/workflows/release.yml`, `Cargo.toml`).

### Contributors

Internal change. No consumer action required. Output is unchanged.

#### Added

- **Code of conduct**: `CODE_OF_CONDUCT.md` and `docs/CODE_OF_CONDUCT.ko.md` define repository-scoped conduct rules, technical debate protections, and moderation.
- **Contributor guidelines**: `CONTRIBUTING.md` and `docs/CONTRIBUTING.ko.md` define onboarding, workflow conventions, and verification checklists.
- **Security policy**: `SECURITY.md` owns vulnerability reporting (GitHub Security Advisories, latest release supported).

#### Changed

- **Path admission and unstorable identity**: `admit_dir` enforces `MAX_PATH_DEPTH` directly (removing `AdmittedDir::check_depth`, `MAX_PATH_DEPTH + 1` match-window guards, and `Result` from `classify_leaf`). `DirPrefix` transitions to `Unstorable(Vec<u8>)` on non-UTF-8 or `> MAX_PATH_BYTES`; `UnstorablePath` stores raw byte identity and derives its accounting prefix from the first segment (`src/core/path.rs`, `src/shell/local/walk.rs`, `context.md`, `docs/security_and_filtering.md`).
- **GitHub HTTP boundary**: `src/shell/github/client.rs` owns request execution, retries, response errors, TLS, and credentials (`policy`, `RequestPolicy` private; collection calls `new`/`stream_url`). HTTP unit tests moved to `client.rs`; collection/archive integration tests stay in `mod.rs`. Retry policy and behavior unchanged.
- **Document ownership & governing laws**: `README.md` (Output) owns output format; `docs/security_and_filtering.md` header owns limit authority, adds `S5` (complete-stream integrity) and `S6` (monotonic saturating server-wait), and drops implementation identifiers; `CONTRIBUTING.md` owns the verification checklist (linked by `AGENTS.md` and `.github/PULL_REQUEST_TEMPLATE.md`, no back-links to `AGENTS.md`); `AGENTS.md` § 2 routes `CONTRIBUTING.md` and `SECURITY.md`; `context.md` extends `L2` to CLI `OsStr` boundaries and § 5 lists module responsibilities only.
- **Invariants I-09 & I-12**: `Candidate::Unstorable` carries `UnstorablePath`; I-09 records exact byte-identity enforcement and I-12 records cumulative sparse-expansion accounting (`src/core/path.rs`, `src/core/selector.rs`, `src/shell/github/archive.rs`, `context.md`).
- **Derived skipped tally**: `Selector` drops its skipped counter; `finish` derives it from candidate count minus stored file count (`src/core/selector.rs`).
- **`Cow<'a, str>` string constructors**: `ErrorDetail::new`, `GitRef::new`, `Source::with_reference`, and `DomainError::{usage, invalid_source, unsupported_source, invalid_metadata}` accept `impl Into<Cow<'a, str>>`, avoiding reallocation when owned inputs need no sanitization or trimming (`src/core/error.rs`, `src/core/source.rs`).
- **Boundary and prefix encapsulation**:
  - Flattened `src/core/github.rs` exposes `RateLimitHeaders::{NotLimited, Limited { retry_after }}` and parses raw HTTP-date/numeric header bytes in `RateLimitHeaders::parse`.
  - `DirPrefix::{advance, into_unstorable}` encapsulate closed path-prefix transitions (`src/core/path.rs`).
- **Selection storage and buffer reuse**: `Selector` and `CandidateBudget` use `HashSet<Vec<u8>>` (`seen_paths`) and `HashMap<String, usize>` (`src/core/selector.rs`); `Selector::observe` accepts `Candidate<Body<B>>` (`B: AsRef<[u8]>`); `BufferPool`/`PooledBuf<'a>` reuse buffers (`src/shell/local/pipeline.rs`); added `ExcludePatterns::excludes_leaf` (`src/core/policy/exclude.rs`).

---

Earlier releases (`0.1.0`–`0.9.0`) are archived in [`docs/archive/changelog/0.1.0-0.9.0.md`](docs/archive/changelog/0.1.0-0.9.0.md).

[Unreleased]: https://github.com/but212/codefeed/compare/v0.12.0...HEAD
[0.12.0]: https://github.com/but212/codefeed/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/but212/codefeed/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/but212/codefeed/compare/v0.9.0...v0.10.0
