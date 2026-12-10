//! Browser sign-in (OAuth 2 authorization code + PKCE) for brokers that use it (moomoo, Saxo).
//!
//! tvscan opens the broker's own sign-in page in your browser. You log in there (tvscan never
//! sees your password), the broker redirects to a small listener on this Mac
//! (http://localhost:PORT/callback), and tvscan swaps the one-time code for tokens, which are
//! kept in the system keychain.

use anyhow::{bail, Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const KEYCHAIN_SERVICE: &str = "tvscan";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Tokens {
    pub access: String,
    pub refresh: String,
    /// Unix seconds when `access` expires.
    pub expires: i64,
    /// PKCE verifier of the sign-in (Saxo wants it again on every refresh).
    #[serde(default)]
    pub verifier: String,
    /// The app / client id the tokens belong to (a new one means sign in again).
    #[serde(default)]
    pub client: String,
}

impl Tokens {
    pub fn load(who: &str) -> Option<Tokens> {
        let s = keyring::Entry::new(KEYCHAIN_SERVICE, &format!("{who}-tokens")).ok()?.get_password().ok()?;
        serde_json::from_str(&s).ok()
    }
    pub fn save(&self, who: &str) -> Result<()> {
        keyring::Entry::new(KEYCHAIN_SERVICE, &format!("{who}-tokens"))?.set_password(&serde_json::to_string(self)?)?;
        Ok(())
    }
    pub fn forget(who: &str) {
        if let Ok(e) = keyring::Entry::new(KEYCHAIN_SERVICE, &format!("{who}-tokens")) {
            let _ = e.delete_credential();
        }
    }
    /// Still good for at least a minute?
    pub fn fresh(&self) -> bool {
        !self.access.is_empty() && self.expires > chrono::Utc::now().timestamp() + 60
    }
    pub fn from_json(v: &serde_json::Value, keep_refresh: &str) -> Result<Tokens> {
        let access = v["access_token"].as_str().context("no access token in the reply")?.to_string();
        let refresh = v["refresh_token"].as_str().map(String::from).unwrap_or_else(|| keep_refresh.to_string());
        let exp = v["expires_in"].as_i64().or_else(|| v["expires_in"].as_str().and_then(|s| s.parse().ok())).unwrap_or(1200);
        Ok(Tokens { access, refresh, expires: chrono::Utc::now().timestamp() + exp, verifier: String::new(), client: String::new() })
    }
}

/// A PKCE verifier (43–128 chars) and its S256 challenge.
pub fn pkce() -> (String, String) {
    use rand::Rng;
    use sha2::Digest;
    let mut rng = rand::thread_rng();
    let bytes: Vec<u8> = (0..48).map(|_| rng.gen()).collect();
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let verifier = b64.encode(bytes);
    let challenge = b64.encode(sha2::Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

pub fn random_state() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..24).map(|_| format!("{:x}", rng.gen::<u8>() % 16)).collect()
}

/// Port of a loopback redirect URL like "http://localhost:8765/callback".
pub fn redirect_port(redirect: &str) -> Result<u16> {
    let rest = redirect.split("://").nth(1).context("redirect URL needs http://")?;
    let host = rest.split('/').next().unwrap_or("");
    if !(host.starts_with("localhost") || host.starts_with("127.0.0.1")) {
        bail!("the redirect URL must point at this computer (http://localhost:PORT/…)");
    }
    host.rsplit(':').next().and_then(|p| p.parse().ok()).context("the redirect URL needs a port, e.g. http://localhost:8765/callback")
}

/// Open `authorize_url` in the browser and wait (up to 5 minutes) for the redirect.
/// Returns the `code`; checks `state`.
pub async fn wait_for_code(authorize_url: &str, redirect: &str, state: &str) -> Result<String> {
    let port = redirect_port(redirect)?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.with_context(|| format!("could not listen on port {port} (is another sign-in open?)"))?;
    let _ = crate::platform::open_url(authorize_url, "");
    let accept = async {
        loop {
            let (mut sock, _) = listener.accept().await?;
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let line = req.lines().next().unwrap_or("");
            let path = line.split_whitespace().nth(1).unwrap_or("");
            let q = path.split_once('?').map(|x| x.1).unwrap_or("");
            let get = |k: &str| q.split('&').find_map(|kv| kv.split_once('=').filter(|(a, _)| *a == k).map(|(_, b)| url_decode(b)));
            let (code, st, err) = (get("code"), get("state"), get("error"));
            let (ok, msg) = match (&code, &err) {
                (Some(_), _) if st.as_deref() == Some(state) => (true, "Signed in. You can close this tab and go back to tvscan."),
                (Some(_), _) => (false, "Sign-in reply did not match (state). Try again from tvscan."),
                (None, Some(_)) => (false, "Sign-in was cancelled or refused. Try again from tvscan."),
                _ => (false, "Waiting for the sign-in…"),
            };
            let body = format!("<html><body style='font-family:-apple-system;padding:40px'><h2>tvscan</h2><p>{msg}</p></body></html>");
            let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            if ok {
                return Ok::<String, anyhow::Error>(code.unwrap());
            }
            if let Some(e) = err {
                bail!("sign-in refused: {e}");
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(300), accept).await.context("sign-in timed out after 5 minutes")?
}

pub fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b'%');
            }
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        let (v, c) = pkce();
        assert!(v.len() >= 43 && v.len() <= 128);
        assert_eq!(c.len(), 43);
        assert_eq!(redirect_port("http://localhost:8765/callback").unwrap(), 8765);
        assert!(redirect_port("https://example.com/cb").is_err());
        assert_eq!(url_decode("a%20b+c%2F"), "a b c/");
        assert_eq!(url_encode("http://localhost:1/cb"), "http%3A%2F%2Flocalhost%3A1%2Fcb");
    }
}
