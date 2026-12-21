# codefeed

[![Crates.io](https://img.shields.io/crates/v/codefeed.svg)](https://crates.io/crates/codefeed)
[![CI](https://github.com/but212/codefeed/actions/workflows/ci.yml/badge.svg)](https://github.com/but212/codefeed/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE-MIT)
[![License: Apache 2.0](https://img.shields.io/badge/license-Apache_2.0-blue.svg)](LICENSE-APACHE)
[![MSRV](https://img.shields.io/badge/rustc-1.88%2B-orange.svg)](Cargo.toml)
[![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/but212/codefeed)

**English** | [한국어](docs/README.ko.md)

Fast CLI converting a local directory or GitHub/GitLab/Codeberg repository into a single text digest for LLMs.

## Sources

`codefeed` never invokes `git` or clones repositories. Accepted sources:

- **Local directory**: `./path/to/project`. If a relative path looks like a URL (`cache://repo`), prefix it with `./` (`./cache://repo`) to select the local directory.
- **GitHub repository**: canonical `https://github.com/{owner}/{repo}` (optional trailing `.git`; `user@`, queries, fragments, and empty or non-443 ports are rejected).
- **GitLab repository**: canonical `https://gitlab.com/{namespace}/{repo}` including nested subgroups (optional trailing `.git`; `/-/` web paths, `user@`, queries, fragments, and empty or non-443 ports are rejected).
- **Codeberg repository**: canonical `https://codeberg.org/{owner}/{repo}` (optional trailing `.git`; `user@`, queries, fragments, and empty or non-443 ports are rejected).

Any other protocol or host must be cloned locally first:

```bash
git clone --depth 1 <URL> ./repo && codefeed ./repo
```

## Install

```bash
cargo install codefeed     # build from crates.io
cargo binstall codefeed    # optional: prebuilt binary (requires cargo-binstall)
cargo install --path .     # build from a local checkout
cargo build --release      # release binary at ./target/release/codefeed
```

Requires Rust 1.88+.

## Usage

```bash
codefeed <SOURCE> [--output <PATH|->] [--ref <REF>] [--path <SUBPATH>] [--format <text|xml>] [--exclude <PATTERN>]...
```

### Options

- `-o`, `--output <PATH|->`: Destination (default: `digest.txt`; `-` streams to stdout).
- `-r`, `--ref <BRANCH|TAG|COMMIT>`: Remote GitHub/GitLab/Codeberg revision (default: default branch). Rejects empty, whitespace-only, `.`, and `..`.
- `-p`, `--path <SUBPATH>`: Scope ingestion to a relative subdirectory (local or remote; inherits ancestor `.gitignore` on local sources; fails if the subpath is missing or not a directory).
- `-f`, `--format <text|xml>`: Digest format (default: `text`).
- `-x`, `--exclude <PATTERN>`: Drop paths matching a `.gitignore`-style pattern relative to source root (repeatable, applied in order; invalid patterns are usage errors, while blank lines and `#` comments act as no-ops; syntax: [`context.md`](context.md#32-non-reducible-domain--pipeline-contracts)).
- `-h`, `--help`: Print usage and exit `0`.
- `-V`, `--version`: Print `codefeed <version>` and exit `0`.
- `--`: Treat subsequent arguments as positionals.

**Parsing rules:** Options may appear before or after `<SOURCE>` up to `--`. Value options take either an inline value (`--format=xml`, `-o=output.txt`) or the next token, and both forms accept `-`-prefixed values (e.g. `--output=-notes.txt`, `-o -notes.txt`); tokens in a separate value position are always consumed as values and never parsed as options (so `--output --help` sets `--output` to `--help`). Among tokens parsed as options, the first `-h`/`--help` or `-V`/`--version` wins and preempts other argument errors.

### Examples

```bash
codefeed ./my-repo
codefeed ./my-repo -o ./digest.txt -f xml
codefeed --format=xml --output=- ./my-repo | your-tool
codefeed https://github.com/rust-lang/cargo
codefeed https://github.com/rust-lang/cargo --ref master -o ./cargo-digest.txt
codefeed -- -my-directory
```

## Output

- **Atomic/buffered delivery**: Collection finishes before rendering; file output (`-o <PATH>`) streams to a temporary file and atomically replaces the target on success, while stdout (`-o -`) buffers in memory. Failures produce no digest.
  - **File** (`-o <PATH>`): Atomic replacement preserving Unix permissions (parent-directory sync failure warns without failing; [`context.md`](context.md#32-non-reducible-domain--pipeline-contracts)). Prints `Wrote <PATH> (<N> file(s), <N> skipped, ~<N> token(s))` to stdout (`<PATH>` as given).
  - **Stream** (`-o -`): Digest to stdout, summary to stderr (a downstream write failure can leave a partial stream).
- **Header**: `Repository: <directory name>` for local sources; `Repository: https://github.com/{owner}/{repo}` for GitHub sources; `Repository: https://gitlab.com/{namespace}/{repo}` for GitLab sources; `Repository: https://codeberg.org/{owner}/{repo}` for Codeberg sources. When `--path` is set, emits `Subpath: <path>` (text) or `subpath="<path>"` on `<repository>` (XML).
- **Formats**: `text` emits verbatim UTF-8 file bodies (ANSI preserved) with escaped headers and paths; `xml` emits `<repository>`, `<directory_structure>`, and `<files>` with minimal XML 1.0-conforming escaping ([`context.md`](context.md#32-non-reducible-domain--pipeline-contracts)).
- **Token count**: Heuristic estimate (`floor(ASCII bytes / ratio)` from [`src/core/render.rs`](src/core/render.rs) + 1 per non-ASCII character; at least 1 for non-empty digest, 0 for empty), not an exact tokenizer count.
- **Exit status**: `0` on success, help, version, or broken stdout pipe; `1` on usage or ingest error.

## What Is Included

Every entry falls into one of three disjoint outcomes ([`context.md`](context.md#32-non-reducible-domain--pipeline-contracts)):

- **Excluded** (dropped silently, omitted from skipped counts, never read): Non-regular entries (symlinks, etc.) and path/name-only exclusions — hidden segments (`.`-prefixed, excluding source root) and dependency lockfiles (both re-includable via `--exclude '!<pattern>'`), sensitive credential/key names including `.env*` ([`src/core/policy.rs`](src/core/policy.rs)), in-tree `.gitignore` (local only), and `--exclude`. Filtering never inspects file contents; keep secrets in ordinary-named files out via `.gitignore` or `--exclude` ([`SECURITY.md`](SECURITY.md#non-goals)).
- **Skipped** (counted in summary): Regular files failing per-entry checks — exceeding `MAX_FILE_SIZE` or `MAX_PATH_BYTES`, non-UTF-8 paths, binary (NUL) or invalid UTF-8 contents, or unreadable/locked files.
- **Included**: All remaining valid UTF-8 regular files.

## Limits

Values and enforcement: [`src/core/policy.rs`](src/core/policy.rs). Timeouts and retries: [`context.md`](context.md#32-non-reducible-domain--pipeline-contracts).

- **Per-entry limits skip** (counted in summary): `MAX_FILE_SIZE`, `MAX_PATH_BYTES`.
- **Structural, archive, and global limits abort** the run: `MAX_PATH_DEPTH` (when a non-ignored candidate is reached), `MAX_DIR_ENTRIES`, `MAX_FILE_COUNT` (error lists largest directories), `MAX_OUTPUT_SIZE` (error lists largest files), `MAX_ARCHIVE_HEADER_BYTES` (even for entries that would be excluded), and `MAX_ARCHIVE_BYTES`.
- **Control-file exception**: Unsafe, unreadable, or oversized (`> MAX_FILE_SIZE`) `.gitignore` files abort the run rather than skipping ([`context.md`](context.md#32-non-reducible-domain--pipeline-contracts)).

## Remote Access & Trust

- **Authentication**: Public repositories require no credentials. For private access or higher rate limits:
  - **GitHub**: reads `GITHUB_TOKEN` first, falling back to `GH_TOKEN` when unset, empty, or whitespace-only.
  - **GitLab**: reads `GITLAB_TOKEN` first, falling back to `GL_TOKEN` when unset, empty, or whitespace-only.
  - **Codeberg**: reads `CODEBERG_TOKEN` (ignoring unset, empty, or whitespace-only values).
- **Strict origin & TLS**: Tokens are sent as `Authorization: Bearer <token>` exclusively to `https://api.github.com` (for GitHub), `https://gitlab.com/api/v4` (for GitLab), or `https://codeberg.org/api/v1` (for Codeberg), and never on redirects. Remote TLS validates strictly against bundled Mozilla root certificates; OS stores and proxy CAs are rejected ([`context.md`](context.md#32-non-reducible-domain--pipeline-contracts)).

## Documentation

| Document | Target | Contents |
| :--- | :--- | :--- |
| [`context.md`](context.md) | Maintainers | Domain terms, invariants, pipeline contracts, module boundaries |
| [`docs/coding_convention.md`](docs/coding_convention.md) | Contributors | Rust conventions, functional core boundary, errors, docs, tests |
| [`CONTRIBUTING.md`](CONTRIBUTING.md) | Contributors | Setup, contribution workflow, verification checklist |
| [`SECURITY.md`](SECURITY.md) | Security reviewers & reporters | Threat model, non-goals, supported versions, private vulnerability reporting |
| [`AGENTS.md`](AGENTS.md) | Coding agents | Mandatory instructions, change routing |
| [`docs/README.ko.md`](docs/README.ko.md) | Korean readers | Translation of this file; this file wins on conflict |
| [`CHANGELOG.md`](CHANGELOG.md) | Users / Consumers | Release history and breaking changes |

## Contributing & License

Contributions are welcome per [`CONTRIBUTING.md`](CONTRIBUTING.md). Dual-licensed under [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE).
