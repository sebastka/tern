//! OAuth 2.0 for accounts with `[oauth2]`: sign-in in the user's browser
//! (RFC 8252: authorization code with PKCE and a loopback redirect), and the
//! access tokens for IMAP and SMTP.
//!
//! The refresh token is kept in the Secret Service keyring, never in a file.
//! Access tokens only live in memory. Neither is logged.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
#[cfg(not(test))]
use tern_config::secrets::{keyring_get, keyring_set};
use tern_config::{Account, OAuth2Config, OAuth2Endpoints, secrets};
use tern_core::backend::{BackendError, BackendResult};
use tern_imap::TokenSource;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinSet};
use tracing::{info, warn};

use crate::avatar::{http_agent, percent};
use crate::render::percent_decode;

/// Renew access tokens this long before they expire.
const MARGIN: Duration = Duration::from_secs(120);
/// How long the user has to finish in the browser.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_ANSWER: u64 = 256 * 1024;
const MAX_REQUEST: usize = 16 * 1024;

#[derive(Default)]
struct Tokens {
    access: Option<(String, Instant)>,
    /// Also in the keyring, if that works.
    refresh: Option<String>,
}

pub struct OAuth {
    config: OAuth2Config,
    endpoints: OAuth2Endpoints,
    username: String,
    label: String,
    /// Finds the refresh token in the keyring. Everything the token belongs to
    /// is part of it: after a change of provider, it must not go to the new one.
    attributes: HashMap<String, String>,
    agent: OnceLock<ureq::Agent>,
    /// Held while renewing, so that several connections renew once.
    tokens: tokio::sync::Mutex<Tokens>,
    signed_in: watch::Sender<()>,
    pending: Mutex<Option<AbortHandle>>,
}

/// A successful answer of the token endpoint.
#[derive(Debug, PartialEq, Eq)]
struct Grant {
    access: String,
    lifetime: Duration,
    refresh: Option<String>,
}

fn random() -> String {
    let mut bytes = [0u8; 32];
    fill_random(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Unpredictable numbers, for secrets.
pub(crate) fn fill_random(bytes: &mut [u8]) {
    rustls::crypto::ring::default_provider().secure_random.fill(bytes).expect("system random numbers");
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn parse_grant(status: u16, body: &[u8]) -> BackendResult<Grant> {
    let json: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let text = |k: &str| json.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_owned);
    if status == 200
        && let Some(access) = text("access_token")
    {
        // Some servers send the number as a string.
        let seconds = json.get("expires_in").and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
        let lifetime = Duration::from_secs(seconds.unwrap_or(3600).min(24 * 3600));
        return Ok(Grant { access, lifetime, refresh: text("refresh_token") });
    }
    if status >= 500 || status == 429 {
        return Err(BackendError::Connection(format!("the sign-in server answered with status {status}")));
    }
    let error = text("error").unwrap_or_else(|| format!("status {status}"));
    let details = text("error_description").and_then(|d| Some(d.lines().next()?.to_owned()));
    Err(BackendError::Auth(match details {
        Some(d) => format!("{d} ({error})"),
        None => error,
    }))
}

/// The query of a redirect to us (`GET /?code=…&state=… HTTP/1.1`).
fn redirect_query(request: &str) -> HashMap<String, String> {
    let target = request.strip_prefix("GET ").and_then(|r| r.split_whitespace().next()).unwrap_or_default();
    let query = target.strip_prefix("/?").unwrap_or_default();
    query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.to_owned(), percent_decode(&v.replace('+', " "))))
        .collect()
}

/// Answer one browser request. `Some`: it was the redirect we wait for, with
/// the code or an error; anybody else on this machine can connect too.
async fn answer(mut stream: TcpStream, state: String) -> Option<Result<String, String>> {
    let mut request = Vec::new();
    let read = async {
        let mut buf = [0u8; 2048];
        while request.len() < MAX_REQUEST && !request.windows(4).any(|w| w == b"\r\n\r\n") {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => request.extend_from_slice(&buf[..n]),
            }
        }
    };
    // Browsers ask again if a connection they opened ahead was closed.
    let _ = tokio::time::timeout(Duration::from_secs(10), read).await;
    let mut query = redirect_query(&String::from_utf8_lossy(&request));
    let result = if query.get("state") != Some(&state) {
        None
    } else if let Some(code) = query.remove("code") {
        Some(Ok(code))
    } else {
        query.remove("error").map(|e| Err(query.remove("error_description").unwrap_or(e)))
    };
    let (status, text) = match &result {
        Some(Ok(_)) => ("200 OK", "You can close this page and go back to Tern."),
        Some(Err(_)) => ("200 OK", "Signing in did not work. Tern shows the reason."),
        None => ("404 Not Found", "Nothing here."),
    };
    let page = format!(
        "<!DOCTYPE html><meta charset=\"utf-8\"><title>Tern</title>\
<style>:root{{color-scheme:light dark}}body{{font-family:sans-serif;margin:4em}}</style><p>{text}</p>"
    );
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\nReferrer-Policy: no-referrer\r\n\
Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        page.len()
    );
    let _ = stream.write_all(format!("{head}{page}").as_bytes()).await;
    let _ = stream.shutdown().await;
    result
}

impl OAuth {
    /// `None` if the account doesn't use OAuth 2.0.
    pub fn new(account: &Account, profile: &str) -> Option<Arc<Self>> {
        let config = account.config.oauth2.clone()?;
        let endpoints = config.endpoints();
        let username = account.config.login_name().to_owned();
        let attributes = [
            ("service", "tern-oauth2"),
            ("profile", profile),
            ("account", &account.id),
            ("username", &username),
            ("client_id", &config.client_id),
            ("server", &endpoints.token_url),
        ];
        Some(Arc::new(Self {
            label: format!("Tern: sign-in for {username}"),
            attributes: attributes.map(|(k, v)| (k.to_owned(), v.to_owned())).into(),
            config,
            endpoints,
            username,
            agent: OnceLock::new(),
            tokens: Default::default(),
            signed_in: watch::Sender::new(()),
            pending: Mutex::new(None),
        }))
    }

    /// Changes whenever the user has signed in.
    pub fn sign_ins(&self) -> watch::Receiver<()> {
        self.signed_in.subscribe()
    }

    /// Ask the token endpoint.
    async fn request(self: &Arc<Self>, mut form: Vec<(&'static str, String)>) -> BackendResult<Grant> {
        form.push(("client_id", self.config.client_id.clone()));
        if let Some(source) = &self.config.client_secret {
            let secret =
                secrets::resolve(source).await.map_err(|e| BackendError::Auth(format!("oauth2.client_secret: {e}")))?;
            form.push(("client_secret", secret));
        }
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let url = &this.endpoints.token_url;
            // Never follow a redirect with these secrets.
            let agent = this.agent.get_or_init(|| http_agent(url.starts_with("https://"), 0));
            let offline = |e: ureq::Error| BackendError::Connection(format!("sign-in server: {e}"));
            let mut r = agent
                .post(url)
                .config()
                .http_status_as_error(false)
                .build()
                .header("Accept", "application/json")
                .send_form(form)
                .map_err(offline)?;
            let body = r.body_mut().with_config().limit(MAX_ANSWER).read_to_vec().map_err(offline)?;
            parse_grant(r.status().as_u16(), &body)
        })
        .await
        .map_err(|e| BackendError::Protocol(e.to_string()))?
    }

    /// Remember what was granted. The error: it won't last.
    async fn accept(&self, tokens: &mut Tokens, grant: Grant) -> Result<(), String> {
        let mut kept = Ok(());
        if let Some(refresh) = grant.refresh.filter(|r| tokens.refresh.as_ref() != Some(r)) {
            if let Err(e) = keyring_set(&self.label, &self.attributes, &refresh).await {
                warn!("cannot store the sign-in: {e}");
                kept = Err(e.to_string());
            }
            tokens.refresh = Some(refresh);
        }
        tokens.access = Some((grant.access, Instant::now() + grant.lifetime));
        kept
    }

    /// Start signing in: `open` gets the address for the browser, `done` the
    /// outcome: `Ok(Some(…))` if the sign-in couldn't be stored. An earlier attempt that is still waiting is given up.
    pub fn sign_in(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        open: impl FnOnce(String) + Send + 'static,
        done: impl FnOnce(Result<Option<String>, String>) + Send + 'static,
    ) {
        let this = self.clone();
        let task = rt.spawn(async move { done(this.run_sign_in(open).await) });
        if let Some(old) = self.pending.lock().unwrap_or_else(|p| p.into_inner()).replace(task.abort_handle()) {
            old.abort();
        }
    }

    /// Give up an attempt that is still waiting.
    pub fn cancel(&self) {
        if let Some(old) = self.pending.lock().unwrap_or_else(|p| p.into_inner()).take() {
            old.abort();
        }
    }

    async fn run_sign_in(self: Arc<Self>, open: impl FnOnce(String)) -> Result<Option<String>, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let host = self.endpoints.redirect_host;
        // "localhost" may be the IPv6 address for the browser.
        let v6 = if host == "localhost" { TcpListener::bind(("::1", port)).await.ok() } else { None };
        let redirect = format!("http://{host}:{port}/");
        let (state, verifier) = (random(), random());
        let query = [
            ("response_type", "code"),
            ("client_id", &self.config.client_id),
            ("redirect_uri", &redirect),
            ("scope", &self.endpoints.scope),
            ("state", &state),
            ("code_challenge", &challenge(&verifier)),
            ("code_challenge_method", "S256"),
            ("login_hint", &self.username),
            // Else Google may leave out the refresh token.
            ("access_type", "offline"),
            ("prompt", "consent"),
        ]
        .map(|(k, v)| format!("{k}={}", percent(v)))
        .join("&");
        let separator = if self.endpoints.auth_url.contains('?') { '&' } else { '?' };
        open(format!("{}{separator}{query}", self.endpoints.auth_url));

        let wait = async {
            // Browsers open connections ahead that they never use: handle
            // them side by side.
            let mut browsers = JoinSet::new();
            loop {
                let accept_v6 = async {
                    match &v6 {
                        Some(l) => l.accept().await,
                        None => std::future::pending().await,
                    }
                };
                let accepted = tokio::select! {
                    a = listener.accept(), if browsers.len() < 32 => a,
                    a = accept_v6, if browsers.len() < 32 => a,
                    Some(answered) = browsers.join_next() => match answered {
                        Ok(Some(result)) => return result,
                        _ => continue,
                    },
                };
                match accepted {
                    Ok((s, _)) => {
                        browsers.spawn(answer(s, state.clone()));
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        };
        let code = tokio::time::timeout(SIGN_IN_TIMEOUT, wait)
            .await
            .map_err(|_| "nothing came back from the browser".to_owned())??;
        let grant = self
            .request(vec![
                ("grant_type", "authorization_code".into()),
                ("code", code),
                ("redirect_uri", redirect),
                ("code_verifier", verifier),
            ])
            .await
            .map_err(|e| e.to_string())?;
        let kept = self.accept(&mut *self.tokens.lock().await, grant).await;
        info!("signed in");
        self.signed_in.send_replace(());
        Ok(kept.err())
    }
}

/// [`TokenSource`] needs the `Arc`.
pub struct Source(pub Arc<OAuth>);

#[async_trait]
impl TokenSource for Source {
    async fn token(&self, rejected: Option<&str>) -> BackendResult<String> {
        let oauth = &self.0;
        let mut tokens = oauth.tokens.lock().await;
        if let Some((access, expires)) = &tokens.access
            && rejected != Some(access.as_str())
            && Instant::now() + MARGIN < *expires
        {
            return Ok(access.clone());
        }
        tokens.access = None;
        if tokens.refresh.is_none() {
            tokens.refresh = keyring_get(&oauth.attributes)
                .await
                .map_err(|e| BackendError::Auth(format!("cannot read the sign-in from the keyring: {e}")))?;
        }
        let Some(refresh) = tokens.refresh.clone() else {
            return Err(BackendError::Auth("not signed in".into()));
        };
        let form = vec![("grant_type", "refresh_token".into()), ("refresh_token", refresh)];
        match oauth.request(form).await {
            Ok(grant) => {
                let access = grant.access.clone();
                let _ = oauth.accept(&mut tokens, grant).await;
                Ok(access)
            }
            Err(e) => {
                if matches!(e, BackendError::Auth(_)) {
                    // Read the keyring again next time.
                    tokens.refresh = None;
                }
                Err(e)
            }
        }
    }
}

/// Tests must not touch the user's keyring.
#[cfg(test)]
use tests::{keyring_get, keyring_set};

#[cfg(test)]
mod tests {
    use super::*;

    type Attributes = HashMap<String, String>;

    static KEYRING: Mutex<Vec<(Attributes, String)>> = Mutex::new(Vec::new());

    pub async fn keyring_get(attrs: &Attributes) -> Result<Option<String>, secrets::SecretError> {
        Ok(KEYRING.lock().unwrap().iter().find(|(a, _)| a == attrs).map(|(_, s)| s.clone()))
    }

    pub async fn keyring_set(_: &str, attrs: &Attributes, secret: &str) -> Result<(), secrets::SecretError> {
        let mut k = KEYRING.lock().unwrap();
        k.retain(|(a, _)| a != attrs);
        k.push((attrs.clone(), secret.to_owned()));
        Ok(())
    }

    /// One HTTP exchange; the request as text.
    async fn http(stream: &mut TcpStream) -> String {
        let mut text = String::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            text.push_str(std::str::from_utf8(&buf[..n]).unwrap());
            let length = text
                .lines()
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:")?.trim().parse::<usize>().ok());
            if n == 0 || text.split_once("\r\n\r\n").is_some_and(|(_, b)| b.len() >= length.unwrap_or(0)) {
                return text;
            }
        }
    }

    /// A token server that gives these answers in turn; the request bodies.
    async fn token_server(answers: Vec<(u16, &'static str)>) -> (String, Arc<Mutex<Vec<HashMap<String, String>>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let forms = Arc::new(Mutex::new(Vec::new()));
        let seen = forms.clone();
        tokio::spawn(async move {
            for (status, body) in answers {
                let (mut s, _) = listener.accept().await.unwrap();
                let request = http(&mut s).await;
                assert!(request.starts_with("POST /token "), "{request}");
                let form = request.split_once("\r\n\r\n").unwrap().1;
                seen.lock().unwrap().push(redirect_query(&format!("GET /?{form} HTTP/1.1")));
                let head =
                    format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                s.write_all((head + body).as_bytes()).await.unwrap();
            }
        });
        (url, forms)
    }

    fn oauth(token_url: &str) -> Arc<OAuth> {
        let account = toml_account(token_url);
        OAuth::new(&account, "test").unwrap()
    }

    fn toml_account(token_url: &str) -> Account {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("profiles/test/accounts");
        std::fs::create_dir_all(&dir).unwrap();
        let text = format!(
            "name = \"A\"\nemail = \"me@example.org\"\n[imap]\nhost = \"h\"\ntls = \"implicit\"\nusername = \"me@example.org\"\n\
[smtp]\nhost = \"h\"\ntls = \"implicit\"\nusername = \"me@example.org\"\n\
[oauth2]\nclient_id = \"id\"\nclient_secret.command = \"echo s3cret\"\nauth_url = \"https://id.example.org/auth\"\n\
token_url = \"{token_url}\"\nscopes = [\"mail\", \"more\"]\n"
        );
        std::fs::write(dir.join("a.toml"), text).unwrap();
        tern_config::load_profile(t.path(), "test").unwrap().accounts.remove(0)
    }

    /// GET `path` from the redirect address, like a browser.
    async fn browse(redirect: &str, path: &str) -> String {
        let address = redirect.strip_prefix("http://").unwrap().trim_end_matches('/');
        let mut s = TcpStream::connect(address).await.unwrap();
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {address}\r\n\r\n").as_bytes()).await.unwrap();
        http(&mut s).await
    }

    #[tokio::test]
    async fn sign_in_and_renew() {
        let (url, forms) = token_server(vec![
            (200, r#"{"access_token":"a1","expires_in":3600,"refresh_token":"r1"}"#),
            (200, r#"{"access_token":"a2","expires_in":3600,"refresh_token":"r2"}"#),
            (200, r#"{"access_token":"a3","expires_in":1}"#),
            (400, r#"{"error":"invalid_grant"}"#),
        ])
        .await;
        let o = oauth(&url);
        let source = Source(o.clone());
        assert!(matches!(source.token(None).await, Err(BackendError::Auth(m)) if m == "not signed in"));

        let (open_tx, open_rx) = tokio::sync::oneshot::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let mut signed_in = o.sign_ins();
        o.sign_in(
            &tokio::runtime::Handle::current(),
            move |u| open_tx.send(u).unwrap(),
            move |r| done_tx.send(r).unwrap(),
        );
        let address = open_rx.await.unwrap();
        let query = address.strip_prefix("https://id.example.org/auth?").unwrap();
        let q = redirect_query(&format!("GET /?{query} HTTP/1.1"));
        assert_eq!((q["scope"].as_str(), q["login_hint"].as_str()), ("mail more", "me@example.org"));
        // An unused connection, other requests, and a redirect that isn't ours.
        let _idle = TcpStream::connect(q["redirect_uri"].strip_prefix("http://").unwrap().trim_end_matches('/')).await;
        assert!(browse(&q["redirect_uri"], "/favicon.ico").await.starts_with("HTTP/1.1 404"));
        assert!(browse(&q["redirect_uri"], "/?code=evil&state=guess").await.starts_with("HTTP/1.1 404"));
        let page = browse(&q["redirect_uri"], &format!("/?state={}&code=c%2F1", q["state"])).await;
        assert!(page.starts_with("HTTP/1.1 200") && page.contains("go back to Tern"), "{page}");
        assert_eq!(done_rx.await.unwrap(), Ok(None));
        signed_in.changed().await.unwrap();
        {
            let f = &forms.lock().unwrap()[0];
            assert_eq!((f["code"].as_str(), f["client_secret"].as_str()), ("c/1", "s3cret"));
            assert_eq!(f["redirect_uri"], q["redirect_uri"]);
            assert_eq!(challenge(&f["code_verifier"]), q["code_challenge"]);
        }

        assert_eq!(source.token(None).await.unwrap(), "a1");
        assert_eq!(source.token(Some("a0")).await.unwrap(), "a1", "somebody else renewed it already");
        // Refused: a new one, and the new refresh token replaces the old one.
        assert_eq!(source.token(Some("a1")).await.unwrap(), "a2");
        // After a restart, from the keyring. That one expires at once.
        let source = Source(oauth(&url));
        assert_eq!(source.token(None).await.unwrap(), "a3");
        assert!(matches!(source.token(None).await, Err(BackendError::Auth(m)) if m == "invalid_grant"));
        let refresh: Vec<String> = forms.lock().unwrap()[1..].iter().map(|f| f["refresh_token"].clone()).collect();
        assert_eq!(refresh, ["r1", "r2", "r2"]);
        // The server is gone: that is no reason to sign in again.
        assert!(matches!(source.token(None).await, Err(BackendError::Connection(_))));
    }

    #[tokio::test]
    async fn sign_in_refused_or_replaced() {
        let o = oauth("http://127.0.0.1:9/token");
        let start = || {
            let (open_tx, open_rx) = tokio::sync::oneshot::channel();
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            let rt = tokio::runtime::Handle::current();
            o.sign_in(&rt, move |u| open_tx.send(u).unwrap(), move |r| drop(done_tx.send(r)));
            (open_rx, done_rx)
        };
        let (open, first) = start();
        open.await.unwrap();
        let (open, second) = start();
        assert!(first.await.is_err(), "given up");
        let address = open.await.unwrap();
        let q = redirect_query(&format!("GET /?{} HTTP/1.1", address.split_once('?').unwrap().1));
        browse(&q["redirect_uri"], &format!("/?error=access_denied&state={}", q["state"])).await;
        assert_eq!(second.await.unwrap(), Err("access_denied".into()));
    }

    #[test]
    fn pkce_challenge() {
        // RFC 7636, appendix B.
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_ne!(random(), random());
        assert_eq!(random().len(), 43);
    }

    #[test]
    fn token_answers() {
        let g = parse_grant(200, br#"{"access_token":"a","expires_in":"60","refresh_token":"r"}"#).unwrap();
        assert_eq!(g, Grant { access: "a".into(), lifetime: Duration::from_secs(60), refresh: Some("r".into()) });
        let e = parse_grant(400, br#"{"error":"invalid_grant","error_description":"Token expired.\r\nTrace"}"#);
        assert!(matches!(e, Err(BackendError::Auth(m)) if m == "Token expired. (invalid_grant)"));
        assert!(matches!(parse_grant(503, b"busy"), Err(BackendError::Connection(_))));
        assert!(matches!(parse_grant(200, b"<html>"), Err(BackendError::Auth(_))));
    }

    #[test]
    fn redirects() {
        let q = redirect_query("GET /?code=4%2F0Ab&state=xyz HTTP/1.1\r\nHost: x\r\n\r\n");
        assert_eq!((q["code"].as_str(), q["state"].as_str()), ("4/0Ab", "xyz"));
        assert!(redirect_query("GET /favicon.ico HTTP/1.1\r\n\r\n").is_empty());
        assert!(redirect_query("POST /?code=x HTTP/1.1\r\n\r\n").is_empty());
    }
}
