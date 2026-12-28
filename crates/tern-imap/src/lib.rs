//! IMAP4rev1 backend for Tern, on top of `async-imap`, and a ManageSieve
//! client ([`sieve`]).
//!
//! The session connects lazily and reconnects after connection errors, so the
//! sync engine and the offline queue can simply retry. All mailbox names
//! crossing this API are UTF-8; modified UTF-7 is only used on the wire.

mod conn;
pub mod sieve;
pub mod utf7;

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_imap::imap_proto::rfc4315::UidSetMember;
use async_imap::imap_proto::{
    self, AttributeValue, MailboxDatum, NameAttribute, Response, ResponseCode, Status, StatusAttribute,
};
use async_imap::{Authenticator, Client, Session};
use async_trait::async_trait;
pub use tern_core::backend::TokenSource;
use tern_core::backend::{BackendError, BackendResult, MailBackend, WaitOutcome};
use tern_core::model::*;
use tokio::io::AsyncWriteExt;
use tracing::{debug, info};

use crate::conn::{Conn, Progress};

pub use conn::{crypto_provider, tls_config};

/// Connection security.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security {
    Implicit,
    StartTls,
    /// Only for local test servers (enforced by config validation).
    Plaintext,
}

#[derive(Clone)]
pub enum Credentials {
    Password(String),
    /// Log in with SASL XOAUTH2.
    OAuth(Arc<dyn TokenSource>),
}

#[derive(Clone)]
pub struct ImapSettings {
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub username: String,
    pub credentials: Credentials,
    /// Compress the connection if the server can.
    pub compress: bool,
}

impl fmt::Debug for ImapSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImapSettings")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("security", &self.security)
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// A connection on which nothing moves for this long is treated as dead. A
/// slow one isn't.
const OP_TIMEOUT: Duration = Duration::from_secs(120);

pub struct ImapBackend {
    settings: ImapSettings,
    session: Option<Session<Conn>>,
    caps: BackendCaps,
    list_status: Option<String>,
    /// EXISTS of the currently selected mailbox, to skip `1:*` fetches on
    /// empty folders.
    selected: Option<(String, u32)>,
    /// The server refused an extension it had announced: don't try again.
    no_compress: bool,
    no_list_status: bool,
}

/// What a session was opened with.
struct Opened {
    session: Session<Conn>,
    caps: BackendCaps,
    /// Return options for LIST, if the server has LIST-STATUS.
    list_status: Option<String>,
}

/// SASL XOAUTH2, as Google and Microsoft define it.
struct Xoauth2 {
    /// Sent once; a second challenge describes an error and wants an empty
    /// answer.
    response: Option<String>,
}

impl Authenticator for Xoauth2 {
    type Response = String;
    fn process(&mut self, _challenge: &[u8]) -> String {
        self.response.take().unwrap_or_default()
    }
}

type ImapErr = async_imap::error::Error;

/// Text from a server, for the status line and the log.
fn shorten(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(300).collect()
}

fn map_err(e: ImapErr) -> BackendError {
    match e {
        // The parser's errors contain everything received, mail included.
        ImapErr::Io(e) if e.kind() == std::io::ErrorKind::Other => {
            BackendError::Protocol("unreadable answer from the server".into())
        }
        ImapErr::Io(e) if e.kind() == std::io::ErrorKind::InvalidData => BackendError::Protocol(e.to_string()),
        ImapErr::Io(e) => BackendError::Connection(e.to_string()),
        ImapErr::ConnectionLost => BackendError::Connection("connection lost".into()),
        ImapErr::No(m) => BackendError::Refused(shorten(&m)),
        ImapErr::Bad(m) => BackendError::Protocol(format!("BAD {}", shorten(&m))),
        e => BackendError::Protocol(e.to_string()),
    }
}

fn silent() -> ImapErr {
    ImapErr::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, "server did not answer"))
}

async fn timed<T>(progress: &Progress, fut: impl Future<Output = Result<T, ImapErr>>) -> Result<T, ImapErr> {
    progress.watch(OP_TIMEOUT, fut).await.unwrap_or_else(|| Err(silent()))
}

/// Quote a string for an IMAP command (RFC 3501 quoted string).
fn quote(s: &str) -> Result<String, BackendError> {
    if s.contains(['\r', '\n', '\0']) {
        return Err(BackendError::Protocol("mailbox name contains a line break".into()));
    }
    Ok(format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
}

/// Compact UID set: `1:5,7,9:12`.
pub fn uid_set(uids: &[u32]) -> String {
    let mut sorted = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut parts = Vec::new();
    let mut i = 0;
    while i < sorted.len() {
        let start = sorted[i];
        let mut end = start;
        while i + 1 < sorted.len() && sorted[i + 1] == end + 1 {
            i += 1;
            end = sorted[i];
        }
        parts.push(if start == end { start.to_string() } else { format!("{start}:{end}") });
        i += 1;
    }
    parts.join(",")
}

/// Servers limit the length of a command (often to 8 KB): several sets, if one
/// would be too long.
fn uid_sets(uids: &[u32]) -> Vec<String> {
    const MAX: usize = 4000;
    let whole = uid_set(uids);
    let mut sets = Vec::new();
    let mut rest = whole.as_str();
    while rest.len() > MAX {
        let at = rest[..MAX].rfind(',').expect("a member is shorter than this");
        sets.push(rest[..at].to_owned());
        rest = &rest[at + 1..];
    }
    sets.push(rest.to_owned());
    sets
}

/// The members of a set from the server, which shouldn't have more than `max`.
fn expand(set: &[UidSetMember], max: usize) -> Option<Vec<u32>> {
    let mut uids = Vec::new();
    for m in set {
        let range = match m {
            UidSetMember::Uid(u) => *u..=*u,
            UidSetMember::UidRange(r) => r.clone(),
        };
        uids.extend(range.take(max + 1 - uids.len().min(max)));
        if uids.len() > max {
            return None;
        }
    }
    Some(uids)
}

/// A FETCH response, as far as Tern asks for it.
#[derive(Default)]
struct Fetched {
    uid: Option<u32>,
    flags: Flags,
    keywords: Vec<String>,
    size: u32,
    modseq: Option<u64>,
    date: Option<i64>,
    /// The message, or its header.
    data: Option<Vec<u8>>,
}

impl Fetched {
    fn new(attributes: &[AttributeValue<'_>]) -> Self {
        let mut f = Self::default();
        for a in attributes {
            match a {
                AttributeValue::Uid(u) => f.uid = Some(*u),
                AttributeValue::Flags(names) => {
                    (f.flags, f.keywords) = Flags::from_imap(names.iter().map(|n| n.as_ref()));
                }
                AttributeValue::Rfc822Size(n) => f.size = *n,
                AttributeValue::ModSeq(n) => f.modseq = Some(*n),
                AttributeValue::InternalDate(d) => f.date = internal_date(d),
                AttributeValue::BodySection { data: Some(d), .. } => f.data = Some(d.to_vec()),
                _ => {}
            }
        }
        f
    }
}

/// ` 5-Oct-2026 10:00:00 +0200`
fn internal_date(text: &str) -> Option<i64> {
    let parsed = jiff::fmt::strtime::parse("%d-%b-%Y %H:%M:%S %z", text.trim()).ok()?;
    Some(parsed.to_timestamp().ok()?.as_second())
}

fn flag_list(flags: Flags) -> String {
    format!("({})", flags.names().join(" "))
}

impl ImapBackend {
    /// Create a backend; no connection is made until first use.
    pub fn new(settings: ImapSettings) -> Self {
        Self {
            settings,
            session: None,
            caps: BackendCaps::default(),
            selected: None,
            list_status: None,
            no_compress: false,
            no_list_status: false,
        }
    }

    /// Connect and log in now (to check credentials).
    pub async fn connect(&mut self) -> BackendResult<()> {
        self.session().await.map(|_| ())
    }

    /// Connect up to the point where the server expects a login.
    async fn dial(&self) -> BackendResult<Client<Conn>> {
        let s = &self.settings;
        let name = format!("{}:{}", s.host, s.port);
        match tokio::time::timeout(OP_TIMEOUT, self.dial_unlimited()).await {
            Ok(r) => r.map_err(|e| match map_err(e) {
                BackendError::Connection(m) => BackendError::Connection(format!("{name}: {m}")),
                e => e,
            }),
            Err(_) => Err(BackendError::Connection(format!("{name}: the server did not answer"))),
        }
    }

    async fn dial_unlimited(&self) -> Result<Client<Conn>, ImapErr> {
        let s = &self.settings;
        let tcp = conn::tcp(&s.host, s.port).await?;
        let tls = async |tcp| {
            conn::tls_wrap(&s.host, tcp).await.map_err(|e| match e.kind() {
                // Not what `map_err` takes these for.
                std::io::ErrorKind::InvalidData | std::io::ErrorKind::Other => {
                    std::io::Error::new(std::io::ErrorKind::ConnectionAborted, e.to_string())
                }
                _ => e,
            })
        };
        let mut client = match s.security {
            Security::Implicit => Client::new(tls(tcp).await?.for_imap()),
            Security::Plaintext => Client::new(Conn::plain(tcp).for_imap()),
            Security::StartTls => {
                let mut plain = Client::new(Conn::plain(tcp).for_imap());
                read_greeting(&mut plain).await?;
                plain.run_command_and_check_ok("STARTTLS", None).await?;
                let tcp = plain.into_inner().into_tcp().expect("not encrypted yet");
                return Ok(Client::new(tls(tcp).await?.for_imap()));
            }
        };
        read_greeting(&mut client).await?;
        Ok(client)
    }

    async fn login(&self) -> BackendResult<Session<Conn>> {
        let user = &self.settings.username;
        let refused = |e| match e {
            // Not about the password (RFC 5530): the next attempt may work.
            ImapErr::No(m) if ["[UNAVAILABLE]", "[INUSE]", "[LIMIT]", "[SERVERBUG]"].iter().any(|c| m.contains(c)) => {
                BackendError::Connection(shorten(&m))
            }
            ImapErr::No(m) | ImapErr::Bad(m) => BackendError::Auth(shorten(&m)),
            e => map_err(e),
        };
        let source = match &self.settings.credentials {
            Credentials::Password(password) => {
                let client = self.dial().await?;
                let login = async { client.login(user, password).await.map_err(|(e, _)| e) };
                return timed(&Progress::default(), login).await.map_err(refused);
            }
            Credentials::OAuth(source) => source,
        };
        let mut rejected: Option<String> = None;
        loop {
            let token = source.token(rejected.as_deref()).await?;
            let auth = Xoauth2 { response: Some(format!("user={user}\x01auth=Bearer {token}\x01\x01")) };
            let client = self.dial().await?;
            let r =
                timed(&Progress::default(), async { client.authenticate("XOAUTH2", auth).await.map_err(|(e, _)| e) })
                    .await;
            match r.map_err(refused) {
                // Tokens can be revoked before they expire: once more with a
                // new one.
                Err(BackendError::Auth(m)) if rejected.is_none() => {
                    debug!("access token refused: {m}");
                    rejected = Some(token);
                }
                r => return r,
            }
        }
    }

    async fn open(&mut self) -> BackendResult<Opened> {
        let mut session = self.login().await?;
        let c = timed(&Progress::default(), session.capabilities()).await.map_err(map_err)?;
        let caps = BackendCaps {
            condstore: c.has_str("CONDSTORE") || c.has_str("QRESYNC"),
            qresync: c.has_str("QRESYNC"),
            idle: c.has_str("IDLE"),
            move_: c.has_str("MOVE"),
            uidplus: c.has_str("UIDPLUS"),
        };
        let list_status = c.has_str("LIST-STATUS").then(|| {
            let special_use = if c.has_str("SPECIAL-USE") { "SPECIAL-USE " } else { "" };
            let modseq = if caps.condstore { " HIGHESTMODSEQ" } else { "" };
            format!("{special_use}STATUS (MESSAGES UIDNEXT UIDVALIDITY{modseq})")
        });
        let compress = self.settings.compress && !self.no_compress && c.has_str("COMPRESS=DEFLATE");
        if compress {
            let deflate = session.get_mut().deflate();
            match timed(&Progress::default(), session.compress(deflate)).await {
                Ok(s) => session = s,
                Err(e) => {
                    // The session is gone with the error.
                    debug!("COMPRESS failed, going on without: {e}");
                    self.no_compress = true;
                    session = self.login().await?;
                }
            }
        }
        let compressed = compress && !self.no_compress;
        info!(host = %self.settings.host, ?caps, list_status = list_status.is_some(), compressed, "IMAP session established");
        Ok(Opened { session, caps, list_status })
    }

    async fn session(&mut self) -> BackendResult<&mut Session<Conn>> {
        if self.session.is_none() {
            let opened = self.open().await?;
            self.caps = opened.caps;
            self.list_status = opened.list_status;
            self.selected = None;
            self.session = Some(opened.session);
        }
        Ok(self.session.as_mut().expect("just set"))
    }

    /// Convert a command result; connection errors drop the session so the
    /// next call reconnects.
    fn done<T>(&mut self, r: Result<T, ImapErr>) -> BackendResult<T> {
        self.checked(r.map_err(map_err))
    }

    fn checked<T>(&mut self, r: BackendResult<T>) -> BackendResult<T> {
        r.map_err(|e| {
            if matches!(e, BackendError::Connection(_) | BackendError::Protocol(_)) {
                debug!(%e, "dropping IMAP session");
                self.session = None;
                self.selected = None;
            }
            e
        })
    }

    /// Select `folder` unless it already is; returns its EXISTS count.
    async fn ensure_selected(&mut self, folder: &str) -> BackendResult<u32> {
        match &self.selected {
            Some((f, n)) if f == folder => Ok(*n),
            _ => Ok(self.select(folder).await?.exists),
        }
    }
}

async fn read_greeting(client: &mut Client<Conn>) -> Result<(), ImapErr> {
    client.read_response().await?.map(|_| ()).ok_or(ImapErr::ConnectionLost)
}

/// Source → destination UIDs from COPYUID, or (empty, destination) from
/// APPENDUID.
type UidMapping = Option<(Vec<u32>, Vec<u32>)>;

/// Run a command whose answers don't matter. `uids`: how many a COPYUID or
/// APPENDUID may have.
async fn run_collect(s: &mut Session<Conn>, cmd: &str, uids: usize) -> Result<UidMapping, ImapErr> {
    run(s, cmd, uids, |_| {}).await
}

/// Run a command and pass on every untagged response up to its completion.
///
/// Only a tagged OK is a success. async-imap's own functions for SEARCH,
/// FETCH, STORE and EXPUNGE stop at any tagged line and at the end of the
/// connection, which then looks like an empty folder.
async fn run(
    s: &mut Session<Conn>,
    cmd: &str,
    uids: usize,
    on: impl FnMut(&Response<'_>),
) -> Result<UidMapping, ImapErr> {
    let progress = s.get_mut().progress();
    timed(&progress, async {
        let id = s.run_command(cmd).await?;
        collect_until_done(s, &id, uids, on).await
    })
    .await
}

async fn run_fetch(s: &mut Session<Conn>, uids: &[u32], query: &str) -> Result<Vec<Fetched>, ImapErr> {
    let mut found = Vec::new();
    for set in uid_sets(uids) {
        found.extend(fetch_set(s, &set, query).await?);
    }
    Ok(found)
}

async fn fetch_set(s: &mut Session<Conn>, set: &str, query: &str) -> Result<Vec<Fetched>, ImapErr> {
    let mut found = Vec::new();
    run(s, &format!("UID FETCH {set} {query}"), 0, |r| {
        if let Response::Fetch(_, attributes) = r {
            found.push(Fetched::new(attributes));
        }
    })
    .await?;
    Ok(found)
}

async fn mark_deleted(s: &mut Session<Conn>, set: &str) -> Result<(), ImapErr> {
    run_collect(s, &format!("UID STORE {set} +FLAGS.SILENT (\\Deleted)"), 0).await.map(|_| ())
}

/// Read responses until the tagged completion of `id`, picking up a COPYUID
/// or APPENDUID response code on the way (MOVE sends COPYUID untagged).
async fn collect_until_done(
    s: &mut Session<Conn>,
    id: &imap_proto::RequestId,
    uids: usize,
    mut on: impl FnMut(&Response<'_>),
) -> Result<UidMapping, ImapErr> {
    let mut mapping = None;
    loop {
        let r = s.read_response().await?.ok_or(ImapErr::ConnectionLost)?;
        let (done, outcome) = match r.parsed() {
            Response::Done { tag, status, outcome } if tag == id => (Some(status), outcome),
            Response::Data { outcome, .. } => {
                on(r.parsed());
                (None, outcome)
            }
            r => {
                on(r);
                continue;
            }
        };
        match &outcome.code {
            Some(ResponseCode::CopyUid(_, src, dst)) => mapping = expand(src, uids).zip(expand(dst, uids)),
            Some(ResponseCode::AppendUid(_, dst)) => mapping = expand(dst, uids).map(|dst| (Vec::new(), dst)),
            _ => {}
        }
        if let Some(status) = done {
            let info = outcome.information.as_deref().unwrap_or("").to_owned();
            return match status {
                Status::Ok => Ok(mapping),
                Status::No => Err(ImapErr::No(info)),
                _ => Err(ImapErr::Bad(info)),
            };
        }
    }
}

/// Folders and (with LIST-STATUS) their state, by wire name.
#[derive(Default)]
struct Listing {
    folders: Vec<RemoteFolder>,
    states: HashMap<String, FolderStatus>,
}

/// INBOX in one spelling; other names as they are, except that the parser
/// leaves the escapes of quoted strings in.
fn wire_key(name: &str) -> String {
    if name.eq_ignore_ascii_case("INBOX") {
        return "INBOX".to_owned();
    }
    let mut out = String::with_capacity(name.len());
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(match c {
            '\\' => chars.next_if(|n| matches!(n, '"' | '\\')).unwrap_or(c),
            c => c,
        });
    }
    out
}

impl Listing {
    fn add(&mut self, r: &Response<'_>) {
        match r {
            Response::MailboxData(MailboxDatum::List(l)) => {
                let mut role = None;
                let mut selectable = true;
                for a in &l.name_attributes {
                    match a {
                        NameAttribute::NoSelect => selectable = false,
                        NameAttribute::Extension(e) if e.eq_ignore_ascii_case("\\NonExistent") => {
                            // Only the parent of others.
                            selectable = false
                        }
                        NameAttribute::All => role = Some(FolderRole::All),
                        NameAttribute::Archive => role = Some(FolderRole::Archive),
                        NameAttribute::Drafts => role = Some(FolderRole::Drafts),
                        NameAttribute::Flagged => role = Some(FolderRole::Flagged),
                        NameAttribute::Junk => role = Some(FolderRole::Junk),
                        NameAttribute::Sent => role = Some(FolderRole::Sent),
                        NameAttribute::Trash => role = Some(FolderRole::Trash),
                        _ => {}
                    }
                }
                // The wire name for now: STATUS refers to it.
                let name = wire_key(&l.name);
                if name == "INBOX" {
                    role = Some(FolderRole::Inbox);
                }
                let delimiter = l.delimiter.as_deref().map(str::to_owned);
                self.folders.push(RemoteFolder { name, delimiter, role, selectable, status: None });
            }
            Response::MailboxData(MailboxDatum::Status { mailbox, status }) => {
                let mut st = FolderStatus::default();
                let (mut exists, mut uidvalidity) = (None, None);
                for a in status {
                    match a {
                        StatusAttribute::Messages(n) => exists = Some(*n),
                        StatusAttribute::UidNext(n) => st.uidnext = Some(*n),
                        StatusAttribute::UidValidity(n) => uidvalidity = Some(*n),
                        StatusAttribute::HighestModSeq(n) => st.highestmodseq = Some(*n),
                        _ => {}
                    }
                }
                if let (Some(exists), Some(uidvalidity)) = (exists, uidvalidity) {
                    self.states.insert(wire_key(mailbox), FolderStatus { exists, uidvalidity, ..st });
                }
            }
            _ => {}
        }
    }

    fn finish(mut self) -> Vec<RemoteFolder> {
        for f in &mut self.folders {
            f.status = self.states.remove(&f.name);
            f.name = utf7::decode(&f.name);
        }
        self.folders.sort_by(|a, b| a.name.cmp(&b.name));
        self.folders.dedup_by(|a, b| a.name == b.name);
        self.folders
    }
}

async fn run_list(s: &mut Session<Conn>, cmd: &str) -> BackendResult<Vec<RemoteFolder>> {
    let mut listing = Listing::default();
    run(s, cmd, 0, |r| listing.add(r)).await.map_err(map_err)?;
    let folders = listing.finish();
    // Every account has one. What isn't listed is deleted here.
    if !folders.iter().any(|f| f.name == "INBOX") {
        return Err(BackendError::Protocol("the server's list of folders has no INBOX".into()));
    }
    Ok(folders)
}

#[async_trait]
impl MailBackend for ImapBackend {
    fn caps(&self) -> BackendCaps {
        self.caps
    }

    async fn list_folders(&mut self) -> BackendResult<Vec<RemoteFolder>> {
        // Connect first: capabilities are only known afterwards.
        self.session().await?;
        if let Some(options) = self.list_status.clone().filter(|_| !self.no_list_status) {
            let s = self.session().await?;
            let r = run_list(s, &format!("LIST \"\" \"*\" RETURN ({options})")).await;
            match r {
                // Announced, but it doesn't work: the plain command does.
                Err(e @ (BackendError::Refused(_) | BackendError::Protocol(_))) => {
                    debug!("LIST with STATUS failed: {e}");
                    self.no_list_status = true;
                }
                r => return self.checked(r),
            }
        }
        let s = self.session().await?;
        let r = run_list(s, "LIST \"\" \"*\"").await;
        self.checked(r)
    }

    async fn select(&mut self, folder: &str) -> BackendResult<FolderStatus> {
        // Connect first: capabilities are only known afterwards.
        self.session().await?;
        let condstore = self.caps.condstore;
        let name = quote(&utf7::encode(folder))?;
        let cmd = format!("SELECT {name}{}", if condstore { " (CONDSTORE)" } else { "" });
        let mut st = FolderStatus::default();
        let mut uidvalidity = None;
        let s = self.session().await?;
        // Unilateral responses from earlier commands are irrelevant now.
        while s.unsolicited_responses.try_recv().is_ok() {}
        let r = run(s, &cmd, 0, |r| match r {
            Response::MailboxData(MailboxDatum::Exists(n)) => st.exists = *n,
            Response::Data { outcome, .. } => match &outcome.code {
                Some(ResponseCode::UidValidity(n)) => uidvalidity = Some(*n),
                Some(ResponseCode::UidNext(n)) => st.uidnext = Some(*n),
                Some(ResponseCode::HighestModSeq(n)) if condstore => st.highestmodseq = Some(*n),
                _ => {}
            },
            _ => {}
        })
        .await;
        self.selected = None;
        self.done(r)?;
        st.uidvalidity = uidvalidity.ok_or_else(|| BackendError::Protocol(format!("no UIDVALIDITY for {folder}")))?;
        self.selected = Some((folder.to_owned(), st.exists));
        Ok(st)
    }

    async fn uids(&mut self, folder: &str) -> BackendResult<Vec<u32>> {
        if self.ensure_selected(folder).await? == 0 {
            return Ok(Vec::new());
        }
        let s = self.session().await?;
        let mut v: Vec<u32> = Vec::new();
        let r = run(s, "UID SEARCH ALL", 0, |r| {
            if let Response::MailboxData(MailboxDatum::Search(uids)) = r {
                v.extend(uids);
            }
        })
        .await;
        self.done(r)?;
        v.sort_unstable();
        v.dedup();
        Ok(v)
    }

    async fn fetch_headers(&mut self, folder: &str, uids: &[u32]) -> BackendResult<Vec<RemoteHeader>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_selected(folder).await?;
        let query = if self.caps.condstore {
            "(UID FLAGS RFC822.SIZE INTERNALDATE MODSEQ BODY.PEEK[HEADER])"
        } else {
            "(UID FLAGS RFC822.SIZE INTERNALDATE BODY.PEEK[HEADER])"
        };
        let s = self.session().await?;
        let r = run_fetch(s, uids, query).await;
        let headers = self.done(r)?.into_iter().filter_map(|f| {
            Some(RemoteHeader {
                uid: f.uid?,
                flags: f.flags,
                keywords: f.keywords,
                size: f.size,
                modseq: f.modseq,
                internal_date: f.date,
                // Flags of others may be sent along.
                header: f.data?,
            })
        });
        Ok(headers.collect())
    }

    async fn fetch_flags(&mut self, folder: &str, changed_since: Option<u64>) -> BackendResult<Vec<RemoteFlags>> {
        if self.ensure_selected(folder).await? == 0 {
            return Ok(Vec::new());
        }
        let query = match changed_since {
            Some(m) => format!("(UID FLAGS MODSEQ) (CHANGEDSINCE {m})"),
            None if self.caps.condstore => "(UID FLAGS MODSEQ)".to_owned(),
            None => "(UID FLAGS)".to_owned(),
        };
        let s = self.session().await?;
        let r = fetch_set(s, "1:*", &query).await;
        let flags = self
            .done(r)?
            .into_iter()
            .filter_map(|f| Some(RemoteFlags { uid: f.uid?, flags: f.flags, keywords: f.keywords, modseq: f.modseq }));
        Ok(flags.collect())
    }

    async fn fetch_bodies(&mut self, folder: &str, uids: &[u32]) -> BackendResult<Vec<(u32, Vec<u8>)>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_selected(folder).await?;
        let s = self.session().await?;
        let r = run_fetch(s, uids, "(UID BODY.PEEK[])").await;
        Ok(self.done(r)?.into_iter().filter_map(|f| Some((f.uid?, f.data?))).collect())
    }

    async fn store_flags(&mut self, folder: &str, uids: &[u32], add: Flags, remove: Flags) -> BackendResult<()> {
        if uids.is_empty() {
            return Ok(());
        }
        self.ensure_selected(folder).await?;
        let s = self.session().await?;
        let r = async {
            for set in uid_sets(uids) {
                for (sign, flags) in [('+', add), ('-', remove)].into_iter().filter(|(_, f)| !f.is_empty()) {
                    run_collect(s, &format!("UID STORE {set} {sign}FLAGS.SILENT {}", flag_list(flags)), 0).await?;
                }
            }
            Ok(())
        }
        .await;
        self.done(r)
    }

    async fn move_messages(&mut self, from: &str, uids: &[u32], to: &str) -> BackendResult<Vec<Option<u32>>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_selected(from).await?;
        let caps = self.caps;
        let target = quote(&utf7::encode(to))?;
        let s = self.session().await?;
        let mut map: HashMap<u32, u32> = HashMap::new();
        let r = async {
            for set in uid_sets(uids) {
                let verb = if caps.move_ { "MOVE" } else { "COPY" };
                let mapping = run_collect(s, &format!("UID {verb} {set} {target}"), uids.len()).await?;
                if let Some((src, dst)) = mapping.filter(|(src, dst)| src.len() == dst.len()) {
                    map.extend(src.into_iter().zip(dst));
                }
                if caps.move_ {
                    continue;
                }
                mark_deleted(s, &set).await?;
                if caps.uidplus {
                    run_collect(s, &format!("UID EXPUNGE {set}"), 0).await?;
                } else {
                    // Without UIDPLUS a plain EXPUNGE could also remove other
                    // messages marked \\Deleted by another client; leave the
                    // marked originals for the next expunge instead.
                    tracing::warn!(folder = from, "server lacks MOVE and UIDPLUS; originals stay marked \\Deleted");
                }
            }
            Ok(())
        }
        .await;
        // Our own changes make the cached EXISTS stale.
        self.selected = None;
        self.done(r)?;
        Ok(uids.iter().map(|u| map.get(u).copied()).collect())
    }

    async fn expunge(&mut self, folder: &str, uids: &[u32]) -> BackendResult<()> {
        if uids.is_empty() {
            return Ok(());
        }
        self.ensure_selected(folder).await?;
        let uidplus = self.caps.uidplus;
        let s = self.session().await?;
        let r = async {
            for set in uid_sets(uids) {
                mark_deleted(s, &set).await?;
                if uidplus {
                    run_collect(s, &format!("UID EXPUNGE {set}"), 0).await?;
                }
            }
            if !uidplus {
                run_collect(s, "EXPUNGE", 0).await?;
            }
            Ok(())
        }
        .await;
        self.selected = None;
        self.done(r)
    }

    async fn create_folder(&mut self, name: &str) -> BackendResult<()> {
        let wire = quote(&utf7::encode(name))?;
        let s = self.session().await?;
        let r = run_collect(s, &format!("CREATE {wire}"), 0).await;
        match self.done(r) {
            Ok(_) => {}
            // Already there (another client, or an earlier attempt that
            // succeeded but whose answer was lost): fine.
            Err(BackendError::Refused(m)) => {
                if !self.list_folders().await?.iter().any(|f| f.name == name) {
                    return Err(BackendError::Refused(m));
                }
            }
            Err(e) => return Err(e),
        }
        // So that other clients show it too; not essential.
        let s = self.session().await?;
        let r = run_collect(s, &format!("SUBSCRIBE {wire}"), 0).await;
        if let Err(e) = self.done(r) {
            debug!(folder = name, "SUBSCRIBE failed: {e}");
        }
        Ok(())
    }

    async fn append(&mut self, folder: &str, flags: Flags, raw: &[u8]) -> BackendResult<Option<u32>> {
        let target = quote(&utf7::encode(folder))?;
        let s = self.session().await?;
        let progress = s.get_mut().progress();
        let r = timed(&progress, async {
            let id = s.run_command(format!("APPEND {target} {} {{{}}}", flag_list(flags), raw.len())).await?;
            match s.read_response().await?.ok_or(ImapErr::ConnectionLost)?.parsed() {
                Response::Continue { .. } => {}
                Response::Done { outcome, .. } => {
                    return Err(ImapErr::No(outcome.information.as_deref().unwrap_or("APPEND refused").to_owned()));
                }
                _ => return Err(ImapErr::Append),
            }
            let stream = s.get_mut();
            stream.write_all(raw).await?;
            stream.write_all(b"\r\n").await?;
            stream.flush().await?;
            collect_until_done(s, &id, 1, |_| {}).await
        })
        .await;
        self.selected = None;
        let mapping = self.done(r)?;
        Ok(mapping.and_then(|(_, dst)| dst.first().copied()))
    }

    async fn wait_for_changes(&mut self, folder: &str, timeout: Duration) -> BackendResult<WaitOutcome> {
        self.select(folder).await?;
        if !self.caps.idle {
            tokio::time::sleep(timeout).await;
            return Ok(WaitOutcome::Timeout);
        }
        let session = self.session.take().expect("selected above");
        self.selected = None;
        let mut handle = session.idle();
        timed(&Progress::default(), handle.init()).await.map_err(map_err)?;
        let outcome = {
            let (fut, _stop) = handle.wait_with_timeout(timeout);
            match fut.await.map_err(map_err)? {
                async_imap::extensions::idle::IdleResponse::NewData(_) => WaitOutcome::Changed,
                _ => WaitOutcome::Timeout,
            }
        };
        let session = timed(&Progress::default(), handle.done()).await.map_err(map_err)?;
        self.session = Some(session);
        Ok(outcome)
    }

    async fn logout(&mut self) {
        if let Some(mut s) = self.session.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), s.logout()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_sets() {
        assert_eq!(uid_set(&[5, 1, 2, 3, 7, 9, 10, 11, 3]), "1:3,5,7,9:11");
        assert_eq!(uid_set(&[42]), "42");
        let scattered: Vec<u32> = (1..5000).map(|n| n * 100_000).collect();
        let sets = uid_sets(&scattered);
        assert!(sets.len() > 10 && sets.iter().all(|s| s.len() <= 4000));
        assert_eq!(sets.join(","), uid_set(&scattered));
    }

    #[test]
    fn sets_from_the_server() {
        use UidSetMember::{Uid, UidRange};
        assert_eq!(expand(&[Uid(3), UidRange(5..=7)], 4), Some(vec![3, 5, 6, 7]));
        assert_eq!(expand(&[Uid(3), UidRange(5..=7)], 3), None);
        assert_eq!(expand(&[UidRange(1..=u32::MAX), UidRange(1..=u32::MAX)], 2), None);
    }

    #[test]
    fn dates() {
        assert_eq!(internal_date(" 5-Oct-2026 12:00:00 +0200"), Some(1_791_194_400));
        assert_eq!(internal_date("05-Oct-2026 10:00:00 +0000"), Some(1_791_194_400));
        assert_eq!(internal_date("yesterday"), None);
    }

    #[test]
    fn quoting() {
        assert_eq!(quote("a\"b\\c").unwrap(), "\"a\\\"b\\\\c\"");
        assert!(quote("a\r\nb").is_err());
    }
}
