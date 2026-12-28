//! HTTP side of JMAP (RFC 8620): the session object, method calls, blobs and
//! the event source.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reqwest::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE, LOCATION};
use reqwest::{Method, RequestBuilder, Response, StatusCode, Url};
use serde_json::{Value, json};
use tern_core::backend::{BackendError, BackendResult, TokenSource, WaitOutcome};
use tokio::time::timeout;
use tracing::info;

use crate::sse::Parser;

const CORE: &str = "urn:ietf:params:jmap:core";
pub(crate) const MAIL: &str = "urn:ietf:params:jmap:mail";
pub(crate) const SUBMISSION: &str = "urn:ietf:params:jmap:submission";

const API_TIMEOUT: Duration = Duration::from_secs(120);
/// For the next piece of a download.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REDIRECTS: usize = 5;
/// Seconds between signs of life on the event source.
const PING: u64 = 60;

#[derive(Clone)]
pub enum Login {
    Password {
        username: String,
        password: String,
    },
    /// An API token that doesn't expire by itself.
    Token(String),
    OAuth(Arc<dyn TokenSource>),
}

#[derive(Clone)]
pub struct JmapSettings {
    /// The server, or its session address (`https://`).
    pub url: String,
    pub login: Login,
    pub tls: Arc<rustls::ClientConfig>,
}

/// A failed method call. Some errors are part of normal operation.
#[derive(Debug)]
pub(crate) enum CallError {
    Backend(BackendError),
    Method { kind: String, description: String },
}

impl CallError {
    pub fn is(&self, wanted: &str) -> bool {
        matches!(self, Self::Method { kind, .. } if kind == wanted)
    }
}

impl From<BackendError> for CallError {
    fn from(e: BackendError) -> Self {
        Self::Backend(e)
    }
}

impl From<CallError> for BackendError {
    fn from(e: CallError) -> Self {
        match e {
            CallError::Backend(e) => e,
            CallError::Method { kind, description } => {
                let text = if description.is_empty() { kind.clone() } else { format!("{kind}: {description}") };
                match kind.as_str() {
                    "serverUnavailable" | "rateLimit" => Self::Connection(text),
                    "forbidden" | "accountReadOnly" | "requestTooLarge" => Self::Refused(text),
                    _ => Self::Protocol(text),
                }
            }
        }
    }
}

/// Why the server refused to change one object (RFC 8620 §5.3).
pub(crate) fn set_error(e: &Value) -> BackendError {
    let kind = e["type"].as_str().unwrap_or("unknown error");
    let text = match e["description"].as_str().filter(|d| !d.is_empty()) {
        Some(d) => format!("{d} ({kind})"),
        None => kind.to_owned(),
    };
    if kind == "rateLimit" { BackendError::Connection(text) } else { BackendError::Refused(text) }
}

/// What Tern needs from the session object (RFC 8620 §2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Session {
    pub account: String,
    pub username: String,
    api: Url,
    download: String,
    upload: String,
    events: Option<String>,
    state: String,
    pub can_submit: bool,
    pub max_get: usize,
    pub max_set: usize,
    pub max_upload: u64,
    pub max_requests: usize,
}

impl Session {
    fn parse(v: &Value, url: &Url) -> BackendResult<Self> {
        let text = |key: &str| {
            v[key].as_str().map(str::to_owned).ok_or_else(|| BackendError::Protocol(format!("no {key} in the session")))
        };
        let account = v["primaryAccounts"][MAIL]
            .as_str()
            .ok_or_else(|| BackendError::Refused("this login has no mail account on the server".into()))?;
        let core = &v["capabilities"][CORE];
        let limit = |key: &str, default: u64| core[key].as_u64().filter(|n| *n > 0).unwrap_or(default);
        Ok(Self {
            account: account.to_owned(),
            username: v["username"].as_str().unwrap_or_default().to_owned(),
            api: allowed(url, &text("apiUrl")?)?,
            download: text("downloadUrl")?,
            upload: text("uploadUrl")?,
            events: v["eventSourceUrl"].as_str().filter(|s| !s.is_empty()).map(str::to_owned),
            state: v["state"].as_str().unwrap_or_default().to_owned(),
            can_submit: v["accounts"][account]["accountCapabilities"].get(SUBMISSION).is_some(),
            max_get: limit("maxObjectsInGet", 500).min(500) as usize,
            max_set: limit("maxObjectsInSet", 500).min(500) as usize,
            max_upload: limit("maxSizeUpload", u64::MAX),
            max_requests: limit("maxConcurrentRequests", 4).min(4) as usize,
        })
    }

    /// Tells mail accounts apart: ids mean nothing on another server.
    pub fn identity(&self) -> String {
        format!("{} {} {}", self.api.origin().ascii_serialization(), self.username, self.account)
    }

    pub fn has_events(&self) -> bool {
        self.events.is_some()
    }

    fn expand(&self, template: &str, values: &[(&str, &str)]) -> BackendResult<Url> {
        let mut url = template.replace("{accountId}", &percent(&self.account));
        for (name, value) in values {
            url = url.replace(&format!("{{{name}}}"), &percent(value));
        }
        allowed(&self.api, &url)
    }
}

/// Resolve an address the server gave. The login goes there, so it must be as
/// safe as the one it came from.
fn allowed(base: &Url, url: &str) -> BackendResult<Url> {
    let url = base.join(url).map_err(|e| BackendError::Protocol(format!("bad address {url:?}: {e}")))?;
    let loopback = |u: &Url| {
        u.host_str().is_some_and(|h| {
            h == "localhost" || h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback())
        })
    };
    if url.scheme() == "https" || (url.scheme() == "http" && base.scheme() == "http" && loopback(&url)) {
        Ok(url)
    } else {
        Err(BackendError::Protocol(format!("the server uses an address without encryption: {url}")))
    }
}

fn percent(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn connection(e: reqwest::Error) -> BackendError {
    // The interesting part ("connection refused") is at the end of the chain.
    let mut text = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        text = format!("{text}: {s}");
        source = s.source();
    }
    BackendError::Connection(text)
}

fn stalled() -> BackendError {
    BackendError::Connection("the server stopped answering".into())
}

struct Inner {
    http: reqwest::Client,
    settings: JmapSettings,
    session: tokio::sync::Mutex<Option<Arc<Session>>>,
    /// The server said that the session object changed.
    outdated: AtomicBool,
}

/// A server and a login. Cheap to clone; clones share connections.
#[derive(Clone)]
pub struct JmapClient(Arc<Inner>);

impl fmt::Debug for JmapClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JmapClient").field("url", &self.0.settings.url).finish_non_exhaustive()
    }
}

/// The answers to one request: method name, arguments, position of the call.
pub(crate) struct Answers(Vec<(String, Value, usize)>);

impl Answers {
    /// The first answer to call number `call`.
    pub fn get(&self, call: usize) -> Result<&Value, CallError> {
        let (name, args, _) = self
            .0
            .iter()
            .find(|(_, _, c)| *c == call)
            .ok_or_else(|| BackendError::Protocol(format!("no answer to call {call}")))?;
        if name == "error" {
            return Err(CallError::Method {
                kind: args["type"].as_str().unwrap_or("unknown error").to_owned(),
                description: args["description"].as_str().unwrap_or_default().to_owned(),
            });
        }
        Ok(args)
    }

    /// A further answer to call number `call`, from the method it implied.
    pub fn implied(&self, call: usize, method: &str) -> Option<&Value> {
        self.0.iter().filter(|(_, _, c)| *c == call).skip(1).find(|(n, _, _)| n == method).map(|(_, a, _)| a)
    }
}

/// Refers to a list in the answer to an earlier call of the same request.
pub(crate) fn result_of(call: usize, method: &str, path: &str) -> Value {
    json!({"resultOf": call.to_string(), "name": method, "path": path})
}

impl JmapClient {
    pub fn new(settings: JmapSettings) -> BackendResult<Self> {
        let http = reqwest::Client::builder()
            .tls_backend_preconfigured((*settings.tls).clone())
            // Followed by hand: the login has to go along, but only to safe addresses.
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .connect_timeout(Duration::from_secs(30))
            .tcp_nodelay(true)
            .build()
            .map_err(connection)?;
        Ok(Self(Arc::new(Inner {
            http,
            settings,
            session: tokio::sync::Mutex::default(),
            outdated: AtomicBool::new(false),
        })))
    }

    /// Send a request with the login, following redirects, and wait up to
    /// `limit` for the answer to begin. `prepare` may run several times.
    async fn exchange(
        &self,
        method: Method,
        url: &Url,
        limit: Duration,
        prepare: impl Fn(RequestBuilder) -> RequestBuilder,
    ) -> BackendResult<Response> {
        let mut url = url.clone();
        let mut token = match &self.0.settings.login {
            Login::OAuth(source) => Some(source.token(None).await?),
            _ => None,
        };
        let mut renewed = false;
        let mut redirects = 0;
        loop {
            let request = prepare(self.0.http.request(method.clone(), url.clone()));
            let request = match (&self.0.settings.login, &token) {
                (Login::Password { username, password }, _) => request.basic_auth(username, Some(password)),
                (Login::Token(t), _) | (_, Some(t)) => request.bearer_auth(t),
                (Login::OAuth(_), None) => request,
            };
            let response = timeout(limit, request.send()).await.map_err(|_| stalled())?.map_err(connection)?;
            let status = response.status();
            if status.is_redirection() && redirects < MAX_REDIRECTS {
                let to = response.headers().get(LOCATION).and_then(|l| l.to_str().ok()).unwrap_or_default();
                url = allowed(&url, to)?;
                redirects += 1;
                continue;
            }
            // Tokens can be revoked before they expire: once more with a new one.
            if status == StatusCode::UNAUTHORIZED
                && !renewed
                && let Login::OAuth(source) = &self.0.settings.login
            {
                token = Some(source.token(token.as_deref()).await?);
                renewed = true;
                continue;
            }
            return Ok(response);
        }
    }

    /// Like `exchange`, but other answers than success are errors.
    async fn send(
        &self,
        method: Method,
        url: &Url,
        limit: Duration,
        prepare: impl Fn(RequestBuilder) -> RequestBuilder,
    ) -> BackendResult<Response> {
        let response = self.exchange(method, url, limit, prepare).await?;
        if response.status().is_success() { Ok(response) } else { Err(http_error(response).await) }
    }

    /// The session object, fetched if needed.
    pub(crate) async fn session(&self) -> BackendResult<Arc<Session>> {
        let mut known = self.0.session.lock().await;
        if let Some(s) = &*known
            && !self.0.outdated.load(Ordering::Relaxed)
        {
            return Ok(s.clone());
        }
        let mut url = Url::parse(&self.0.settings.url)
            .map_err(|e| BackendError::Protocol(format!("bad address {:?}: {e}", self.0.settings.url)))?;
        if matches!(url.path(), "" | "/") {
            url.set_path("/.well-known/jmap");
        }
        let response = self.send(Method::GET, &url, API_TIMEOUT, |r| r.header(ACCEPT, "application/json")).await?;
        // Relative addresses in it refer to where it was found.
        let url = response.url().clone();
        let v: Value = read_json(response).await?;
        let session = Arc::new(Session::parse(&v, &url)?);
        info!(api = %session.api, account = session.account, "JMAP session");
        self.0.outdated.store(false, Ordering::Relaxed);
        *known = Some(session.clone());
        Ok(session)
    }

    /// Run several methods in one request. The account id is filled in.
    pub(crate) async fn call(&self, calls: Vec<(&str, Value)>) -> BackendResult<Answers> {
        let session = self.session().await?;
        let mut using = vec![CORE, MAIL];
        if calls.iter().any(|(m, _)| m.starts_with("Identity/") || m.starts_with("EmailSubmission/")) {
            using.push(SUBMISSION);
        }
        let calls: Vec<Value> = calls
            .into_iter()
            .enumerate()
            .map(|(i, (method, mut args))| {
                args["accountId"] = session.account.as_str().into();
                json!([method, args, i.to_string()])
            })
            .collect();
        let body = json!({"using": using, "methodCalls": calls});
        let response = self
            .send(Method::POST, &session.api, API_TIMEOUT, |r| r.header(ACCEPT, "application/json").json(&body))
            .await
            .inspect_err(|e| {
                // Perhaps the server moved.
                if matches!(e, BackendError::Refused(_) | BackendError::Protocol(_)) {
                    self.0.outdated.store(true, Ordering::Relaxed);
                }
            })?;
        let mut v: Value = read_json(response).await?;
        if v["sessionState"].as_str().is_some_and(|s| s != session.state) {
            self.0.outdated.store(true, Ordering::Relaxed);
        }
        let Value::Array(answers) = v["methodResponses"].take() else {
            return Err(BackendError::Protocol("the answer has no methodResponses".into()));
        };
        let answers = answers
            .into_iter()
            .filter_map(|mut a| {
                let call = a[2].as_str()?.parse().ok()?;
                Some((a[0].as_str()?.to_owned(), a[1].take(), call))
            })
            .collect();
        Ok(Answers(answers))
    }

    /// Upload a message. Returns its blob id.
    pub(crate) async fn upload(&self, raw: &[u8]) -> BackendResult<String> {
        let session = self.session().await?;
        if raw.len() as u64 > session.max_upload {
            let mib = |n: u64| n.div_ceil(1024 * 1024);
            return Err(BackendError::Refused(format!(
                "the message is too large: {} MiB; the server takes at most {} MiB",
                mib(raw.len() as u64),
                mib(session.max_upload)
            )));
        }
        let url = session.expand(&session.upload, &[])?;
        // The answer only comes after the upload: allow slow lines.
        let limit = API_TIMEOUT + Duration::from_secs(raw.len() as u64 / 16_384);
        let prepare = |r: RequestBuilder| r.header(CONTENT_TYPE, "message/rfc822").body(raw.to_vec());
        let v = read_json(self.send(Method::POST, &url, limit, prepare).await?).await?;
        v["blobId"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| BackendError::Protocol("no blobId for the uploaded message".into()))
    }

    /// Download a message; `None` if the server no longer has it.
    pub(crate) async fn download(&self, blob: &str) -> BackendResult<Option<Vec<u8>>> {
        let session = self.session().await?;
        let values = [("blobId", blob), ("name", "message.eml"), ("type", "message/rfc822")];
        let url = session.expand(&session.download, &values)?;
        let response = self.exchange(Method::GET, &url, API_TIMEOUT, |r| r).await?;
        if matches!(response.status(), StatusCode::NOT_FOUND | StatusCode::GONE) {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(http_error(response).await);
        }
        Ok(Some(read_body(response, MAX_MESSAGE).await?))
    }

    /// Open the event source (RFC 8620 §7.3); `None` if there is none.
    async fn events(&self) -> BackendResult<Option<Events>> {
        let session = self.session().await?;
        let Some(template) = &session.events else { return Ok(None) };
        let ping = PING.to_string();
        let values = [("types", "Email,Mailbox"), ("closeafter", "no"), ("ping", ping.as_str())];
        let url = session.expand(template, &values)?;
        let prepare = |r: RequestBuilder| {
            // Compression would hold events back.
            r.header(ACCEPT, "text/event-stream").header(ACCEPT_ENCODING, "identity")
        };
        let response = self.send(Method::GET, &url, API_TIMEOUT, prepare).await?;
        Ok(Some(Events {
            response,
            parser: Parser::default(),
            account: session.account.clone(),
            // Servers may choose a longer interval, up to 5 minutes or so.
            silence: Duration::from_secs(11 * 60),
        }))
    }
}

/// Uncompressed JSON answers.
const MAX_JSON: usize = 256 << 20;
/// More than any server accepts.
const MAX_MESSAGE: usize = 512 << 20;

struct Events {
    response: Response,
    parser: Parser,
    account: String,
    /// The connection is dead after this long without a ping.
    silence: Duration,
}

impl Events {
    /// Wait until mail changes.
    async fn changed(&mut self) -> BackendResult<()> {
        loop {
            while let Some(event) = self.parser.next() {
                let data: Value = serde_json::from_str(&event.data).unwrap_or_default();
                match event.name.as_str() {
                    "ping" => {
                        if let Some(n) = data["interval"].as_u64().filter(|n| (1..=600).contains(n)) {
                            self.silence = Duration::from_secs(2 * n + 30);
                        }
                    }
                    "state" if data["changed"].get(&self.account).is_some() => return Ok(()),
                    _ => {}
                }
            }
            let piece = timeout(self.silence, self.response.chunk()).await.map_err(|_| stalled())?;
            let Some(piece) = piece.map_err(connection)? else {
                return Err(BackendError::Connection("the event source was closed".into()));
            };
            self.parser.push(&piece)?;
        }
    }
}

/// Waits for changes to an account's mail, on a connection of its own.
pub struct Watcher {
    client: JmapClient,
    events: Option<Events>,
}

impl Watcher {
    pub fn new(client: JmapClient) -> Self {
        Self { client, events: None }
    }

    /// Wait for changes, at most `limit`. Also reports a change after
    /// connecting: nobody told us what happened before.
    pub async fn wait(&mut self, limit: Duration) -> BackendResult<WaitOutcome> {
        let Some(events) = &mut self.events else {
            self.events = self.client.events().await?;
            if self.events.is_none() {
                tokio::time::sleep(limit).await;
                return Ok(WaitOutcome::Timeout);
            }
            return Ok(WaitOutcome::Changed);
        };
        match timeout(limit, events.changed()).await {
            Err(_) => Ok(WaitOutcome::Timeout),
            Ok(Ok(())) => Ok(WaitOutcome::Changed),
            Ok(Err(e)) => {
                self.events = None;
                Err(e)
            }
        }
    }
}

/// The body, uncompressed: a small answer can become any size.
async fn read_body(mut response: Response, max: usize) -> BackendResult<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(piece) = timeout(READ_TIMEOUT, response.chunk()).await.map_err(|_| stalled())?.map_err(connection)? {
        if body.len() + piece.len() > max {
            return Err(BackendError::Protocol(format!("the server's answer is larger than {} MB", max >> 20)));
        }
        body.extend_from_slice(&piece);
    }
    Ok(body)
}

async fn read_json(response: Response) -> BackendResult<Value> {
    let body = read_body(response, MAX_JSON).await?;
    serde_json::from_slice(&body).map_err(|e| BackendError::Protocol(format!("this is not a JMAP server: {e}")))
}

/// Explain an answer that isn't a success.
async fn http_error(response: Response) -> BackendError {
    let status = response.status();
    let body = read_body(response, 1 << 20).await.unwrap_or_default();
    // Problem details (RFC 7807); other bodies are web pages.
    let v: Value = serde_json::from_slice(&body).unwrap_or_default();
    let detail = v["detail"].as_str().or(v["title"].as_str()).unwrap_or_default();
    let text = if detail.is_empty() { status.to_string() } else { format!("{status}: {detail}") };
    let limit = v["type"].as_str() == Some("urn:ietf:params:jmap:error:limit");
    match status.as_u16() {
        401 | 403 => BackendError::Auth(text),
        404 | 410 | 413 => BackendError::Refused(text),
        429 | 502..=504 => BackendError::Connection(text),
        // Too many requests at once; larger ones than allowed aren't made.
        400 if limit && v["limit"].as_str() == Some("maxConcurrentRequests") => BackendError::Connection(text),
        _ => BackendError::Protocol(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(at: &str, api: &str) -> BackendResult<Session> {
        let v = json!({
            "capabilities": {CORE: {"maxObjectsInGet": 1000, "maxObjectsInSet": 50}},
            "accounts": {"a/1": {"accountCapabilities": {MAIL: {}, SUBMISSION: {}}}},
            "primaryAccounts": {MAIL: "a/1"},
            "username": "me",
            "apiUrl": api,
            "downloadUrl": "https://dl.example.org/{accountId}/{blobId}/{name}?type={type}",
            "uploadUrl": "/up/{accountId}/",
            "eventSourceUrl": "/events?types={types}&closeafter={closeafter}&ping={ping}",
            "state": "1",
        });
        Session::parse(&v, &Url::parse(at).unwrap())
    }

    #[test]
    fn session_object() {
        let s = session("https://example.org/.well-known/jmap", "/jmap/").unwrap();
        assert_eq!(s.api.as_str(), "https://example.org/jmap/");
        assert_eq!((s.max_get, s.max_set, s.max_requests), (500, 50, 4));
        assert!(s.can_submit && s.has_events());
        assert_eq!(s.expand(&s.upload, &[]).unwrap().as_str(), "https://example.org/up/a%2F1/");
        let values = [("blobId", "b?1"), ("name", "m.eml"), ("type", "message/rfc822")];
        assert_eq!(
            s.expand(&s.download, &values).unwrap().as_str(),
            "https://dl.example.org/a%2F1/b%3F1/m.eml?type=message%2Frfc822"
        );
    }

    #[test]
    fn the_login_never_travels_in_clear() {
        assert!(session("https://example.org/", "http://example.org/jmap/").is_err());
        assert!(session("https://example.org/", "http://127.0.0.1/jmap/").is_err());
        assert!(session("http://127.0.0.1:8080/", "http://example.org/jmap/").is_err());
        assert!(session("http://127.0.0.1:8080/", "http://[::1]:8080/jmap/").is_ok());
    }

    #[test]
    fn errors() {
        let e = set_error(&json!({"type": "overQuota", "description": "full"}));
        assert!(matches!(e, BackendError::Refused(m) if m == "full (overQuota)"));
        let e = CallError::Method { kind: "serverUnavailable".into(), description: String::new() };
        assert!(BackendError::from(e).is_transient());
    }
}
