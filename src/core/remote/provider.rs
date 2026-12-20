//! Per-provider protocol constants: token environment variables, API base URL, and API headers.

use crate::core::source::RemoteProvider;

const GITHUB_TOKEN_ENV_VARS: [&str; 2] = ["GITHUB_TOKEN", "GH_TOKEN"];
const GITLAB_TOKEN_ENV_VARS: [&str; 2] = ["GITLAB_TOKEN", "GL_TOKEN"];
const CODEBERG_TOKEN_ENV_VARS: [&str; 1] = ["CODEBERG_TOKEN"];

const GITHUB_API_BASE_URL: &str = "https://api.github.com";
const GITHUB_API_VERSION: &str = "2022-11-28";
const GITLAB_API_BASE_URL: &str = "https://gitlab.com/api/v4";
const CODEBERG_API_BASE_URL: &str = "https://codeberg.org/api/v1";

pub(super) struct ProviderProtocol {
    token_env_vars: &'static [&'static str],
    api_base_url: &'static str,
    pub(super) api_headers: &'static [(&'static str, &'static str)],
}

const GITHUB_PROTOCOL: ProviderProtocol = ProviderProtocol {
    token_env_vars: &GITHUB_TOKEN_ENV_VARS,
    api_base_url: GITHUB_API_BASE_URL,
    api_headers: &[("X-Github-Api-Version", GITHUB_API_VERSION)],
};

const GITLAB_PROTOCOL: ProviderProtocol = ProviderProtocol {
    token_env_vars: &GITLAB_TOKEN_ENV_VARS,
    api_base_url: GITLAB_API_BASE_URL,
    api_headers: &[],
};

const CODEBERG_PROTOCOL: ProviderProtocol = ProviderProtocol {
    token_env_vars: &CODEBERG_TOKEN_ENV_VARS,
    api_base_url: CODEBERG_API_BASE_URL,
    api_headers: &[],
};

pub(super) const fn protocol(provider: RemoteProvider) -> &'static ProviderProtocol {
    match provider {
        RemoteProvider::Github => &GITHUB_PROTOCOL,
        RemoteProvider::Gitlab => &GITLAB_PROTOCOL,
        RemoteProvider::Codeberg => &CODEBERG_PROTOCOL,
    }
}

/// Environment variable names searched for a token, in priority order.
#[must_use]
pub(crate) const fn token_env_vars(provider: RemoteProvider) -> &'static [&'static str] {
    protocol(provider).token_env_vars
}

/// Default API base URL for `provider`.
#[must_use]
pub(crate) const fn api_base_url(provider: RemoteProvider) -> &'static str {
    protocol(provider).api_base_url
}
