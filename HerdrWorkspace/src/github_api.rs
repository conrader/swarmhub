//! A small GitHub client for connected accounts (`github_auth`, `github_integration`).
//!
//! It uses `github_project`'s strict HTTP client: HTTPS only, no redirects, no retries, no proxy.
//! Replies are bounded, and errors are fixed words that never quote GitHub, a URL or a token.

use crate::github_project::{Repository, strict_client};
use reqwest::{Client, StatusCode, Url, header};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

const API: &str = "https://api.github.com/";
const WEB: &str = "https://github.com/";
const API_VERSION: &str = "2022-11-28";
const RESPONSE_LIMIT: usize = 4 * 1024 * 1024;
const PER_PAGE: usize = 100;
/// The most pages of repositories one listing reads, over all installations, and the most of installations.
const MAX_PAGES: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GitHubError {
    /// 401: the token itself was refused.
    Unauthorized,
    Forbidden,
    /// 404, or a redirect: the item moved, and a redirect is never followed.
    NotFound,
    RateLimited,
    Unavailable,
    Unreadable,
    /// 422 and the like: GitHub understood the request and did not accept it.
    Rejected,
}

impl GitHubError {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Unauthorized => "GitHub refused this account's sign-in. Reconnect it in Integrations.",
            Self::Forbidden => "GitHub denied this request.",
            Self::NotFound => "GitHub found nothing there, or this account cannot see it.",
            Self::RateLimited => "GitHub's rate limit was reached. Try again later.",
            Self::Unavailable => "GitHub could not be reached. Try again later.",
            Self::Unreadable => "GitHub sent a reply SwarmHub could not read.",
            Self::Rejected => "GitHub did not accept this request. Check its fields.",
        }
    }
}

/// How a write failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PostError {
    /// GitHub answered that it did not do it.
    Refused(GitHubError),
    /// No clear answer: GitHub may have done it, so it must not be tried again automatically.
    Unconfirmed,
}

#[derive(Debug, Deserialize)]
pub(crate) struct User {
    pub id: i64,
    pub login: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Repo {
    pub id: i64,
    pub full_name: String,
    #[serde(default)]
    pub private: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct RepoListing {
    pub repos: Vec<Repo>,
    /// More repositories exist than were read.
    pub truncated: bool,
}

#[derive(Deserialize)]
struct Installations {
    installations: Vec<Installation>,
}

#[derive(Deserialize)]
struct Installation {
    id: i64,
}

#[derive(Deserialize)]
struct InstallationRepos {
    repositories: Vec<Repo>,
}

#[derive(Clone)]
pub(crate) struct GitHubApi {
    http: Client,
    api: Url,
    web: Url,
}

impl GitHubApi {
    pub(crate) fn production() -> Self {
        static HTTP: std::sync::LazyLock<Client> =
            std::sync::LazyLock::new(|| strict_client(true).expect("fixed GitHub HTTP client"));
        Self {
            http: HTTP.clone(),
            api: Url::parse(API).expect("fixed GitHub API origin"),
            web: Url::parse(WEB).expect("fixed GitHub origin"),
        }
    }

    /// Both origins are one local server.
    #[cfg(test)]
    pub(crate) fn for_test(origin: &str) -> Self {
        let origin = Url::parse(origin).unwrap();
        Self { http: strict_client(false).unwrap(), api: origin.clone(), web: origin }
    }

    /// `GET` on the API. Every segment is escaped, so a name cannot reach another endpoint.
    pub(crate) async fn get<T: DeserializeOwned>(
        &self,
        token: &str,
        path: &[&str],
        query: &[(&str, &str)],
    ) -> Result<T, GitHubError> {
        self.get_as(Some(token), path, query).await
    }

    /// `get`, or without a token as anyone on the internet: it then sees public repositories only.
    pub(crate) async fn get_as<T: DeserializeOwned>(
        &self,
        token: Option<&str>,
        path: &[&str],
        query: &[(&str, &str)],
    ) -> Result<T, GitHubError> {
        let mut request = self
            .http
            .get(self.url(path, query)?)
            .header(header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", API_VERSION);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        read(send(request).await?).await
    }

    /// `GET` of a diff or a file. None when it is not text.
    pub(crate) async fn text(
        &self,
        token: &str,
        path: &[&str],
        query: &[(&str, &str)],
        accept: &str,
    ) -> Result<Option<String>, GitHubError> {
        let request = self
            .http
            .get(self.url(path, query)?)
            .header(header::ACCEPT, accept)
            .header("X-GitHub-Api-Version", API_VERSION)
            .bearer_auth(token);
        let bytes = body(send(request).await?).await?;
        Ok(String::from_utf8(bytes).ok().filter(|text| !text.contains('\0')))
    }

    /// `POST` of one JSON write, sent once and never repeated.
    pub(crate) async fn post(
        &self,
        token: &str,
        path: &[&str],
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value, PostError> {
        let request = self
            .http
            .post(self.url(path, &[]).map_err(PostError::Refused)?)
            .header(header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", API_VERSION)
            .header(header::CONTENT_TYPE, "application/json")
            .bearer_auth(token)
            .body(payload.to_string());
        let response = send(request).await.map_err(|_| PostError::Unconfirmed)?;
        // Only a 4xx says that nothing was written. A 408, a 5xx or an unreadable reply says nothing.
        let status = response.status();
        let refused = status.is_redirection() || status.is_client_error() && status != StatusCode::REQUEST_TIMEOUT;
        read(response).await.map_err(|error| match error {
            GitHubError::Unavailable if refused => PostError::Refused(GitHubError::Rejected),
            error if refused => PostError::Refused(error),
            _ => PostError::Unconfirmed,
        })
    }

    fn url(&self, path: &[&str], query: &[(&str, &str)]) -> Result<Url, GitHubError> {
        let mut url = self.api.clone();
        url.path_segments_mut()
            .map_err(|()| GitHubError::Unavailable)?
            .pop_if_empty()
            .extend(path);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(url)
    }

    /// A form `POST` to github.com's sign-in endpoints, which answer 200 with an `error` field.
    pub(crate) async fn sign_in<T: DeserializeOwned>(
        &self,
        path: &[&str],
        form: &[(&str, &str)],
    ) -> Result<T, GitHubError> {
        let mut url = self.web.clone();
        url.path_segments_mut()
            .map_err(|()| GitHubError::Unavailable)?
            .pop_if_empty()
            .extend(path);
        // Encoded by the URL type but sent as the body: a secret never goes into a URL.
        let mut encoded = self.web.clone();
        encoded.query_pairs_mut().extend_pairs(form);
        let request = self
            .http
            .post(url)
            .header(header::ACCEPT, "application/json")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(encoded.query().unwrap_or_default().to_owned());
        read(send(request).await?).await
    }

    pub(crate) async fn user(&self, token: &str) -> Result<User, GitHubError> {
        self.get(token, &["user"], &[]).await
    }

    pub(crate) async fn repo(&self, token: &str, repo: &Repository) -> Result<Repo, GitHubError> {
        self.get(token, &["repos", &repo.owner, &repo.name], &[]).await
    }

    /// Whether the person installed the App anywhere: authorizing it does not install it.
    pub(crate) async fn installed(&self, token: &str) -> Result<bool, GitHubError> {
        Ok(!self.installations(token, 1).await?.is_empty())
    }

    async fn installations(&self, token: &str, page: usize) -> Result<Vec<Installation>, GitHubError> {
        let found: Installations = self
            .get(token, &["user", "installations"], &[("per_page", "100"), ("page", &page.to_string())])
            .await?;
        Ok(found.installations)
    }

    /// The installations `MAX_PAGES` pages hold, and whether there may be more.
    async fn all_installations(&self, token: &str) -> Result<(Vec<Installation>, bool), GitHubError> {
        let mut all = Vec::new();
        for page in 1..=MAX_PAGES {
            let found = self.installations(token, page).await?;
            let last = found.len() < PER_PAGE;
            all.extend(found);
            if last {
                return Ok((all, false));
            }
        }
        Ok((all, true))
    }

    /// The repositories the App was installed on.
    pub(crate) async fn app_repos(&self, token: &str) -> Result<RepoListing, GitHubError> {
        let (installations, truncated) = self.all_installations(token).await?;
        let mut listing = RepoListing { repos: Vec::new(), truncated };
        let mut pages = 0;
        for installation in installations {
            let id = installation.id.to_string();
            for page in 1.. {
                if pages == MAX_PAGES {
                    listing.truncated = true;
                    return Ok(listing);
                }
                pages += 1;
                let found: InstallationRepos = self
                    .get(
                        token,
                        &["user", "installations", &id, "repositories"],
                        &[("per_page", "100"), ("page", &page.to_string())],
                    )
                    .await?;
                let last = found.repositories.len() < PER_PAGE;
                listing.repos.extend(found.repositories);
                if last {
                    break;
                }
            }
        }
        Ok(listing)
    }

    /// The repositories a fine-grained token was given.
    pub(crate) async fn token_repos(&self, token: &str) -> Result<RepoListing, GitHubError> {
        let mut listing = RepoListing { repos: Vec::new(), truncated: true };
        for page in 1..=MAX_PAGES {
            let found: Vec<Repo> = self
                .get(token, &["user", "repos"], &[("per_page", "100"), ("page", &page.to_string())])
                .await?;
            let last = found.len() < PER_PAGE;
            listing.repos.extend(found);
            if last {
                listing.truncated = false;
                break;
            }
        }
        Ok(listing)
    }
}

async fn send(request: reqwest::RequestBuilder) -> Result<reqwest::Response, GitHubError> {
    request
        .header(header::USER_AGENT, "SwarmHub-Herdr")
        .send()
        .await
        .map_err(|_| GitHubError::Unavailable)
}

async fn read<T: DeserializeOwned>(response: reqwest::Response) -> Result<T, GitHubError> {
    serde_json::from_slice(&body(response).await?).map_err(|_| GitHubError::Unreadable)
}

/// The body of a successful reply, within the size limit.
async fn body(response: reqwest::Response) -> Result<Vec<u8>, GitHubError> {
    let headers = response.headers();
    let limited = headers.contains_key(header::RETRY_AFTER)
        || headers.get("x-ratelimit-remaining").is_some_and(|left| left.as_bytes() == b"0");
    match response.status() {
        status if status.is_success() => {}
        StatusCode::UNAUTHORIZED => return Err(GitHubError::Unauthorized),
        StatusCode::TOO_MANY_REQUESTS => return Err(GitHubError::RateLimited),
        StatusCode::FORBIDDEN if limited => return Err(GitHubError::RateLimited),
        StatusCode::FORBIDDEN => return Err(GitHubError::Forbidden),
        StatusCode::UNPROCESSABLE_ENTITY => return Err(GitHubError::Rejected),
        status if matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE) || status.is_redirection() => {
            return Err(GitHubError::NotFound);
        }
        _ => return Err(GitHubError::Unavailable),
    }
    crate::gcal_oauth::bounded_bytes(response, RESPONSE_LIMIT)
        .await
        .map_err(|_| GitHubError::Unreadable)
}

#[cfg(test)]
mod tests;
