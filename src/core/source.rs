use std::borrow::Cow;
use std::path::PathBuf;

use crate::core::error::DomainError;
use crate::core::policy::ExcludePatterns;

const fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')
}

/// Validated GitHub owner or repository name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GithubName(String);

impl GithubName {
    /// Creates a new `GithubName`, rejecting empty strings, `.`, `..`, and invalid characters.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `value` is empty, `.`, `..`, or contains
    /// characters other than ASCII alphanumerics, `-`, `.`, and `_`.
    pub fn new(value: impl Into<String>) -> Result<Self, DomainError> {
        let string = value.into();
        if !valid_github_name(&string) {
            return Err(DomainError::invalid_source(
                "owner and repository names contain invalid characters",
            ));
        }
        Ok(Self(string))
    }
}

impl std::ops::Deref for GithubName {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Validates whether the given string conforms to valid GitHub owner or repository name rules.
#[must_use]
fn valid_github_name(value: &str) -> bool {
    !matches!(value, "" | "." | "..") && value.bytes().all(is_name_byte)
}

/// Strips an ASCII `prefix` from `value`, ignoring ASCII case (URL schemes are case-insensitive).
#[must_use]
fn strip_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let (head, tail) = value.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(tail)
}

/// Classifies and parses a remote URL into a validated GitHub `(owner, repo)` pair.
///
/// Returns `Ok(None)` when `value` carries no recognized remote scheme (`https://`, `http://`,
/// `git@`, `ssh://`), allowing the caller to treat it as a local path.
fn parse_github_url(value: &str) -> Result<Option<(GithubName, GithubName)>, DomainError> {
    let Some(remainder) = strip_prefix_ignore_case(value, "https://") else {
        if strip_prefix_ignore_case(value, "http://").is_some() {
            return Err(DomainError::unsupported_source(
                "only https://github.com/{owner}/{repo} is supported",
            ));
        }
        if strip_prefix_ignore_case(value, "git@").is_some()
            || strip_prefix_ignore_case(value, "ssh://").is_some()
        {
            return Err(DomainError::unsupported_source(
                "only local paths and public HTTPS GitHub URLs are supported",
            ));
        }
        return Ok(None);
    };
    let (authority, path) = remainder.split_once('/').unwrap_or((remainder, ""));
    if authority.is_empty() {
        return Err(DomainError::invalid_source(value));
    }
    // Checked before the port, and the URL is not echoed: `user:token@` must never reach stderr.
    if authority.contains('@') {
        return Err(DomainError::invalid_source(
            "repository URLs cannot contain credentials",
        ));
    }
    let host = match authority.split_once(':') {
        Some((host, port)) => {
            if !port.is_empty() && port != "443" {
                return Err(DomainError::invalid_source(value));
            }
            host
        }
        None => authority,
    };
    if !host.eq_ignore_ascii_case("github.com") {
        return Err(DomainError::unsupported_source(
            "only https://github.com/{owner}/{repo} is supported",
        ));
    }
    if path.contains(['?', '#']) {
        return Err(DomainError::invalid_source(
            "repository URLs cannot contain a query or fragment",
        ));
    }

    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let (Some(owner), Some(repo_segment), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(DomainError::invalid_source(
            "expected https://github.com/{owner}/{repo}",
        ));
    };

    let repo = repo_segment.strip_suffix(".git").unwrap_or(repo_segment);
    Ok(Some((GithubName::new(owner)?, GithubName::new(repo)?)))
}

/// Validated non-empty Git revision reference (branch, tag, or commit SHA).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitRef(String);

impl GitRef {
    /// Creates a new `GitRef`, rejecting empty, whitespace-only, `.`, and `..` strings.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `value` is empty, only whitespace, `.`, or `..`.
    pub fn new<'a>(value: impl Into<Cow<'a, str>>) -> Result<Self, DomainError> {
        let cow = value.into();
        let trimmed = cow.trim_ascii();
        if trimmed.is_empty() {
            return Err(DomainError::invalid_source("--ref cannot be empty"));
        }
        if trimmed == "." || trimmed == ".." {
            return Err(DomainError::invalid_source("--ref cannot be '.' or '..'"));
        }
        let owned = match cow {
            Cow::Owned(s) if trimmed.len() == s.len() => s,
            Cow::Owned(_) | Cow::Borrowed(_) => trimmed.to_owned(),
        };
        Ok(Self(owned))
    }
}

impl std::ops::Deref for GitRef {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Ingestion source location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Local filesystem directory.
    Local(PathBuf),
    /// Public or authenticated GitHub repository.
    #[non_exhaustive]
    Github {
        /// Repository owner (user or organization).
        owner: GithubName,
        /// Repository name.
        repo: GithubName,
        /// Optional GitHub branch, tag, or commit SHA.
        reference: Option<GitRef>,
    },
}

impl Source {
    /// Creates a new validated [`Source::Github`] instance.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `owner` or `repo` contain invalid characters,
    /// empty strings, or path traversals.
    pub fn github(
        owner: impl Into<String>,
        repo: impl Into<String>,
        reference: Option<GitRef>,
    ) -> Result<Self, DomainError> {
        Ok(Self::Github {
            owner: GithubName::new(owner)?,
            repo: GithubName::new(repo)?,
            reference,
        })
    }

    /// Parses an OS-native string argument into a [`Source`].
    pub(super) fn parse_os(value: &std::ffi::OsStr) -> Result<Self, DomainError> {
        value
            .to_str()
            .map_or_else(|| Ok(Self::Local(PathBuf::from(value))), Self::parse)
    }

    /// Parses a string slice into either a [`Source::Local`] or [`Source::Github`].
    fn parse(value: &str) -> Result<Self, DomainError> {
        if let Some((owner, repo)) = parse_github_url(value)? {
            return Ok(Self::Github {
                owner,
                repo,
                reference: None,
            });
        }
        Ok(Self::Local(value.into()))
    }

    /// Returns a new `Source` instance with the specified Git revision reference.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `reference` is [`Some`] when called on a [`Source::Local`] variant,
    /// or if the reference string is empty, only whitespace, `.`, or `..`.
    pub fn with_reference<'a>(
        self,
        reference: Option<impl Into<Cow<'a, str>>>,
    ) -> Result<Self, DomainError> {
        match self {
            Self::Local(_) => {
                if reference.is_some() {
                    Err(DomainError::invalid_source(
                        "--ref is only valid for GitHub sources",
                    ))
                } else {
                    Ok(self)
                }
            }
            Self::Github { owner, repo, .. } => {
                let reference = reference.map(GitRef::new).transpose()?;
                Ok(Self::Github {
                    owner,
                    repo,
                    reference,
                })
            }
        }
    }
}

/// Where the digest is delivered. Distinguishes a filesystem path from the
/// standard output stream at the type level; there is no sentinel path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputTarget {
    /// Writes the digest atomically to a filesystem path.
    File(PathBuf),
    /// Writes the digest directly to standard output without file creation.
    Stdout,
}

/// Output serialization format for the LLM digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DigestFormat {
    /// Delimiter-separated plain text format (default).
    #[default]
    Text,
    /// Anthropic and LLM-optimized XML structured format.
    Xml,
}

/// Execution configuration unifying source, output destination, format, and user exclusions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunConfig {
    /// Ingestion source location.
    pub source: Source,
    /// Target destination for the rendered digest.
    pub output: OutputTarget,
    /// Serialization format for the digest.
    pub format: DigestFormat,
    /// User exclusion patterns, applied on top of the source's own `.gitignore` rules.
    pub exclude: ExcludePatterns,
}

impl RunConfig {
    /// Creates a new `RunConfig` with the given source, output target, and format, and no user exclusions.
    #[must_use]
    pub fn new(source: Source, output: OutputTarget, format: DigestFormat) -> Self {
        Self {
            source,
            output,
            format,
            exclude: ExcludePatterns::default(),
        }
    }
}

/// Summary report emitted upon successful digest generation.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IngestReport {
    /// Output destination as requested in [`RunConfig`], not the canonical path the digest was written to.
    pub output: OutputTarget,
    /// Number of candidate files included in the rendered digest.
    pub included_files: usize,
    /// Number of candidate files skipped: over a size or path limit, non-UTF-8 path, unavailable, binary, or invalid UTF-8.
    pub skipped_files: usize,
    /// Approximate token count of the rendered digest.
    pub estimated_tokens: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_ref_validates_and_provides_slice_access() {
        let valid = GitRef::new("v1.0.0").unwrap();
        assert_eq!(&*valid, "v1.0.0");

        let untrimmed = GitRef::new("  main\t\n").unwrap();
        assert_eq!(&*untrimmed, "main");

        let owned_clean = GitRef::new(String::from("release/1.0")).unwrap();
        assert_eq!(&*owned_clean, "release/1.0");

        let owned_trimmed = GitRef::new(String::from("  dev  ")).unwrap();
        assert_eq!(&*owned_trimmed, "dev");

        assert!(GitRef::new("").is_err());
        assert!(GitRef::new("   ").is_err());
        assert!(GitRef::new("\t\n").is_err());
        assert!(
            matches!(GitRef::new("."), Err(DomainError::InvalidSource(m)) if m.contains("--ref cannot be '.' or '..'"))
        );
        assert!(
            matches!(GitRef::new(".."), Err(DomainError::InvalidSource(m)) if m.contains("--ref cannot be '.' or '..'"))
        );
    }

    #[test]
    fn source_with_reference_validates_and_updates_reference() {
        let gh = Source::github("rust-lang", "rust", None).unwrap();
        let updated = gh.clone().with_reference(Some("main")).unwrap();
        assert_eq!(
            updated,
            Source::github("rust-lang", "rust", Some(GitRef::new("main").unwrap())).unwrap()
        );

        let cleared: Source = updated.with_reference(None::<&str>).unwrap();
        assert_eq!(cleared, Source::github("rust-lang", "rust", None).unwrap());

        let local = Source::Local(PathBuf::from("."));
        let local_ok: Source = local.clone().with_reference(None::<&str>).unwrap();
        assert_eq!(local_ok, local);

        let local_err = local.clone().with_reference(Some("main")).unwrap_err();
        assert!(
            matches!(local_err, DomainError::InvalidSource(msg) if msg.contains("--ref is only valid for GitHub sources"))
        );

        let local_empty_err = local.with_reference(Some("")).unwrap_err();
        assert!(
            matches!(local_empty_err, DomainError::InvalidSource(msg) if msg.contains("--ref is only valid for GitHub sources"))
        );

        let gh_empty_err = gh.with_reference(Some("")).unwrap_err();
        assert!(
            matches!(gh_empty_err, DomainError::InvalidSource(msg) if msg.contains("--ref cannot be empty"))
        );
    }

    #[test]
    fn parses_public_github_repository_and_local_paths() -> Result<(), Box<dyn std::error::Error>> {
        let name = GithubName::new("codefeed-2.0")?;
        assert_eq!(&*name, "codefeed-2.0");

        let cases = [
            ("https://github.com/rust-lang/cargo", "rust-lang", "cargo"),
            (
                "https://github.com/rust-lang/cargo.git",
                "rust-lang",
                "cargo",
            ),
            ("https://github.com/owner/repo.git", "owner", "repo"),
            ("https://github.com:443/owner/repo", "owner", "repo"),
            ("https://github.com:/owner/repo", "owner", "repo"),
            ("HTTPS://github.com/owner/repo", "owner", "repo"),
            ("Https://GitHub.com/owner/repo", "owner", "repo"),
        ];
        for (url, expected_owner, expected_repo) in cases {
            assert_eq!(
                Source::parse(url)?,
                Source::github(expected_owner, expected_repo, None)?,
                "{url}"
            );
            let (owner, repo) = parse_github_url(url)?.expect("expected GitHub URL");
            assert_eq!(&*owner, expected_owner, "{url}");
            assert_eq!(&*repo, expected_repo, "{url}");
        }

        assert_eq!(parse_github_url("local/path")?, None);
        assert_eq!(
            Source::parse("local/path")?,
            Source::Local(PathBuf::from("local/path"))
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_and_unsupported_repository_urls() {
        for url in [
            "HTTP://github.com/owner/repo",
            "http://github.com/owner/repo",
            "Git@github.com:o/r",
            "git@github.com:owner/repo.git",
            "SSH://git@github.com/o/r",
            "https://notgithub.com/a/b",
        ] {
            assert!(
                matches!(Source::parse(url), Err(DomainError::UnsupportedSource(_))),
                "expected unsupported source for Source::parse({url})"
            );
            assert!(
                matches!(
                    parse_github_url(url),
                    Err(DomainError::UnsupportedSource(_))
                ),
                "expected unsupported source for parse_github_url({url})"
            );
        }

        for url in [
            "https://github.com/owner/.",
            "https://github.com/./repo",
            "https://github.com:99999/owner/repo",
            "https://github.com:abc/owner/repo",
            "https://github.com:8080/owner/repo",
            "https://github.com/bad name/repo",
            "https://github.com/owner/re%70o",
            "https://github.com/../repo",
            "https://github.com/owner/..",
            "https://github.com/owner/.git",
            "https://github.com/owner/repo?tab=readme",
            "https://github.com/owner/repo#readme",
            "https:///owner/repo",
            "https://github.com/a/b/c",
        ] {
            assert!(
                matches!(Source::parse(url), Err(DomainError::InvalidSource(_))),
                "expected invalid source for Source::parse({url})"
            );
            assert!(
                matches!(parse_github_url(url), Err(DomainError::InvalidSource(_))),
                "expected invalid source for parse_github_url({url})"
            );
        }

        for url in [
            "https://tok@github.com/owner/repo",
            "https://tok@github.com:abc/owner/repo",
        ] {
            let Err(error) = Source::parse(url) else {
                panic!("expected error for: {url}");
            };
            let message = error.to_string();
            assert!(!message.contains("tok"), "credentials leaked: {message}");
        }

        let err = parse_github_url("https://github.com:99999/o/r\x1b[2J").unwrap_err();
        let rendered = err.to_string();
        assert!(!rendered.contains('\x1b'), "ESC leaked: {rendered:?}");
        assert_eq!(
            rendered,
            "invalid source: https://github.com:99999/o/r\u{FFFD}[2J"
        );
    }

    #[test]
    fn source_github_constructor_validates_identifiers() {
        let valid = Source::github("rust-lang", "cargo", None).unwrap();
        assert_eq!(
            valid,
            Source::Github {
                owner: GithubName::new("rust-lang").unwrap(),
                repo: GithubName::new("cargo").unwrap(),
                reference: None,
            }
        );

        let invalid = [
            ("", "repo"),
            ("owner", ""),
            (".", "repo"),
            ("owner", "."),
            ("..", "repo"),
            ("owner", ".."),
            ("ow/ner", "repo"),
            ("owner", "re po"),
        ];
        for (owner, repo) in invalid {
            assert!(
                Source::github(owner, repo, None).is_err(),
                "expected error for: {owner}/{repo}"
            );
        }
    }

    #[test]
    fn valid_github_name_accepts_exactly_the_name_alphabet() {
        for byte in 0..128u8 {
            let c = char::from(byte);
            let in_alphabet = c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_');
            assert_eq!(
                valid_github_name(&format!("a{c}b")),
                in_alphabet,
                "embedded {c:?}"
            );
            assert_eq!(
                valid_github_name(&c.to_string()),
                in_alphabet && c != '.',
                "single {c:?}"
            );
        }
        assert!(!valid_github_name("a\u{e9}"));

        for accepted in ["a", ".a", "a.", "ab", "..a", "a..", "...", ".-"] {
            assert!(valid_github_name(accepted), "{accepted:?}");
        }
        for rejected in ["", ".", ".."] {
            assert!(!valid_github_name(rejected), "{rejected:?}");
        }
    }
}
