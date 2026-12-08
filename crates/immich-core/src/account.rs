//! Signing in to an Immich account (e.g. with Google), so its albums can be
//! picked from a list instead of pasting share links.
//!
//! Uses the same flow as Immich's phone app: the browser signs in and comes
//! back to `app.immich:///oauth-callback` (via the server's "mobile redirect
//! URI override", which Google sign-in needs anyway). The app then makes
//! itself a read-only API key and ends the sign-in session, so only that key
//! is kept. It can be revoked any time in Immich (Account settings → API keys).

use crate::Error;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::RngCore;
use reqwest::StatusCode;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;

/// Where Immich sends the browser after signing in (the phone app's address).
pub const REDIRECT_URI: &str = "app.immich:///oauth-callback";

/// What the app's API key may do: read albums and download their photos.
pub const KEY_PERMISSIONS: &[&str] = &["album.read", "asset.read", "asset.view", "asset.download", "timeline.read"];

fn http(cookies: bool) -> Result<reqwest::Client, Error> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("immich-wallpaper/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .cookie_store(cookies)
        .build()?)
}

fn random_text() -> String {
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    URL_SAFE_NO_PAD.encode(b)
}

/// The value of `name` in a URL's query string.
fn query_value(url: &str, name: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    parsed.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
}

async fn check(resp: reqwest::Response, what: &str) -> Result<Value, Error> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp.json().await.unwrap_or(Value::Null));
    }
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    let msg = body.get("message").map(|m| m.to_string().trim_matches('"').to_string());
    Err(match (status, msg) {
        (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _) if what == "albums" => Error::SignedOut,
        (_, Some(m)) => Error::SignIn(format!("{what}: {m}")),
        (s, None) => Error::Status(s.as_u16(), what.to_string()),
    })
}

/// A sign-in in progress: open `url` in the browser, then pass the
/// `app.immich://` address it comes back with to [`SignIn::finish`].
pub struct SignIn {
    pub server: String,
    pub url: String,
    state: String,
    verifier: String,
    http: reqwest::Client,
}

/// A finished sign-in (the session is ended; only the API key remains).
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub server: String,
    pub email: String,
    pub user_id: String,
    pub api_key: String,
}

impl SignIn {
    pub async fn start(server: &str) -> Result<Self, Error> {
        let server = server.trim_end_matches('/').to_string();
        let (state, verifier) = (random_text(), random_text());
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        // Cookies: older servers keep the sign-in state in a cookie instead.
        let http = http(true)?;
        let resp = http
            .post(format!("{server}/api/oauth/authorize"))
            .json(&json!({ "redirectUri": REDIRECT_URI, "state": state, "codeChallenge": challenge }))
            .send()
            .await?;
        let body = check(resp, "starting sign-in").await?;
        let url = body
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::SignIn("this server doesn't have sign-in (OAuth) turned on".into()))?
            .to_string();
        Ok(Self { server, url, state, verifier, http })
    }

    /// Is this the browser coming back from this sign-in?
    pub fn is_callback(&self, url: &str) -> bool {
        url.starts_with("app.immich:") && query_value(url, "state").as_deref() == Some(self.state.as_str())
    }

    /// Finish signing in, make the app's read-only API key, and end the
    /// sign-in session.
    pub async fn finish(&self, callback_url: &str, key_name: &str) -> Result<Account, Error> {
        if let Some(e) = query_value(callback_url, "error") {
            let detail = query_value(callback_url, "error_description").unwrap_or(e);
            return Err(Error::SignIn(detail));
        }
        let resp = self
            .http
            .post(format!("{}/api/oauth/callback", self.server))
            .json(&json!({ "url": callback_url, "state": self.state, "codeVerifier": self.verifier }))
            .send()
            .await?;
        let login = check(resp, "signing in").await?;
        let token = login
            .get("accessToken")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::SignIn("the server didn't sign you in".into()))?;
        let email = login.get("userEmail").and_then(Value::as_str).unwrap_or_default().to_string();
        let user_id = login.get("userId").and_then(Value::as_str).unwrap_or_default().to_string();

        let resp = self
            .http
            .post(format!("{}/api/api-keys", self.server))
            .bearer_auth(token)
            .json(&json!({ "name": key_name, "permissions": KEY_PERMISSIONS }))
            .send()
            .await?;
        let created = check(resp, "making the app's key").await;
        // The sign-in session isn't needed any more either way.
        let _ = self.http.post(format!("{}/api/auth/logout", self.server)).bearer_auth(token).send().await;
        let api_key = created?
            .get("secret")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::SignIn("the server didn't make a key".into()))?
            .to_string();
        Ok(Account { server: self.server.clone(), email, user_id, api_key })
    }
}

/// An album the signed-in account can see.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountAlbum {
    pub id: String,
    pub name: String,
    pub photo_count: u64,
    /// Someone else's album, shared with this account.
    pub owner: Option<String>,
}

/// Every album the account (`user_id`) owns or that's shared with it.
pub async fn list_albums(server: &str, api_key: &str, user_id: &str) -> Result<Vec<AccountAlbum>, Error> {
    let server = server.trim_end_matches('/');
    let http = http(false)?;
    let mut out: Vec<AccountAlbum> = Vec::new();
    // Older servers list shared-with-me albums only with `shared=true`;
    // newer ones list everything either way. Duplicates are merged.
    for query in [&[][..], &[("shared", "true")][..]] {
        let resp = http
            .get(format!("{server}/api/albums"))
            .header("x-api-key", api_key)
            .query(query)
            .send()
            .await?;
        let list = check(resp, "albums").await?;
        for a in list.as_array().into_iter().flatten() {
            let Some(id) = a.get("id").and_then(Value::as_str) else { continue };
            if out.iter().any(|x| x.id == id) {
                continue;
            }
            let owner_id = a.get("ownerId").and_then(Value::as_str);
            let owner = a.get("owner").and_then(|o| o.get("name")).and_then(Value::as_str);
            out.push(AccountAlbum {
                id: id.to_string(),
                name: a.get("albumName").and_then(Value::as_str).unwrap_or("Untitled").to_string(),
                photo_count: a.get("assetCount").and_then(Value::as_u64).unwrap_or(0),
                owner: match owner_id {
                    Some(o) if !user_id.is_empty() && o != user_id => Some(owner.unwrap_or_default().to_string()),
                    _ => None,
                },
            });
        }
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_its_own_callback() {
        let s = SignIn {
            server: "https://x".into(),
            url: String::new(),
            state: "abc".into(),
            verifier: "v".into(),
            http: http(false).unwrap(),
        };
        assert!(s.is_callback("app.immich:///oauth-callback?code=1&state=abc"));
        assert!(!s.is_callback("app.immich:///oauth-callback?code=1&state=other"));
        assert!(!s.is_callback("https://x/?state=abc"));
    }
}
