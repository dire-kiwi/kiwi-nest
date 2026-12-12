//! Logging in to the web UI with GitHub, for users whose GitHub account an admin linked (`kiwi-nest user github NAME
//! LOGIN`). Nobody else gets in: an account that isn't linked to a user is refused, and no user is ever made by
//! logging in.
//!
//! It's GitHub's web application flow, of an OAuth app (or a GitHub App) the cluster's owner makes:
//!
//! 1. `GET /session/github` makes a random state and a PKCE verifier, keeps both in a short-lived cookie
//!    ([`STATE_COOKIE`]) and sends the browser to GitHub. No scope is asked for: who it is, is public.
//! 2. GitHub sends it back to `GET /session/github/callback` with a code and the state. The state must match the
//!    cookie's, so the login was started by this browser, and only the cookie's verifier redeems the code.
//! 3. The server redeems the code, asks GitHub whose token it got, drops the token, and starts a session for the user
//!    linked to that account.
//!
//! Accounts are matched by GitHub's numeric ID, looked up when the account is linked: a login can be renamed, and
//! the old name then taken by someone else.
//!
//! The state's cookie is `SameSite=Lax`, not `Strict` like the session's, since it must come along when GitHub's page
//! sends the browser back. Neither route acts on the session cookie, so neither is checked as a request of the UI's
//! own pages: the first changes nothing, and the second is checked by its state.

use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use kn_proto::api::{LinkGithub, LoginMethods, UserInfo};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use crate::Server;
use crate::auth::Caller;
use crate::error::{Error, Result};
use crate::store::users;
use crate::ui;

/// Holds `STATE.VERIFIER` while the browser is at GitHub.
const STATE_COOKIE: &str = "__Host-kn-github";
/// How long someone may take at GitHub; its codes last as long.
const STATE_SECS: u32 = 600;

/// The OAuth app to log in through.
#[derive(Clone)]
pub struct GithubConfig {
    pub client_id: String,
    pub client_secret: String,
    /// The server's callback, as registered with the app: [`callback_url`] of its public address.
    pub redirect_uri: String,
    /// GitHub's site and its API; tests use their own.
    pub site: String,
    pub api: String,
}

impl GithubConfig {
    /// The app's configuration for a server reached at `origin`, such as `https://kn.example.com`.
    pub fn new(client_id: String, client_secret: String, origin: &str) -> Self {
        GithubConfig {
            client_id,
            client_secret,
            redirect_uri: format!("{origin}{}/session/github/callback", kn_proto::API_PREFIX),
            site: "https://github.com".into(),
            api: "https://api.github.com".into(),
        }
    }
}

impl std::fmt::Debug for GithubConfig {
    /// Without the secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubConfig")
            .field("client_id", &self.client_id)
            .field("redirect_uri", &self.redirect_uri)
            .finish_non_exhaustive()
    }
}

/// Why a login through GitHub failed, as the login page is told (`/?login_error=…`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// The state didn't match: it took too long, or another login was started meanwhile.
    Expired,
    /// GitHub said no, or whoever was asked did.
    Denied,
    /// GitHub couldn't be reached, or didn't accept the code.
    Failed,
    /// No user is linked to the account.
    Unlinked,
}

impl Failure {
    fn code(self) -> &'static str {
        match self {
            Failure::Expired => "expired",
            Failure::Denied => "denied",
            Failure::Failed => "failed",
            Failure::Unlinked => "unlinked",
        }
    }
}

/// A GitHub account, as its API describes it.
#[derive(Debug, Deserialize)]
struct Account {
    id: u64,
    login: String,
    #[serde(rename = "type", default)]
    kind: String,
}

pub struct Github {
    cfg: GithubConfig,
    http: reqwest::Client,
}

impl Github {
    pub fn new(cfg: GithubConfig) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(format!("kiwi-nest-server/{}", kn_proto::VERSION))
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Github { cfg, http })
    }

    /// Where the browser is sent to log in.
    fn authorize_url(&self, state: &str, verifier: &str) -> anyhow::Result<String> {
        let challenge = BASE64_URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let url = reqwest::Url::parse_with_params(
            &format!("{}/login/oauth/authorize", self.cfg.site),
            [
                ("client_id", self.cfg.client_id.as_str()),
                ("redirect_uri", &self.cfg.redirect_uri),
                ("state", state),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                // Someone without an account has no business here.
                ("allow_signup", "false"),
            ],
        )?;
        Ok(url.into())
    }

    /// The account that authorized `code`.
    async fn redeem(&self, code: &str, verifier: &str) -> anyhow::Result<Account> {
        #[derive(Deserialize)]
        struct Token {
            access_token: Option<String>,
            // GitHub answers a refused code with 200 and this.
            error: Option<String>,
        }
        let r = self
            .http
            .post(format!("{}/login/oauth/access_token", self.cfg.site))
            .header(header::ACCEPT, "application/json")
            .json(&serde_json::json!({
                "client_id": self.cfg.client_id,
                "client_secret": self.cfg.client_secret,
                "code": code,
                "redirect_uri": self.cfg.redirect_uri,
                "code_verifier": verifier,
            }))
            .send()
            .await?;
        let token: Token = r.error_for_status()?.json().await?;
        let Some(access) = token.access_token else {
            anyhow::bail!(
                "GitHub refused the code: {}",
                token.error.as_deref().unwrap_or("no token in its answer")
            );
        };
        self.get("/user", Some(&access))
            .await?
            .ok_or_else(|| anyhow::anyhow!("GitHub doesn't know the account"))
    }

    /// A public account, by its login.
    async fn account(&self, login: &str) -> anyhow::Result<Option<Account>> {
        self.get(&format!("/users/{login}"), None).await
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, token: Option<&str>) -> anyhow::Result<Option<T>> {
        let mut r = self
            .http
            .get(format!("{}{path}", self.cfg.api))
            .header(header::ACCEPT, "application/vnd.github+json");
        if let Some(t) = token {
            r = r.bearer_auth(t);
        }
        let r = r.send().await?;
        if r.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(r.error_for_status()?.json().await?))
    }
}

fn state_cookie(value: &str, max_age: u32) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{STATE_COOKIE}={value}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age={max_age}"
    ))
    .expect("a cookie of hex digits")
}

/// Sends the browser on to `to`, uncached.
fn redirect(to: &str) -> Result<Response> {
    let to = HeaderValue::from_str(to).map_err(|e| Error::Internal(e.into()))?;
    let mut resp = StatusCode::SEE_OTHER.into_response();
    let h = resp.headers_mut();
    h.insert(header::LOCATION, to);
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    Ok(resp)
}

fn configured(s: &Server) -> Result<&Github> {
    s.github.as_ref().ok_or_else(|| {
        Error::NotFound("this server doesn't log in with GitHub (its --github-client-id isn't set)".into())
    })
}

/// `GET /session/methods`: how to log in, for the login page.
pub async fn methods(State(s): State<Server>) -> axum::Json<LoginMethods> {
    axum::Json(LoginMethods {
        github: s.github.is_some(),
    })
}

/// `GET /session/github`: off to GitHub.
pub async fn start(State(s): State<Server>) -> Result<Response> {
    let gh = configured(&s)?;
    let (state, verifier) = (random(), random());
    let mut resp = redirect(&gh.authorize_url(&state, &verifier)?)?;
    resp.headers_mut().insert(
        header::SET_COOKIE,
        state_cookie(&format!("{state}.{verifier}"), STATE_SECS),
    );
    Ok(resp)
}

fn random() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the system's random number generator");
    hex::encode(bytes)
}

#[derive(Deserialize)]
pub struct Callback {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// `GET /session/github/callback`: back from GitHub, to the UI with a session or to the login page with the reason.
pub async fn callback(State(s): State<Server>, headers: HeaderMap, Query(q): Query<Callback>) -> Result<Response> {
    let gh = configured(&s)?;
    let mut resp = match finish(&s, gh, &headers, q).await? {
        Ok(token) => {
            let mut resp = redirect("/")?;
            resp.headers_mut()
                .append(header::SET_COOKIE, ui::session_cookie(&token));
            resp
        }
        Err(f) => redirect(&format!("/?login_error={}", f.code()))?,
    };
    resp.headers_mut().append(header::SET_COOKIE, state_cookie("", 0));
    Ok(resp)
}

/// The new session's token, or why there's none.
async fn finish(s: &Server, gh: &Github, headers: &HeaderMap, q: Callback) -> Result<Result<String, Failure>> {
    // The state first: without it, nothing else in the request means anything.
    let state = q.state.unwrap_or_default();
    let Some(verifier) = ui::cookies(headers, STATE_COOKIE)
        .into_iter()
        .filter_map(|c| c.split_once('.'))
        .find(|(st, _)| !st.is_empty() && *st == state)
        .map(|(_, v)| v.to_string())
    else {
        return Ok(Err(Failure::Expired));
    };
    let code = match (q.error, q.code) {
        (None, Some(code)) => code,
        (error, _) => {
            tracing::warn!(error = error.unwrap_or_default(), "GitHub refused a login");
            return Ok(Err(Failure::Denied));
        }
    };
    let account = match gh.redeem(&code, &verifier).await {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!(error = format!("{e:#}"), "a login through GitHub failed");
            return Ok(Err(Failure::Failed));
        }
    };
    let id = account.id;
    let Some(user) = s.store.call(move |c| users::by_github(c, id)).await? else {
        tracing::warn!(github = account.login, "a login by a GitHub account linked to no user");
        return Ok(Err(Failure::Unlinked));
    };
    let (token, _) = ui::start_session(s, user.id).await?;
    tracing::info!(user = user.name, github = account.login, "logged in through GitHub");
    Ok(Ok(token))
}

/// `PUT /users/{name}/github`: link a user to a GitHub account.
pub async fn link(
    State(s): State<Server>,
    caller: Caller,
    Path(name): Path<String>,
    axum::Json(req): axum::Json<LinkGithub>,
) -> Result<axum::Json<UserInfo>> {
    caller.admin()?;
    let gh = configured(&s)?;
    let login = req.login.trim();
    if !valid_login(login) {
        return Err(Error::BadRequest(format!("`{login}` isn't a GitHub login")));
    }
    let account = gh
        .account(login)
        .await
        .map_err(|e| Error::Internal(e.context("asking GitHub about the account")))?
        .ok_or_else(|| Error::NotFound(format!("GitHub has no account `{login}`")))?;
    if account.kind != "User" {
        return Err(Error::BadRequest(format!(
            "`{}` is an {} on GitHub, not a person's account",
            account.login,
            account.kind.to_lowercase()
        )));
    }
    let (n, github) = (name.clone(), account.login.clone());
    let info = s
        .store
        .call(move |c| users::set_github(c, &n, Some((account.id, &github))))
        .await?;
    tracing::info!(
        user = name,
        github = account.login,
        by = caller.by(),
        "linked a user to GitHub"
    );
    Ok(axum::Json(info))
}

/// `DELETE /users/{name}/github`: unlink a user from their GitHub account.
pub async fn unlink(State(s): State<Server>, caller: Caller, Path(name): Path<String>) -> Result<axum::Json<UserInfo>> {
    caller.admin()?;
    let n = name.clone();
    let info = s.store.call(move |c| users::set_github(c, &n, None)).await?;
    tracing::info!(user = name, by = caller.by(), "unlinked a user from GitHub");
    Ok(axum::Json(info))
}

/// Whether `login` could be a GitHub login (`_` is in those of managed users), so it's safe in a path.
fn valid_login(login: &str) -> bool {
    !login.is_empty()
        && login.len() <= 100
        && login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logins_are_checked_and_the_secret_isnt_shown() {
        assert!(valid_login("octo-cat") && valid_login("mona_acme"));
        for bad in ["", "a/b", "..", "a b", "a?b", "a%2fb"] {
            assert!(!valid_login(bad), "{bad}");
        }
        let cfg = GithubConfig::new("Iv1.x".into(), "hush".into(), "https://kn.example.com");
        assert_eq!(cfg.redirect_uri, "https://kn.example.com/v1/session/github/callback");
        assert!(!format!("{cfg:?}").contains("hush"));
    }
}
