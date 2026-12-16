use std::ffi::OsStr;
use std::path::PathBuf;
use std::str::FromStr;

use crate::core::error::DomainError;
use crate::core::github::{GitRef, GithubName, GithubOwner, parse_github_url};
use crate::core::policy::ExcludePatterns;

/// Ingestion source location.
///
/// A repository name cannot replace the owner of a GitHub source, even through a mutable match:
///
/// ```compile_fail,E0308
/// use codefeed::{GithubName, Source};
///
/// let mut source = Source::github("rust-lang", "cargo", None).unwrap();
/// if let Source::Github { owner, .. } = &mut source {
///     *owner = GithubName::new("not_an_owner").unwrap();
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Local filesystem directory.
    Local(PathBuf),
    /// Public or authenticated GitHub repository.
    #[non_exhaustive]
    Github {
        /// Repository owner (user or organization).
        owner: GithubOwner,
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
    /// Returns [`DomainError::InvalidSource`] if `owner` or `repo` fails the validation of
    /// [`GithubOwner::new`] or [`GithubName::new`], respectively.
    pub fn github(
        owner: impl Into<String>,
        repo: impl Into<String>,
        reference: Option<GitRef>,
    ) -> Result<Self, DomainError> {
        Ok(Self::Github {
            owner: GithubOwner::new(owner)?,
            repo: GithubName::new(repo)?,
            reference,
        })
    }

    /// Parses an OS-native string argument into a [`Source`].
    pub(super) fn parse_os(value: &OsStr) -> Result<Self, DomainError> {
        // URL syntax and accepted identifiers are ASCII. Keep the original OS string for local paths.
        match parse_github_url(&value.to_string_lossy())? {
            Some((owner, repo)) => Ok(Self::Github {
                owner,
                repo,
                reference: None,
            }),
            None => Ok(Self::Local(value.into())),
        }
    }

    /// Returns a new `Source` instance with the specified Git revision reference.
    ///
    /// # Examples
    ///
    /// ```
    /// use codefeed::{GitRef, Source};
    ///
    /// let reference = Box::<str>::from(" main ");
    /// let git_ref = GitRef::new(reference.clone())?;
    /// assert_eq!(&*git_ref, "main");
    ///
    /// let source = Source::github("owner", "repo", None)?;
    /// assert_eq!(
    ///     source.with_reference(Some(reference))?,
    ///     Source::github("owner", "repo", Some(git_ref))?,
    /// );
    /// # Ok::<(), codefeed::DomainError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `reference` is [`Some`] when called on a [`Source::Local`] variant,
    /// or if the reference string is empty, only whitespace, `.`, or `..`.
    pub fn with_reference(self, reference: Option<impl Into<String>>) -> Result<Self, DomainError> {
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

impl FromStr for Source {
    type Err = DomainError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse_os(value.as_ref())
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

    use crate::core::policy::{GITHUB_NAME_MAX_LEN, GITHUB_OWNER_MAX_LEN};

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
            ("https://github.com/owner/repo", "owner", "repo"),
            ("https://github.com/owner/repo.git", "owner", "repo"),
            (
                "https://github.com/m--m/check-backlinks",
                "m--m",
                "check-backlinks",
            ),
            ("https://github.com/e-/abcde", "e-", "abcde"),
            ("https://github.com/-/test", "-", "test"),
            ("https://github.com/owner/.github", "owner", ".github"),
            ("https://github.com:443/owner/repo", "owner", "repo"),
            ("HTTPS://github.com/owner/repo", "owner", "repo"),
            ("Https://GitHub.com/owner/repo", "owner", "repo"),
        ];
        for (url, expected_owner, expected_repo) in cases {
            assert_eq!(
                url.parse::<Source>()?,
                Source::github(expected_owner, expected_repo, None)?,
                "{url}"
            );
            let Some((owner, repo)) = parse_github_url(url)? else {
                panic!("expected GitHub URL: {url}");
            };
            assert_eq!(&*owner, expected_owner, "{url}");
            assert_eq!(&*repo, expected_repo, "{url}");
        }

        for path in [
            "local/path",
            "./cache://repo",
            "./://repo",
            "/tmp/cache://repo",
        ] {
            assert_eq!(parse_github_url(path)?, None);
            assert_eq!(path.parse::<Source>()?, Source::Local(PathBuf::from(path)));
        }
        #[cfg(windows)]
        assert_eq!(
            "C://cache/repo".parse::<Source>()?,
            Source::Local(PathBuf::from("C://cache/repo"))
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn non_unicode_os_source_still_checks_the_scheme() -> Result<(), DomainError> {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        let source = |prefix: &str| {
            let units: Vec<_> = prefix.encode_utf16().chain([0xD800]).collect();
            OsString::from_wide(&units)
        };
        assert!(matches!(
            Source::parse_os(&source("cache://repo")),
            Err(DomainError::UnsupportedSource(_))
        ));
        let drive_path = source("C://cache/repo");
        assert_eq!(
            Source::parse_os(&drive_path)?,
            Source::Local(PathBuf::from(drive_path))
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
            "file:///tmp/repo",
            "htps://github.com/owner/repo",
            "https://notgithub.com/a/b",
        ] {
            assert!(
                matches!(
                    url.parse::<Source>(),
                    Err(DomainError::UnsupportedSource(_))
                ),
                "expected unsupported source for Source::from_str({url})"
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
            "://github.com/owner/repo",
            "https://github.com:/owner/repo",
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
            "https://github.com/owner/repo.git.git",
            "https://github.com/owner/repo?tab=readme",
            "https://github.com/owner/repo?",
            "https://github.com/owner/repo#readme",
            "https://github.com/owner/repo#",
            "https://github.com?tab=readme",
            "https:///owner/repo",
            "https://github.com/a/b/c",
            "https://github.com/-owner_octo/repo",
            "https://github.com/owner-_octo/repo",
        ] {
            assert!(
                matches!(url.parse::<Source>(), Err(DomainError::InvalidSource(_))),
                "expected invalid source for Source::from_str({url})"
            );
            assert!(
                matches!(parse_github_url(url), Err(DomainError::InvalidSource(_))),
                "expected invalid source for parse_github_url({url})"
            );
        }

        for url in [
            "https://tok@github.com/owner/repo",
            "https://tok@github.com:abc/owner/repo",
            "https://user:tok?part@github.com/owner/repo",
            "https://user:tok#part@github.com/owner/repo",
            "://user:tok@github.com/owner/repo",
        ] {
            let Err(error) = url.parse::<Source>() else {
                panic!("expected error for: {url}");
            };
            let message = error.to_string();
            assert!(!message.contains("tok"), "credentials leaked: {message}");
        }

        let err = parse_github_url("https://github.com:99999/o/r\x1b[2J").unwrap_err();
        let rendered = err.to_string();
        assert!(!rendered.contains('\x1b'), "ESC leaked: {rendered:?}");
        assert_eq!(rendered, "invalid source: repository URL port must be 443");
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "combined identifier validation and alphabet table"
    )]
    fn source_github_constructor_validates_identifiers() {
        let valid = Source::github("rust-lang", "cargo", None).unwrap();
        assert_eq!(
            valid,
            Source::Github {
                owner: GithubOwner::new("rust-lang").unwrap(),
                repo: GithubName::new("cargo").unwrap(),
                reference: None,
            }
        );
        assert!(Source::github("owner", ".github", None).is_ok());

        let max_owner = "a".repeat(GITHUB_OWNER_MAX_LEN);
        let over_owner = "a".repeat(GITHUB_OWNER_MAX_LEN + 1);
        let max_managed_owner =
            format!("{}_octo", "a".repeat(GITHUB_OWNER_MAX_LEN - "_octo".len()));
        let over_managed_owner = format!("a{max_managed_owner}");
        let max_repo = "r".repeat(GITHUB_NAME_MAX_LEN);
        let over_repo = "r".repeat(GITHUB_NAME_MAX_LEN + 1);
        assert!(Source::github(max_owner, max_repo, None).is_ok());
        assert!(Source::github(max_managed_owner, "repo", None).is_ok());

        let invalid = [
            ("", "repo"),
            ("owner", ""),
            (".", "repo"),
            ("owner", "."),
            ("..", "repo"),
            ("owner", ".."),
            ("owner", ".git"),
            ("owner", "repo.git"),
            ("ow/ner", "repo"),
            ("owner", "re po"),
            ("-owner_octo", "repo"),
            ("own.er", "repo"),
            ("_octo", "repo"),
            ("owner_", "repo"),
            ("owner-_octo", "repo"),
            ("owner_oc-to", "repo"),
            ("owner_oc_to", "repo"),
            (&over_owner, "repo"),
            (&over_managed_owner, "repo"),
            ("owner", &over_repo),
        ];
        for (owner, repo) in invalid {
            assert!(
                matches!(
                    Source::github(owner, repo, None),
                    Err(DomainError::InvalidSource(_))
                ),
                "expected error for: {owner}/{repo}"
            );
        }

        for owner in ["mona-cat_oct", "mona-cat_octo", "mona-cat_octo1234"] {
            let source = Source::github(owner, "project", None).unwrap();
            assert_eq!(
                format!("https://github.com/{owner}/project")
                    .parse::<Source>()
                    .unwrap(),
                source
            );
        }
        for owner in [
            "mona-cat_x",
            "mona-cat_oc",
            "mona-cat_octo12345",
            "mona--cat_octo",
        ] {
            assert!(
                matches!(GithubOwner::new(owner), Err(DomainError::InvalidSource(_))),
                "{owner}"
            );
            assert!(
                matches!(
                    format!("https://github.com/{owner}/project").parse::<Source>(),
                    Err(DomainError::InvalidSource(_))
                ),
                "{owner}"
            );
        }

        for byte in 0..128u8 {
            let c = char::from(byte);
            let in_alphabet = c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_');
            assert_eq!(
                GithubName::new(format!("a{c}b")).is_ok(),
                in_alphabet,
                "embedded {c:?}"
            );
            assert_eq!(
                GithubName::new(c.to_string()).is_ok(),
                in_alphabet && c != '.',
                "single {c:?}"
            );
        }
        assert!(GithubName::new("a\u{e9}").is_err());

        for accepted in [
            "a",
            ".a",
            ".github",
            "a.",
            "ab",
            "..a",
            "a..",
            "...",
            ".-",
            &"x".repeat(GITHUB_NAME_MAX_LEN),
        ] {
            assert!(GithubName::new(accepted).is_ok(), "{accepted:?}");
        }
        for rejected in ["", ".", "..", ".git", &"x".repeat(GITHUB_NAME_MAX_LEN + 1)] {
            assert!(GithubName::new(rejected).is_err(), "{rejected:?}");
        }
    }
}
