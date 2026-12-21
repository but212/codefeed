//! Input source parsing and validated GitHub/GitLab/Codeberg repository identifiers.

use std::ffi::OsStr;
use std::fmt::{Display, Formatter, Result as FmtResult};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::core::error::DomainError;

const GITHUB_TOKEN_ENV_VARS: [&str; 2] = ["GITHUB_TOKEN", "GH_TOKEN"];
const GITLAB_TOKEN_ENV_VARS: [&str; 2] = ["GITLAB_TOKEN", "GL_TOKEN"];
const CODEBERG_TOKEN_ENV_VARS: [&str; 1] = ["CODEBERG_TOKEN"];

const GITHUB_API_BASE_URL: &str = "https://api.github.com";
const GITHUB_API_VERSION: &str = "2022-11-28";
const GITLAB_API_BASE_URL: &str = "https://gitlab.com/api/v4";
const CODEBERG_API_BASE_URL: &str = "https://codeberg.org/api/v1";

struct ProviderSpec {
    label: &'static str,
    web_host: &'static str,
    token_env_vars: &'static [&'static str],
    api_base_url: &'static str,
    api_headers: &'static [(&'static str, &'static str)],
}

const GITHUB_SPEC: ProviderSpec = ProviderSpec {
    label: "GitHub",
    web_host: "github.com",
    token_env_vars: &GITHUB_TOKEN_ENV_VARS,
    api_base_url: GITHUB_API_BASE_URL,
    api_headers: &[("X-Github-Api-Version", GITHUB_API_VERSION)],
};

const GITLAB_SPEC: ProviderSpec = ProviderSpec {
    label: "GitLab",
    web_host: "gitlab.com",
    token_env_vars: &GITLAB_TOKEN_ENV_VARS,
    api_base_url: GITLAB_API_BASE_URL,
    api_headers: &[],
};

const CODEBERG_SPEC: ProviderSpec = ProviderSpec {
    label: "Codeberg",
    web_host: "codeberg.org",
    token_env_vars: &CODEBERG_TOKEN_ENV_VARS,
    api_base_url: CODEBERG_API_BASE_URL,
    api_headers: &[],
};

/// Remote hosting provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteProvider {
    Github,
    Gitlab,
    Codeberg,
}

impl RemoteProvider {
    const fn spec(self) -> &'static ProviderSpec {
        match self {
            Self::Github => &GITHUB_SPEC,
            Self::Gitlab => &GITLAB_SPEC,
            Self::Codeberg => &CODEBERG_SPEC,
        }
    }

    /// Display name used in warnings and diagnostics.
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        self.spec().label
    }

    /// Default public web host for this provider.
    #[must_use]
    pub(crate) const fn web_host(self) -> &'static str {
        self.spec().web_host
    }

    /// Default API base URL for this provider.
    #[must_use]
    pub(crate) const fn api_base_url(self) -> &'static str {
        self.spec().api_base_url
    }

    /// Environment variable names searched for a token, in priority order.
    #[must_use]
    pub(crate) const fn token_env_vars(self) -> &'static [&'static str] {
        self.spec().token_env_vars
    }

    /// API headers sent to this provider's trusted origin (I-06).
    #[must_use]
    pub(crate) const fn api_headers(self) -> &'static [(&'static str, &'static str)] {
        self.spec().api_headers
    }

    /// Resolves a host name (case-insensitively) to its supported [`RemoteProvider`].
    #[must_use]
    fn from_web_host(host: &str) -> Option<Self> {
        [Self::Github, Self::Gitlab, Self::Codeberg]
            .into_iter()
            .find(|provider| host.eq_ignore_ascii_case(provider.web_host()))
    }
}

/// Validated relative directory subpath for structural root scoping (`I-07`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Subpath(String);

impl Subpath {
    /// Creates a validated relative subpath, collapsing empty and `.` segments (including trailing `/`).
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `value` is empty, whitespace-only, absolute
    /// (starts with `/`), contains `\`, NUL, or ASCII control characters, or contains `..`
    /// segments.
    pub fn new(value: impl Into<String>) -> Result<Self, DomainError> {
        let raw = value.into();
        if raw.starts_with('/') || raw.contains('\\') || raw.bytes().any(|b| b < 0x20 || b == 0x7F)
        {
            return Err(DomainError::invalid_source(
                "--path must be a relative slash-separated path without control characters",
            ));
        }
        let mut segments = Vec::new();
        for seg in raw.split('/') {
            if seg == ".." {
                return Err(DomainError::invalid_source("invalid --path subpath"));
            }
            if !seg.is_empty() && seg != "." {
                segments.push(seg);
            }
        }
        if segments.is_empty() || segments.iter().all(|seg| seg.trim_ascii().is_empty()) {
            return Err(DomainError::invalid_source("invalid --path subpath"));
        }
        let normalized_len =
            segments.iter().map(|seg| seg.len()).sum::<usize>() + segments.len() - 1;
        if normalized_len == raw.len() {
            Ok(Self(raw))
        } else {
            Ok(Self(segments.join("/")))
        }
    }
}

macro_rules! impl_str_newtype {
    ($($ty:ident),+ $(,)?) => {
        $(
            impl Deref for $ty {
                type Target = str;

                fn deref(&self) -> &Self::Target {
                    &self.0
                }
            }

            impl Display for $ty {
                fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
                    f.write_str(&self.0)
                }
            }
        )+
    };
}

const GIT_URL_SUFFIX: &str = ".git";
const UNSUPPORTED_SCHEME_MESSAGE: &str =
    "only local paths and public HTTPS GitHub/GitLab/Codeberg URLs are supported";
const UNSUPPORTED_REMOTE_URL_MESSAGE: &str = "only https://github.com/<owner>/<repo>, https://gitlab.com/<namespace>/<repo>, and https://codeberg.org/<owner>/<repo> are supported";

/// Returns `true` when `value` is a non-empty URL path segment without `.`/`..`,
/// delimiters (`/`, `\`, `?`, `#`, `%`), whitespace, or ASCII control characters.
fn is_url_path_segment(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && !value
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7F || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'%'))
}

/// Validates a single URL path segment, returning `DomainError::InvalidSource` on failure.
fn validate_url_segment(
    value: impl Into<String>,
    err_msg: &'static str,
) -> Result<String, DomainError> {
    let string = value.into();
    if !is_url_path_segment(&string) {
        return Err(DomainError::invalid_source(err_msg));
    }
    Ok(string)
}

/// Validated single URL path segment identifying a repository name or owner on remote providers.
///
/// Unifies the former distinct `RepoName`/`RepoOwner` newtypes (identical validation and internal
/// representation); the two constructors preserve their tailored error messages.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UrlSegment(String);

impl UrlSegment {
    /// Creates a validated repository-name segment.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `value` is empty, `.`, or `..`,
    /// or contains URL path delimiters (`/`, `\`, `?`, `#`, `%`), whitespace, or control characters.
    pub fn repo_name(value: impl Into<String>) -> Result<Self, DomainError> {
        validate_url_segment(value, "invalid repository name").map(Self)
    }

    /// Creates a validated repository-owner segment.
    ///
    /// # Examples
    ///
    /// ```
    /// use codefeed::UrlSegment;
    ///
    /// assert_eq!(&*UrlSegment::repo_owner("rust-lang")?, "rust-lang");
    /// assert_eq!(&*UrlSegment::repo_owner("mona-cat_octo")?, "mona-cat_octo");
    /// assert!(UrlSegment::repo_owner("bad/owner").is_err());
    /// # Ok::<(), codefeed::DomainError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `value` is empty, `.`, or `..`,
    /// or contains URL path delimiters (`/`, `\`, `?`, `#`, `%`), whitespace, or control characters.
    pub fn repo_owner(value: impl Into<String>) -> Result<Self, DomainError> {
        validate_url_segment(value, "invalid repository owner name").map(Self)
    }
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
    pub fn new(value: impl Into<String>) -> Result<Self, DomainError> {
        let value = value.into();
        let trimmed = value.trim_ascii();
        if trimmed.is_empty() {
            return Err(DomainError::invalid_source("--ref cannot be empty"));
        }
        if trimmed == "." || trimmed == ".." {
            return Err(DomainError::invalid_source("--ref cannot be '.' or '..'"));
        }
        if trimmed.len() == value.len() {
            Ok(Self(value))
        } else {
            Ok(Self(trimmed.to_owned()))
        }
    }
}

/// Validated GitLab user, group, or nested subgroup namespace (`group` or `group/subgroup`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitlabNamespace(String);

impl GitlabNamespace {
    /// Creates a validated GitLab namespace path (one or more `/`-separated segments).
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `value` is empty,
    /// or any segment is empty, `.`, `..`, or contains URL path delimiters, whitespace, or control characters.
    pub fn new(value: impl Into<String>) -> Result<Self, DomainError> {
        let namespace = value.into();
        if namespace.is_empty() || !namespace.split('/').all(is_url_path_segment) {
            return Err(DomainError::invalid_source("invalid GitLab namespace"));
        }
        Ok(Self(namespace))
    }
}

impl_str_newtype!(Subpath, UrlSegment, GitlabNamespace, GitRef);

/// Classifies and parses a remote URL into a validated [`Source`].
///
/// Returns `Ok(None)` for Windows absolute paths or when `value` starts with neither
/// `git@` nor a URL scheme followed by `://`. A leading `://` is a malformed URL,
/// not a local path.
fn parse_remote_url(value: &str) -> Result<Option<Source>, DomainError> {
    if value
        .as_bytes()
        .get(..4)
        .is_some_and(|h| h.eq_ignore_ascii_case(b"git@"))
    {
        return Err(DomainError::unsupported_source(UNSUPPORTED_SCHEME_MESSAGE));
    }
    // A drive-absolute Windows path can begin with a letter followed by `://`.
    if cfg!(windows) && Path::new(value).is_absolute() {
        return Ok(None);
    }
    let Some((scheme, remainder)) = value.split_once("://") else {
        return Ok(None);
    };
    let Some((first, rest)) = scheme.as_bytes().split_first() else {
        return Err(DomainError::invalid_source(
            "repository URL is missing a scheme",
        ));
    };
    if !scheme.eq_ignore_ascii_case("https") {
        if !first.is_ascii_alphabetic()
            || !rest
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return Ok(None);
        }
        let message = if scheme.eq_ignore_ascii_case("ssh") {
            UNSUPPORTED_SCHEME_MESSAGE
        } else {
            UNSUPPORTED_REMOTE_URL_MESSAGE
        };
        return Err(DomainError::unsupported_source(message));
    }

    parse_https_remote_url(remainder).map(Some)
}

fn parse_https_remote_url(remainder: &str) -> Result<Source, DomainError> {
    let (authority, rest) = remainder
        .find(['/', '?', '#'])
        .map_or((remainder, ""), |idx| {
            (&remainder[..idx], &remainder[idx..])
        });
    // Never echo a malformed URL: a misplaced delimiter can hide credentials from this check.
    if authority.is_empty() {
        return Err(DomainError::invalid_source(
            "repository URL is missing a host",
        ));
    }
    if authority.contains('@') {
        return Err(DomainError::invalid_source(
            "repository URLs cannot contain credentials",
        ));
    }
    let host = match authority.split_once(':') {
        Some((host, port)) => {
            if port != "443" {
                return Err(DomainError::invalid_source(
                    "repository URL port must be 443",
                ));
            }
            host
        }
        None => authority,
    };
    let Some(provider) = RemoteProvider::from_web_host(host) else {
        return Err(DomainError::unsupported_source(
            UNSUPPORTED_REMOTE_URL_MESSAGE,
        ));
    };
    if rest.contains(['?', '#']) {
        return Err(DomainError::invalid_source(
            "repository URLs cannot contain a query or fragment",
        ));
    }

    let host_ctor = match provider {
        RemoteProvider::Github => RemoteHost::Github,
        RemoteProvider::Codeberg => RemoteHost::Codeberg,
        RemoteProvider::Gitlab => {
            let parts: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
            let Some((repo_segment, ns_parts)) =
                parts.split_last().filter(|(_, ns)| !ns.is_empty())
            else {
                return Err(DomainError::invalid_source(
                    "expected https://gitlab.com/<namespace>/<repo>",
                ));
            };
            if ns_parts.contains(&"-") {
                return Err(DomainError::invalid_source(
                    "GitLab web paths containing '/-/' are not supported",
                ));
            }
            let namespace = ns_parts.join("/");
            let repo = repo_segment
                .strip_suffix(GIT_URL_SUFFIX)
                .unwrap_or(repo_segment);
            return Source::gitlab(namespace, repo, None);
        }
    };
    let mut parts = rest.split('/').filter(|part| !part.is_empty());
    let (Some(owner), Some(repo_segment), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(DomainError::invalid_source(format!(
            "expected https://{}/<owner>/<repo>",
            provider.web_host()
        )));
    };
    let repo = repo_segment
        .strip_suffix(GIT_URL_SUFFIX)
        .unwrap_or(repo_segment);
    Ok(Source::Remote(RemoteSource {
        host: host_ctor(UrlSegment::repo_owner(owner)?),
        repo: UrlSegment::repo_name(repo)?,
        reference: None,
    }))
}

/// Remote Git repository coordinates: hosting provider, repository name, and optional revision.
///
/// The `host` variant selects the provider and carries the validated owner/namespace segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSource {
    /// Hosting provider and the validated segment identifying the owner or namespace.
    pub host: RemoteHost,
    /// Repository name.
    pub repo: UrlSegment,
    /// Optional branch, tag, or commit SHA.
    pub reference: Option<GitRef>,
}

/// Remote hosting provider identity and the segment type identifying the repository location on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteHost {
    /// GitHub owner (user or organization).
    Github(UrlSegment),
    /// GitLab namespace (`group` or `group/subgroup/...`).
    Gitlab(GitlabNamespace),
    /// Codeberg owner (user or organization).
    Codeberg(UrlSegment),
}

impl RemoteSource {
    /// Hosting provider corresponding to this source.
    #[must_use]
    pub(crate) const fn provider(&self) -> RemoteProvider {
        match &self.host {
            RemoteHost::Github(_) => RemoteProvider::Github,
            RemoteHost::Gitlab(_) => RemoteProvider::Gitlab,
            RemoteHost::Codeberg(_) => RemoteProvider::Codeberg,
        }
    }

    /// Canonical public web URL for this repository, used as the digest label for remote sources.
    #[must_use]
    pub(crate) fn repo_url(&self) -> String {
        let (owner, repo): (&str, &UrlSegment) = match &self.host {
            RemoteHost::Github(owner) | RemoteHost::Codeberg(owner) => (owner, &self.repo),
            RemoteHost::Gitlab(namespace) => (namespace, &self.repo),
        };
        format!("https://{}/{owner}/{repo}", self.provider().web_host())
    }
}

/// Ingestion source location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Local filesystem directory.
    Local(PathBuf),
    /// Public or authenticated remote Git repository.
    Remote(RemoteSource),
}

impl Source {
    /// Creates a new validated GitHub [`RemoteSource`] wrapped in [`Source::Remote`].
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `owner` or `repo` fails the validation of
    /// [`UrlSegment::repo_owner`] or [`UrlSegment::repo_name`], respectively.
    pub fn github(
        owner: impl Into<String>,
        repo: impl Into<String>,
        reference: Option<GitRef>,
    ) -> Result<Self, DomainError> {
        Ok(Self::Remote(RemoteSource {
            host: RemoteHost::Github(UrlSegment::repo_owner(owner)?),
            repo: UrlSegment::repo_name(repo)?,
            reference,
        }))
    }

    /// Creates a new validated GitLab [`RemoteSource`] wrapped in [`Source::Remote`].
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `namespace` or `repo` fails the validation of
    /// [`GitlabNamespace::new`] or [`UrlSegment::repo_name`], respectively.
    pub fn gitlab(
        namespace: impl Into<String>,
        repo: impl Into<String>,
        reference: Option<GitRef>,
    ) -> Result<Self, DomainError> {
        Ok(Self::Remote(RemoteSource {
            host: RemoteHost::Gitlab(GitlabNamespace::new(namespace)?),
            repo: UrlSegment::repo_name(repo)?,
            reference,
        }))
    }

    /// Creates a new validated Codeberg [`RemoteSource`] wrapped in [`Source::Remote`].
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `owner` or `repo` fails the validation of
    /// [`UrlSegment::repo_owner`] or [`UrlSegment::repo_name`], respectively.
    pub fn codeberg(
        owner: impl Into<String>,
        repo: impl Into<String>,
        reference: Option<GitRef>,
    ) -> Result<Self, DomainError> {
        Ok(Self::Remote(RemoteSource {
            host: RemoteHost::Codeberg(UrlSegment::repo_owner(owner)?),
            repo: UrlSegment::repo_name(repo)?,
            reference,
        }))
    }

    /// Parses an OS-native string argument into a [`Source`].
    pub(super) fn parse_os(value: &OsStr) -> Result<Self, DomainError> {
        let Some(utf8) = value.to_str() else {
            // Non-UTF-8 inputs cannot form valid remote URLs, but still reject URL-like schemes.
            if parse_remote_url(&value.to_string_lossy())?.is_some() {
                return Err(DomainError::invalid_source(
                    "repository URL must be valid utf-8",
                ));
            }
            return Ok(Self::Local(value.into()));
        };
        Ok(parse_remote_url(utf8)?.unwrap_or_else(|| Self::Local(value.into())))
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
        let parse_ref = |r: Option<_>| r.map(GitRef::new).transpose();
        match self {
            Self::Local(_) => {
                if reference.is_some() {
                    Err(DomainError::invalid_source(
                        "--ref is only valid for remote sources",
                    ))
                } else {
                    Ok(self)
                }
            }
            Self::Remote(mut remote) => {
                remote.reference = parse_ref(reference)?;
                Ok(Self::Remote(remote))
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

        let owned_trimmed = GitRef::new(String::from("  dév\t")).unwrap();
        assert_eq!(&*owned_trimmed, "dév");

        assert!(GitRef::new("").is_err());
        assert!(GitRef::new("   ").is_err());
        assert!(GitRef::new("\t\n").is_err());
        assert!(
            matches!(GitRef::new("."), Err(DomainError::InvalidSource(m)) if m.contains("--ref cannot be '.' or '..'"))
        );
        assert!(
            matches!(GitRef::new(".."), Err(DomainError::InvalidSource(m)) if m.contains("--ref cannot be '.' or '..'"))
        );

        let mut padded = String::from("  main");
        padded.push_str(&" ".repeat(64 * 1024));
        let reference = GitRef::new(padded).unwrap();
        assert_eq!(&*reference, "main");
        assert_eq!(reference.0.capacity(), String::from("main").capacity());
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
            matches!(local_err, DomainError::InvalidSource(msg) if msg.contains("--ref is only valid for remote sources"))
        );

        let local_empty_err = local.with_reference(Some("")).unwrap_err();
        assert!(
            matches!(local_empty_err, DomainError::InvalidSource(msg) if msg.contains("--ref is only valid for remote sources"))
        );

        let gh_empty_err = gh.with_reference(Some("")).unwrap_err();
        assert!(
            matches!(gh_empty_err, DomainError::InvalidSource(msg) if msg.contains("--ref cannot be empty"))
        );
    }

    #[test]
    fn parses_public_github_repository_and_local_paths() -> Result<(), Box<dyn std::error::Error>> {
        let name = UrlSegment::repo_name("codefeed-2.0")?;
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
        }

        let gitlab_cases = [
            ("https://gitlab.com/group/repo", "group", "repo"),
            ("https://gitlab.com/group/repo.git", "group", "repo"),
            (
                "https://gitlab.com/group/subgroup/repo",
                "group/subgroup",
                "repo",
            ),
            ("https://gitlab.com/a/b/c/d/repo.git", "a/b/c/d", "repo"),
            ("https://gitlab.com:443/group/repo", "group", "repo"),
            ("HTTPS://GitLab.com/group/repo", "group", "repo"),
            ("https://gitlab.com/group/-", "group", "-"),
            ("https://gitlab.com/group/-.git", "group", "-"),
        ];
        for (url, expected_ns, expected_repo) in gitlab_cases {
            assert_eq!(
                url.parse::<Source>()?,
                Source::gitlab(expected_ns, expected_repo, None)?,
                "{url}"
            );
        }

        let codeberg_cases = [
            ("https://codeberg.org/owner/repo", "owner", "repo"),
            ("https://codeberg.org/owner/repo.git", "owner", "repo"),
            ("https://codeberg.org/owner/repo/", "owner", "repo"),
            ("https://codeberg.org:443/owner/repo", "owner", "repo"),
            ("HTTPS://Codeberg.org/owner/repo", "owner", "repo"),
        ];
        for (url, expected_owner, expected_repo) in codeberg_cases {
            assert_eq!(
                url.parse::<Source>()?,
                Source::codeberg(expected_owner, expected_repo, None)?,
                "{url}"
            );
        }

        for path in [
            "local/path",
            "./cache://repo",
            "./://repo",
            "/tmp/cache://repo",
        ] {
            assert_eq!(parse_remote_url(path)?, None);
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
        assert!(matches!(
            Source::parse_os(&source("https://github.com/owner/repo")),
            Err(DomainError::InvalidSource(_))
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
            "https://github.com/owner/repo?tab=readme",
            "https://github.com/owner/repo?",
            "https://github.com/owner/repo#readme",
            "https://github.com/owner/repo#",
            "https://github.com?tab=readme",
            "https:///owner/repo",
            "https://github.com/a/b/c",
            "https://gitlab.com/only-group",
            "https://gitlab.com/group/repo/-/tree/main",
            "https://gitlab.com/group/-/repo",
            "https://gitlab.com/group/repo?plain=1",
            "https://gitlab.com/group/repo#L1",
            "https://gitlab.com/group/.git",
            "https://codeberg.org/only-owner",
            "https://codeberg.org/a/b/c",
            "https://codeberg.org/owner/repo?tab=readme",
            "https://codeberg.org/owner/repo#readme",
            "https://codeberg.org/owner/.git",
            "https://codeberg.org:8080/owner/repo",
        ] {
            assert!(
                matches!(url.parse::<Source>(), Err(DomainError::InvalidSource(_))),
                "expected invalid source for Source::from_str({url})"
            );
        }

        // Deeply nested GitLab subgroup namespaces are accepted without an artificial depth cap.
        let deep_ns = format!("https://gitlab.com/{}/repo", vec!["g"; 25].join("/"));
        assert!(deep_ns.parse::<Source>().is_ok());

        for url in [
            "https://tok@github.com/owner/repo",
            "https://tok@github.com:abc/owner/repo",
            "https://user:tok?part@github.com/owner/repo",
            "https://user:tok#part@github.com/owner/repo",
            "://user:tok@github.com/owner/repo",
            "https://tok@gitlab.com/group/repo",
        ] {
            let Err(error) = url.parse::<Source>() else {
                panic!("expected error for: {url}");
            };
            let message = error.to_string();
            assert!(!message.contains("tok"), "credentials leaked: {message}");
        }

        let err = parse_remote_url("https://github.com:99999/o/r\x1b[2J").unwrap_err();
        let rendered = err.to_string();
        assert!(!rendered.contains('\x1b'), "ESC leaked: {rendered:?}");
        assert_eq!(rendered, "invalid source: repository URL port must be 443");
    }

    #[test]
    fn source_github_constructor_validates_identifiers() {
        let valid = Source::github("rust-lang", "cargo", None).unwrap();
        assert_eq!(
            valid,
            Source::Remote(RemoteSource {
                host: RemoteHost::Github(UrlSegment::repo_owner("rust-lang").unwrap()),
                repo: UrlSegment::repo_name("cargo").unwrap(),
                reference: None,
            })
        );
        assert!(Source::github("owner", ".github", None).is_ok());

        // Length and shortcode policies are not hardcoded on the client; only URL path safety is enforced.
        let long_owner = "a".repeat(64);
        let long_repo = "r".repeat(150);
        assert!(Source::github(long_owner, long_repo, None).is_ok());
        assert!(Source::github("own.er", "repo", None).is_ok());
        assert!(Source::github("mona-cat_x", "repo", None).is_ok());
        assert!(Source::github("owner_oc-to", "repo", None).is_ok());
        assert!(Source::github("-foo--bar-", "repo", None).is_ok());

        let invalid = [
            ("", "repo"),
            ("owner", ""),
            (".", "repo"),
            ("owner", "."),
            ("..", "repo"),
            ("owner", ".."),
            ("ow/ner", "repo"),
            ("ow\\ner", "repo"),
            ("ow?ner", "repo"),
            ("ow#ner", "repo"),
            ("owner", "re po"),
            ("owner", "re\tpo"),
            ("owner\x00", "repo"),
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

        for owner in ["mona-cat_oct", "mona-cat_octo", "mona-cat_octo12345"] {
            let source = Source::github(owner, "project", None).unwrap();
            assert_eq!(
                format!("https://github.com/{owner}/project")
                    .parse::<Source>()
                    .unwrap(),
                source
            );
        }

        for byte in 0..128u8 {
            let c = char::from(byte);
            let url_safe =
                byte > 0x20 && byte != 0x7F && !matches!(byte, b'/' | b'\\' | b'?' | b'#' | b'%');
            assert_eq!(
                UrlSegment::repo_name(format!("a{c}b")).is_ok(),
                url_safe,
                "embedded {c:?}"
            );
            assert_eq!(
                UrlSegment::repo_name(c.to_string()).is_ok(),
                url_safe && c != '.',
                "single {c:?}"
            );
        }

        for accepted in [
            ".a",
            ".github",
            "a.",
            "ab",
            "..a",
            "a..",
            "...",
            ".-",
            ".git",
            &"x".repeat(150),
        ] {
            assert!(UrlSegment::repo_name(accepted).is_ok(), "{accepted:?}");
        }
        for rejected in ["", ".."] {
            assert!(UrlSegment::repo_name(rejected).is_err(), "{rejected:?}");
        }
    }

    #[test]
    fn subpath_validates_and_normalizes_segments() {
        assert_eq!(&*Subpath::new("crates/core").unwrap(), "crates/core");
        assert_eq!(&*Subpath::new("crates/core/").unwrap(), "crates/core");
        assert_eq!(&*Subpath::new("./crates//./core/").unwrap(), "crates/core");
        assert_eq!(&*Subpath::new("my dir/sub").unwrap(), "my dir/sub");
        assert_eq!(
            Subpath::new("a/b/c")
                .unwrap()
                .split('/')
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );

        let long = "a".repeat(5000);
        assert_eq!(&*Subpath::new(long.clone()).unwrap(), long);

        for rejected in [
            "",
            "   ",
            "/",
            ".",
            "./.",
            "..",
            "crates/../core",
            "crates/..",
            "a/../../b",
            "/crates/core",
            "crates\\core",
            "crates\0core",
            "crates\ncore",
            "crates\x7fcore",
        ] {
            assert!(Subpath::new(rejected).is_err(), "{rejected:?}");
        }
    }
}
