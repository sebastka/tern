//! Per-account runtime: local store, outbox and the background tasks that
//! sync with the server (ARCHITECTURE.md §9).
//!
//! * One **worker** task owns the main server connection and serializes all
//!   server work: replaying queued ops, syncing folders, downloading bodies,
//!   sending the outbox. It runs on requests and on the poll interval.
//! * One **IDLE** task per watched folder (INBOX plus `sync.idle_folders`)
//!   holds its own connection and only wakes the worker. JMAP needs a single
//!   one: its events cover the whole account.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tern_config::secrets::SecretError;
use tern_config::{Account, PasswordSource, Profile, TlsMode};
use tern_core::backend::{BackendError, BackendResult, MailBackend, WaitOutcome};
use tern_core::blobs::BlobStore;
use tern_core::store::Store;
use tern_core::sync::{SyncContext, SyncEvent, SyncPhase};
use tern_core::{Flags, Folder, FolderRole, MessageId, ops};
use tern_imap::{Credentials, ImapBackend, ImapSettings, Security, TokenSource};
use tern_jmap::{JmapBackend, JmapClient, JmapSettings, Login, Outgoing, Watcher};
use tern_smtp::{Outbox, SendError};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{info, warn};

use crate::drafts::Autosaves;
use crate::hub::Hub;
use crate::oauth::{OAuth, Source};
use crate::search::BodyIndex;
use crate::types::{AccountState, MessageKey};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Request {
    /// Full sync: replay, folder list, all folders, bodies, outbox.
    Sync,
    /// Sync what changed: the server announced something, not saying where.
    Changes,
    /// Replay queued offline ops soon.
    Replay,
    /// Sync one folder (by server name), e.g. after IDLE reported changes.
    Folder(String),
    /// Download one message body now (the user opened it).
    Body(MessageId),
    /// Send queued outgoing mail.
    Outbox,
}

pub struct AccountRt {
    pub id: String,
    pub config: Account,
    pub store: Arc<Store>,
    pub blobs: Arc<BlobStore>,
    pub outbox: Outbox,
    pub autosaves: Autosaves,
    /// For accounts with `[oauth2]`.
    pub oauth: Option<Arc<OAuth>>,
    /// Full-text index; `None` if it can't be opened (only headers are searched).
    pub index: Option<BodyIndex>,
    /// The message list shows cards: keep snippets.
    snippets: AtomicBool,
    /// The store changed: update `index` and the snippets.
    index_wake: Notify,
    /// Passwords already asked for, while they work.
    passwords: tokio::sync::Mutex<Vec<(PasswordSource, String)>>,
    pub(crate) stopped: AtomicBool,
    /// Configured Sent folder (`sent_folder`, `/`-separated), resolved over
    /// account, profile and tern.toml. Kept current on config reloads.
    pub sent_folder: Mutex<Option<String>>,
    /// While `[autocrypt]` is on, as configured for the account or profile.
    pub(crate) autocrypt: Mutex<Option<crate::autocrypt::State>>,
    /// The account's data directory.
    pub(crate) dir: PathBuf,
    tx: mpsc::UnboundedSender<Request>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl AccountRt {
    pub fn request(&self, r: Request) {
        let _ = self.tx.send(r);
    }

    /// The password from `source`, which is asked only once: it may be a
    /// prompt. IMAP, SMTP and Sieve often share one.
    pub async fn password(&self, source: &PasswordSource) -> Result<String, SecretError> {
        let mut known = self.passwords.lock().await;
        if let Some((_, pw)) = known.iter().find(|(s, _)| s == source) {
            return Ok(pw.clone());
        }
        let pw = tern_config::secrets::resolve(source).await?;
        known.push((source.clone(), pw.clone()));
        Ok(pw)
    }

    /// A login failed: ask again next time.
    pub async fn forget_passwords(&self) {
        self.passwords.lock().await.clear();
    }

    /// Run the background pass over new messages.
    pub fn wake_index(&self) {
        self.index_wake.notify_one();
    }

    /// Does the message list show snippets? Builds missing ones.
    pub fn use_snippets(&self, on: bool) {
        if !self.snippets.swap(on, Ordering::Relaxed) && on {
            self.index_wake.notify_one();
        }
    }

    /// Server name of the configured Sent folder (levels joined with the
    /// server's delimiter), if one is configured.
    pub fn sent_folder_name(&self) -> tern_core::Result<Option<String>> {
        let Some(name) = self.sent_folder.lock().unwrap_or_else(|p| p.into_inner()).clone() else {
            return Ok(None);
        };
        Ok(Some(name.replace('/', &self.delimiter()?)))
    }

    /// The folder for saved drafts: the server's `\Drafts` folder, else
    /// `Drafts` next to its Sent folder (created if missing).
    pub fn drafts_folder(&self) -> tern_core::Result<tern_core::FolderId> {
        if let Some(f) = self.store.folder_by_role(FolderRole::Drafts)? {
            return Ok(f.id);
        }
        let delimiter = self.delimiter()?;
        let sent = self.store.folder_by_role(FolderRole::Sent)?;
        let name = match sent.as_ref().and_then(|s| s.parent_name()) {
            Some(parent) => format!("{parent}{delimiter}Drafts"),
            None => "Drafts".into(),
        };
        ops::ensure_folder(&self.store, &name, Some(&delimiter))
    }

    /// Read a message's blob. If the file is gone and the server still has
    /// the message, it is marked as not downloaded: `None`, as for a message
    /// whose body wasn't downloaded yet.
    pub fn read_blob(&self, blob: Option<&str>) -> tern_core::Result<Option<Vec<u8>>> {
        let Some(blob) = blob else { return Ok(None) };
        match self.blobs.get(blob) {
            Ok(raw) => Ok(Some(raw)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self.store.forget_blobs(&[blob.to_owned()])? == 0 {
                    return Err(e.into());
                }
                warn!(account = %self.id, blob, "message file missing; downloading it again");
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Is the folder excluded by the configuration (`[sync] exclude_folders`)?
    pub fn excludes(&self, f: &Folder) -> bool {
        self.config.config.sync.excludes(&f.name, f.delimiter.as_deref().unwrap_or("/"))
    }

    /// The server's hierarchy delimiter (`/` until folders are known).
    pub fn delimiter(&self) -> tern_core::Result<String> {
        Ok(self.store.folders()?.iter().find_map(|f| f.delimiter.clone()).unwrap_or_else(|| "/".into()))
    }

    /// Stop all background tasks (connections are dropped).
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Some(o) = &self.oauth {
            o.cancel();
        }
        for t in self.tasks.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
            t.abort();
        }
    }
}

pub fn security(t: TlsMode) -> (Security, tern_smtp::Security) {
    match t {
        TlsMode::Implicit => (Security::Implicit, tern_smtp::Security::Implicit),
        TlsMode::Starttls => (Security::StartTls, tern_smtp::Security::StartTls),
        TlsMode::InsecurePlaintext => (Security::Plaintext, tern_smtp::Security::Plaintext),
    }
}

/// Open the account's storage and start its tasks.
pub fn start(
    data_dir: &Path,
    index_dir: &Path,
    account: Account,
    profile: &Profile,
    hub: Arc<Hub>,
    rt: &tokio::runtime::Handle,
) -> tern_core::Result<Arc<AccountRt>> {
    let dir = data_dir.join(&account.id);
    let store = Arc::new(Store::open(&dir.join("store.sqlite"))?);
    let compression = profile.config.store.compress.then_some(profile.config.store.compression_level);
    let blobs = Arc::new(BlobStore::open(dir.join("blobs"), compression)?);
    let outbox = Outbox::open(dir.join("outbox"))?;
    let autosaves = Autosaves::open(dir.join("drafts"))?;
    let index = BodyIndex::open(&index_dir.join(&account.id))
        .map_err(|e| warn!(account = %account.id, "no full-text search: {e}"))
        .ok();
    let (tx, rx) = mpsc::unbounded_channel();
    let acc = Arc::new(AccountRt {
        id: account.id.clone(),
        oauth: OAuth::new(&account, &profile.name),
        config: account,
        store,
        blobs,
        outbox,
        autosaves,
        index,
        snippets: AtomicBool::new(false),
        index_wake: Notify::new(),
        passwords: tokio::sync::Mutex::default(),
        stopped: AtomicBool::new(false),
        sent_folder: Mutex::new(None),
        autocrypt: Mutex::new(None),
        dir: dir.clone(),
        tx: tx.clone(),
        tasks: Mutex::new(Vec::new()),
    });
    let indexer = rt.spawn(update_index(acc.clone(), hub.clone()));
    acc.tasks.lock().expect("fresh mutex").push(indexer);
    let table = dir.join("jmap.sqlite");
    let worker = Worker {
        acc: acc.clone(),
        hub,
        rx,
        idle: BTreeSet::new(),
        rt: rt.clone(),
        jmap: None,
        table,
        changes_again: false,
        unreadable: 0,
    };
    let handle = rt.spawn(worker.run());
    acc.tasks.lock().expect("fresh mutex").push(handle);
    // Blob GC after things settled; unreferenced blobs older than a week.
    // Messages whose blob is missing are downloaded again by the next sync.
    let gc_acc = acc.clone();
    let gc = rt.spawn(async move {
        tokio::time::sleep(Duration::from_secs(120)).await;
        let acc = gc_acc;
        let r = tokio::task::spawn_blocking(move || -> tern_core::Result<(usize, usize)> {
            let refs = acc.store.referenced_blobs()?;
            let report = acc.blobs.gc(&refs, Duration::from_secs(7 * 24 * 3600))?;
            Ok((report.deleted, acc.store.forget_blobs(&report.missing)?))
        })
        .await;
        match r {
            Ok(Ok((deleted, lost))) => {
                if deleted > 0 {
                    info!(deleted, "garbage-collected blobs");
                }
                if lost > 0 {
                    warn!(lost, "message files were missing; downloading them again");
                }
            }
            Ok(Err(e)) => warn!("blob garbage collection: {e}"),
            Err(_) => {}
        }
    });
    acc.tasks.lock().expect("fresh mutex").push(gc);
    Ok(acc)
}

/// Keep the full-text index up to date with the store.
async fn update_index(acc: Arc<AccountRt>, hub: Arc<Hub>) {
    const FIRST_RETRY: Duration = Duration::from_secs(10);
    let mut retry = FIRST_RETRY;
    // What was downloaded before.
    acc.index_wake.notify_one();
    loop {
        acc.index_wake.notified().await;
        // More may follow at once.
        tokio::time::sleep(Duration::from_secs(1)).await;
        hub.mail_stored();
        if acc.snippets.load(Ordering::Relaxed) {
            let (a, h) = (acc.clone(), hub.clone());
            let update = move || crate::snippet::update(&a.store, &a.blobs, &a.stopped, || h.rows_dirty(&a.id));
            if let Ok(Err(e)) = tokio::task::spawn_blocking(update).await {
                warn!(account = %acc.id, "snippets: {e}");
            }
        }
        if let Some(state) = acc.autocrypt() {
            let a = acc.clone();
            let learn = move || crate::autocrypt::learn_all(&a, &state);
            if let Ok(Err(e)) = tokio::task::spawn_blocking(learn).await {
                warn!(account = %acc.id, "{e}");
            }
        }
        let a = acc.clone();
        let r = tokio::task::spawn_blocking(move || match &a.index {
            Some(index) => index.update(&a.store, &a.blobs, &a.stopped),
            None => Ok(0),
        })
        .await;
        match r {
            Ok(Ok(changes)) => {
                retry = FIRST_RETRY;
                if changes > 0 {
                    hub.search_dirty(&acc.id);
                }
            }
            // E.g. still in use by this account's previous run, which is
            // stopping after a configuration change.
            Ok(Err(e)) => {
                warn!(account = %acc.id, "{e}");
                tokio::time::sleep(retry).await;
                retry = (retry * 2).min(Duration::from_secs(3600));
                acc.index_wake.notify_one();
            }
            Err(_) => {}
        }
    }
}

struct Worker {
    acc: Arc<AccountRt>,
    hub: Arc<Hub>,
    rx: mpsc::UnboundedReceiver<Request>,
    /// Folders with an IDLE task.
    idle: BTreeSet<String>,
    rt: tokio::runtime::Handle,
    /// With `[jmap]`, once the password is known.
    jmap: Option<JmapClient>,
    /// Message numbers of a JMAP account.
    table: PathBuf,
    /// The server announced changes while a sync was running.
    changes_again: bool,
    /// Folders that couldn't be synced last time: the user knows.
    unreadable: usize,
}

/// Problems with a single folder, as text. Others are errors.
fn one_folder(r: tern_core::Result<()>) -> Result<Option<String>, Failure> {
    match r {
        Ok(()) => Ok(None),
        Err(tern_core::Error::Backend(e)) if e.concerns_one_item() => Ok(Some(e.to_string())),
        Err(e) => Err(e.into()),
    }
}

/// A connection that reports changes.
enum Watch {
    /// In this folder.
    Imap(Box<ImapBackend>, String),
    /// Anywhere in the account.
    Jmap(Box<Watcher>),
}

impl Watch {
    async fn wait(&mut self, limit: Duration) -> BackendResult<WaitOutcome> {
        match self {
            Self::Imap(b, folder) => b.wait_for_changes(folder, limit).await,
            Self::Jmap(w) => w.wait(limit).await,
        }
    }
}

/// How mail leaves.
enum Submitter {
    /// And the password or token it uses.
    Smtp(Box<tern_smtp::Sender>, String),
    Jmap(JmapClient),
}

/// Why a run failed, deciding the retry policy.
enum Failure {
    /// Network trouble: retry with backoff.
    Offline(String),
    /// Needs the user (password command failed, authentication refused):
    /// only retried on an explicit sync or after a long pause.
    NeedsUser(String),
    Other(String),
}

impl From<tern_core::Error> for Failure {
    fn from(e: tern_core::Error) -> Self {
        match e {
            tern_core::Error::Backend(BackendError::Connection(m)) => Failure::Offline(m),
            tern_core::Error::Backend(BackendError::Auth(m)) => {
                Failure::NeedsUser(format!("authentication failed: {m}"))
            }
            e => Failure::Other(e.to_string()),
        }
    }
}

impl From<BackendError> for Failure {
    fn from(e: BackendError) -> Self {
        tern_core::Error::Backend(e).into()
    }
}

/// Folders watched with IDLE per account, INBOX included. Each takes a
/// connection, and servers limit those (Gmail: 15 per account).
const MAX_IDLE: usize = 10;

const MIN_BACKOFF: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(600);

impl Worker {
    fn status(&self, state: AccountState, text: impl Into<String>) {
        self.hub.account_status(&self.acc.id, state, text.into());
    }

    async fn run(mut self) {
        let poll = Duration::from_secs(self.acc.config.config.sync.poll_interval_secs);
        let mut next_poll = Instant::now();
        let mut backoff = MIN_BACKOFF;
        let mut backend: Option<Box<dyn MailBackend>> = None;
        // Outgoing mail queued while the app was closed.
        let _ = self.acc.tx.send(Request::Outbox);
        loop {
            let mut reqs = BTreeSet::new();
            tokio::select! {
                r = self.rx.recv() => match r {
                    Some(r) => { reqs.insert(r); }
                    None => return,
                },
                _ = tokio::time::sleep_until(next_poll) => { reqs.insert(Request::Sync); }
            }
            while let Ok(r) = self.rx.try_recv() {
                reqs.insert(r);
            }
            let full = reqs.contains(&Request::Sync);
            let result = self.handle(&mut backend, reqs).await;
            self.acc.index_wake.notify_one();
            match result {
                Ok(()) => {
                    backoff = MIN_BACKOFF;
                    // Only a completed full sync proves we are up to date.
                    if full {
                        self.status(AccountState::Online, "");
                        next_poll = Instant::now() + poll;
                    }
                }
                Err(Failure::Offline(m)) => {
                    warn!(account = %self.acc.id, "offline: {m}");
                    self.status(AccountState::Offline, m);
                    next_poll = Instant::now() + backoff;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                Err(Failure::NeedsUser(m)) => {
                    warn!(account = %self.acc.id, "{m}");
                    self.status(if self.acc.oauth.is_some() { AccountState::SignIn } else { AccountState::Error }, m);
                    self.acc.forget_passwords().await;
                    backend = None;
                    self.jmap = None;
                    next_poll = Instant::now() + Duration::from_secs(3600);
                }
                Err(Failure::Other(m)) => {
                    warn!(account = %self.acc.id, "sync error: {m}");
                    self.status(AccountState::Error, m);
                    next_poll = Instant::now() + poll;
                }
            }
        }
    }

    async fn connect(&mut self) -> Result<Box<dyn MailBackend>, Failure> {
        if self.acc.config.config.jmap.is_some() {
            let client = self.jmap_client().await?;
            return Ok(Box::new(JmapBackend::new(client, &self.table)?));
        }
        Ok(Box::new(ImapBackend::new(self.imap_settings().await?)))
    }

    /// The JMAP server; everything about it shares one client.
    async fn jmap_client(&mut self) -> Result<JmapClient, Failure> {
        if let Some(c) = &self.jmap {
            return Ok(c.clone());
        }
        let config = &self.acc.config.config;
        let Some(c) = &config.jmap else {
            return Err(Failure::NeedsUser("no JMAP server configured".into()));
        };
        let secret = match c.password.as_ref().or(c.token.as_ref()) {
            Some(s) => Some(
                self.acc.password(s).await.map_err(|e| Failure::NeedsUser(format!("JMAP password or token: {e}")))?,
            ),
            None => None,
        };
        let login = match (secret, &self.acc.oauth) {
            (Some(password), _) if c.password.is_some() => {
                Login::Password { username: config.login_name().to_owned(), password }
            }
            (Some(token), _) => Login::Token(token),
            (None, Some(oauth)) => Login::OAuth(Arc::new(Source(oauth.clone()))),
            (None, None) => return Err(Failure::NeedsUser("no JMAP password configured".into())),
        };
        let client = JmapClient::new(JmapSettings { url: c.url.clone(), login, tls: tern_imap::tls_config() })?;
        self.jmap = Some(client.clone());
        Ok(client)
    }

    async fn imap_settings(&mut self) -> Result<ImapSettings, Failure> {
        let Some(c) = &self.acc.config.config.imap else {
            return Err(Failure::NeedsUser("no IMAP server configured".into()));
        };
        let credentials = match (&c.password, &self.acc.oauth) {
            (None, Some(oauth)) => Credentials::OAuth(Arc::new(Source(oauth.clone()))),
            (None, None) => return Err(Failure::NeedsUser("no IMAP password configured".into())),
            (Some(source), _) => Credentials::Password(
                self.acc.password(source).await.map_err(|e| Failure::NeedsUser(format!("IMAP password: {e}")))?,
            ),
        };
        Ok(ImapSettings {
            host: c.host.clone(),
            port: c.effective_port(),
            security: security(c.tls).0,
            username: c.username.clone(),
            credentials,
            compress: true,
        })
    }

    /// `rejected`: the access token the server just refused.
    async fn smtp_settings(&mut self, rejected: Option<&str>) -> Result<tern_smtp::SmtpSettings, Failure> {
        let Some(c) = &self.acc.config.config.smtp else {
            return Err(Failure::NeedsUser("no SMTP server configured".into()));
        };
        let settings = |password: String, oauth: bool| tern_smtp::SmtpSettings {
            host: c.host.clone(),
            port: c.effective_port(),
            security: security(c.tls).1,
            username: c.username.clone(),
            password,
            oauth,
        };
        let Some(source) = &c.password else {
            let Some(oauth) = &self.acc.oauth else {
                return Err(Failure::NeedsUser("no SMTP password configured".into()));
            };
            return Ok(settings(Source(oauth.clone()).token(rejected).await?, true));
        };
        let pw = self.acc.password(source).await.map_err(|e| Failure::NeedsUser(format!("SMTP password: {e}")))?;
        Ok(settings(pw, false))
    }

    fn events(&self) -> impl Fn(SyncEvent) + Send + Sync + use<> {
        let hub = self.hub.clone();
        let acc = self.acc.clone();
        move |e| match e {
            SyncEvent::FolderListChanged => hub.tree_dirty(),
            SyncEvent::FolderChanged(f) => hub.folder_dirty(&acc.id, f),
            SyncEvent::NewMessages { folder, ids } => hub.new_mail(&acc.id, folder, ids),
            SyncEvent::Progress { folder, phase, done, total } => {
                let name = acc.store.folder(folder).ok().flatten().map(|f| f.name).unwrap_or_default();
                let label = match phase {
                    SyncPhase::Headers => format!("{name} (headers)"),
                    SyncPhase::Bodies => name,
                };
                hub.progress(&acc.id, label, done, total);
            }
        }
    }

    async fn handle(
        &mut self,
        backend: &mut Option<Box<dyn MailBackend>>,
        reqs: BTreeSet<Request>,
    ) -> Result<(), Failure> {
        let full = reqs.contains(&Request::Sync);
        // Sending doesn't need the backend; do it first so mail leaves even when
        // IMAP is down. Its problems are reported but don't stop the sync.
        if full || reqs.contains(&Request::Outbox) {
            self.flush_outbox().await;
        }
        let only_outbox = reqs.iter().all(|r| *r == Request::Outbox);
        if only_outbox && self.acc.store.pending_ops()?.is_empty() {
            return Ok(());
        }
        if backend.is_none() {
            if full {
                self.status(AccountState::Connecting, "");
            }
            *backend = Some(self.connect().await?);
        }
        let b = backend.as_mut().expect("set above").as_mut();
        if full {
            self.status(AccountState::Syncing, "");
        }
        self.replay(b).await?;
        for r in &reqs {
            match r {
                Request::Body(id) => self.fetch_body(b, *id).await?,
                Request::Folder(name) if !full => self.sync_one(b, name).await?,
                _ => {}
            }
        }
        if full || reqs.contains(&Request::Changes) {
            self.full_sync(b).await?;
        }
        // Again after a full sync: there may be new folders to watch.
        if b.caps().idle && (full || self.idle.is_empty()) {
            self.start_idle().await?;
        }
        if std::mem::take(&mut self.changes_again) {
            let _ = self.acc.tx.send(Request::Changes);
        }
        Ok(())
    }

    async fn replay(&mut self, b: &mut dyn MailBackend) -> Result<(), Failure> {
        let mut report = ops::ReplayReport::default();
        let result = ops::replay(&self.acc.store, &self.acc.blobs, b, &mut report).await;
        for d in &report.dropped {
            self.hub.error(format!("{}: gave up on {d}", self.acc.config.config.name));
        }
        // The blob is the only copy left: back to the user it goes.
        for blob in &report.refused_drafts {
            let id = tern_smtp::mime::random_token();
            let restored = self.acc.blobs.get(blob).and_then(|raw| self.acc.autosaves.save_message(&id, &raw));
            match restored {
                Ok(()) => self.hub.draft_refused(&self.acc.id, id),
                Err(e) => self.hub.error(format!("A draft could not be saved on the server or restored: {e}")),
            }
        }
        Ok(result?)
    }

    /// Handle requests that arrived during a long sync, so user actions
    /// don't wait for the initial download to finish.
    async fn interleave(&mut self, b: &mut dyn MailBackend) -> Result<(), Failure> {
        let mut pending = BTreeSet::new();
        while let Ok(r) = self.rx.try_recv() {
            pending.insert(r);
        }
        if pending.is_empty() {
            return Ok(());
        }
        self.replay(b).await?;
        for r in pending {
            match r {
                Request::Body(id) => self.fetch_body(b, id).await?,
                Request::Folder(name) => self.sync_one(b, &name).await?,
                Request::Outbox => self.flush_outbox().await,
                // This sync may be past the folder: once more afterwards.
                Request::Changes => self.changes_again = true,
                Request::Sync | Request::Replay => {}
            }
        }
        Ok(())
    }

    async fn full_sync(&mut self, b: &mut dyn MailBackend) -> Result<(), Failure> {
        let events = self.events();
        let acc = self.acc.clone();
        let exclude = move |f: &Folder| acc.excludes(f);
        let store = self.acc.store.clone();
        let blobs = self.acc.blobs.clone();
        let ctx = SyncContext { store: &store, blobs: &blobs, events: &events, exclude: &exclude };
        let states = ctx.sync_folder_list(b).await?;
        let folders = ctx.sync_order()?;
        // A folder that can't be read (shared without the right to) must not
        // keep the others from being synced.
        let mut unreadable: Vec<(&str, String)> = Vec::new();
        for f in &folders {
            if let Some(s) = states.get(&f.name)
                && ctx.is_current(f, s)?
            {
                continue;
            }
            if let Some(e) = one_folder(ctx.sync_folder(b, f).await)? {
                unreadable.push((&f.name, e));
            }
            self.interleave(b).await?;
        }
        for f in &folders {
            if unreadable.iter().any(|(name, _)| *name == f.name) {
                continue;
            }
            if let Some(e) = one_folder(ctx.fetch_bodies(b, f).await)? {
                unreadable.push((&f.name, e));
            }
            self.acc.index_wake.notify_one();
            self.interleave(b).await?;
        }
        self.hub.progress_done(&self.acc.id);
        for (name, e) in &unreadable {
            warn!(account = %self.acc.id, folder = name, "not synced: {e}");
        }
        if let [(name, e), ..] = unreadable.as_slice()
            && self.unreadable != unreadable.len()
        {
            let more =
                if unreadable.len() > 1 { format!(" (and {} more)", unreadable.len() - 1) } else { String::new() };
            self.hub.error(format!("{}: folder {name} was not synced{more}: {e}", self.acc.config.config.name));
        }
        self.unreadable = unreadable.len();
        Ok(())
    }

    async fn sync_one(&mut self, b: &mut dyn MailBackend, name: &str) -> Result<(), Failure> {
        let Some(folder) = self.acc.store.folder_by_name(name)? else { return Ok(()) };
        if self.acc.excludes(&folder) {
            return Ok(());
        }
        let events = self.events();
        let ctx = SyncContext { store: &self.acc.store, blobs: &self.acc.blobs, events: &events, exclude: &|_| false };
        ctx.sync_folder(b, &folder).await?;
        ctx.fetch_bodies(b, &folder).await?;
        Ok(())
    }

    async fn fetch_body(&mut self, b: &mut dyn MailBackend, id: MessageId) -> Result<(), Failure> {
        let Some(m) = self.acc.store.message(id)? else { return Ok(()) };
        let (Some(uid), None) = (m.uid, &m.blob) else {
            self.hub.body_ready(MessageKey { account: self.acc.id.clone(), id });
            return Ok(());
        };
        let Some(folder) = self.acc.store.folder(m.folder_id)? else { return Ok(()) };
        b.select(&folder.name).await?;
        let bodies = b.fetch_bodies(&folder.name, &[uid]).await?;
        let mut stored = Vec::new();
        for (uid, raw) in &bodies {
            stored.push((*uid, self.acc.blobs.put(raw).map_err(tern_core::Error::from)?));
        }
        self.acc.blobs.sync().map_err(tern_core::Error::from)?;
        self.acc.store.set_blobs(folder.id, &stored)?;
        self.hub.body_ready(MessageKey { account: self.acc.id.clone(), id });
        Ok(())
    }

    /// Send queued mail. Errors are reported to the UI; transient ones are
    /// retried on the next sync.
    async fn flush_outbox(&mut self) {
        let items = match self.acc.outbox.list() {
            Ok(items) => items.into_iter().filter(|i| !i.meta.failed).collect::<Vec<_>>(),
            Err(e) => {
                self.hub.error(format!("outbox: {e}"));
                return;
            }
        };
        if items.is_empty() {
            return;
        }
        let mut submitter = match self.submitter(None).await {
            Ok(s) => s,
            Err(m) => {
                self.hub.sent(false, format!("Mail not sent yet: {m}"));
                return;
            }
        };
        let mut renewed = false;
        for mut item in items {
            let raw = match self.acc.outbox.message(&item.id) {
                Ok(r) => r,
                Err(e) => {
                    self.hub.error(format!("outbox: {e}"));
                    continue;
                }
            };
            // Noted before, in case Tern is stopped in the middle.
            let retry = item.meta.attempts > 0;
            item.meta.attempts += 1;
            if let Err(e) = self.acc.outbox.update(&item) {
                self.hub.error(format!("outbox: {e}"));
                continue;
            }
            let mut result = self.submit(&submitter, &item.meta, retry, &raw).await;
            // Tokens can be revoked before they expire: once more with a new one.
            if matches!(result, Err(SendError::TokenRefused(_))) {
                // A password: ask again next time.
                self.acc.forget_passwords().await;
            }
            if matches!(result, Err(SendError::TokenRefused(_)))
                && !renewed
                && self.acc.oauth.is_some()
                && let Submitter::Smtp(_, refused) = &submitter
            {
                renewed = true;
                match self.submitter(Some(refused)).await {
                    Ok(s) => {
                        submitter = s;
                        result = self.submit(&submitter, &item.meta, retry, &raw).await;
                    }
                    Err(m) => result = Err(SendError::Transient(m)),
                }
            }
            match result {
                Ok(()) => {
                    info!(account = %self.acc.id, id = %item.id, "sent");
                    // Remove first: whatever happens below must never cause
                    // the message to be sent twice.
                    if let Err(e) = self.acc.outbox.remove(&item.id) {
                        warn!("cannot remove sent message {} from the outbox: {e}", item.id);
                        item.meta.failed = true;
                        item.meta.last_error = Some(format!("sent, but could not be removed from the outbox: {e}"));
                        let _ = self.acc.outbox.update(&item);
                    }
                    self.hub.sent(true, format!("Sent: {}", item.meta.subject));
                    if let Err(e) = self.after_send(&item.meta, &raw) {
                        self.hub.error(format!("Sent, but could not file the copy: {e}"));
                    }
                    let _ = self.acc.tx.send(Request::Replay);
                }
                Err(SendError::Transient(e) | SendError::TokenRefused(e)) => {
                    item.meta.last_error = Some(e.clone());
                    let _ = self.acc.outbox.update(&item);
                    self.hub.sent(false, format!("Not sent yet, will retry: {e}"));
                    return;
                }
                Err(SendError::Permanent(e)) => {
                    item.meta.failed = true;
                    item.meta.last_error = Some(e.clone());
                    let _ = self.acc.outbox.update(&item);
                    let mut text = format!("Sending \"{}\" failed: {e}", item.meta.subject);
                    match self.reopen_rejected(&item, &raw) {
                        Ok(true) => text.push_str("\n\nThe message is open again, so you can correct it."),
                        Ok(false) => {}
                        Err(e) => warn!("cannot reopen rejected message {}: {e}", item.id),
                    }
                    self.hub.sent(false, text);
                }
            }
        }
    }

    /// `rejected`: the access token the SMTP server just refused.
    async fn submitter(&mut self, rejected: Option<&str>) -> Result<Submitter, String> {
        let text = |f| match f {
            Failure::NeedsUser(m) | Failure::Offline(m) | Failure::Other(m) => m,
        };
        if self.acc.config.config.smtp.is_none() {
            return self.jmap_client().await.map(Submitter::Jmap).map_err(text);
        }
        let s = self.smtp_settings(rejected).await.map_err(text)?;
        Ok(Submitter::Smtp(Box::new(tern_smtp::Sender::new(&s).map_err(|e| e.to_string())?), s.password))
    }

    async fn submit(
        &self,
        submitter: &Submitter,
        meta: &tern_smtp::OutboxMeta,
        retry: bool,
        raw: &[u8],
    ) -> Result<(), SendError> {
        let client = match submitter {
            Submitter::Smtp(sender, _) => return sender.send(&meta.from, &meta.recipients, raw).await,
            Submitter::Jmap(client) => client,
        };
        let sent_folder = self.acc.sent_folder_name().map_err(|e| SendError::Transient(e.to_string()))?;
        let message = Outgoing {
            from: &meta.from,
            recipients: &meta.recipients,
            raw,
            sent_folder: sent_folder.as_deref(),
            retry,
        };
        match client.submit(message).await {
            // Show the copy, even if the server announces nothing.
            Ok(folder) => {
                if folder.is_some() {
                    let _ = self.acc.tx.send(Request::Changes);
                }
                Ok(())
            }
            Err(BackendError::Refused(m)) => Err(SendError::Permanent(m)),
            Err(e) => Err(SendError::Transient(e.to_string())),
        }
    }

    /// Open a message the server rejected in a composer again. False if that
    /// isn't possible; it then stays in the outbox, marked as failed.
    fn reopen_rejected(&self, item: &tern_smtp::OutboxItem, raw: &[u8]) -> std::io::Result<bool> {
        if item.meta.draft_state.is_empty() {
            return Ok(false);
        }
        let id = tern_smtp::mime::random_token();
        let draft = crate::drafts::from_rejected(raw, &item.meta.recipients, &item.meta.draft_state);
        self.acc.autosaves.save_message(&id, &draft)?;
        // Out of the outbox before the composer opens; it opens in any case.
        let removed = self.acc.outbox.remove(&item.id);
        self.hub.draft_refused(&self.acc.id, id);
        removed.map(|()| true)
    }

    /// Best-effort bookkeeping after a successful send: copy to Sent and mark
    /// the replied-to message \Answered, the forwarded one $Forwarded.
    fn after_send(&self, meta: &tern_smtp::OutboxMeta, raw: &[u8]) -> tern_core::Result<()> {
        if meta.save_to_sent {
            let sent = match self.acc.sent_folder_name()? {
                Some(name) => Some(ops::ensure_folder(&self.acc.store, &name, Some(&self.acc.delimiter()?))?),
                None => self.acc.store.folder_by_role(FolderRole::Sent)?.map(|f| f.id),
            };
            if let Some(sent) = sent {
                ops::append(&self.acc.store, &self.acc.blobs, sent, raw, Flags::SEEN)?;
                self.hub.folder_dirty(&self.acc.id, sent);
            }
        }
        for (message, flag) in [(meta.reply_to_message, Flags::ANSWERED), (meta.forwarded_message, Flags::FORWARDED)] {
            let Some(m) = message else { continue };
            ops::set_flags(&self.acc.store, &[m], flag, Flags::empty())?;
            if let Some(msg) = self.acc.store.message(m)? {
                self.hub.folder_dirty(&self.acc.id, msg.folder_id);
            }
        }
        Ok(())
    }

    /// Watch INBOX and the folders matching `idle_folders`, as far as they
    /// aren't watched yet.
    async fn start_idle(&mut self) -> Result<(), Failure> {
        if self.acc.config.config.jmap.is_some() {
            if self.idle.insert(String::new()) {
                let watcher = Watcher::new(self.jmap_client().await?);
                self.watch("all folders".into(), Watch::Jmap(Box::new(watcher)), Request::Changes);
            }
            return Ok(());
        }
        // These connections are silent; compression would only cost memory.
        let settings = ImapSettings { compress: false, ..self.imap_settings().await? };
        let sync = &self.acc.config.config.sync;
        let mut folders: Vec<Folder> = self.acc.store.folders()?;
        folders.retain(|f| {
            f.selectable
                && !self.acc.excludes(f)
                && (f.role == Some(FolderRole::Inbox) || sync.idles(&f.name, f.delimiter.as_deref().unwrap_or("/")))
        });
        folders.sort_by_key(|f| f.role != Some(FolderRole::Inbox));
        for folder in folders.into_iter().map(|f| f.name) {
            if self.idle.contains(&folder) {
                continue;
            }
            if self.idle.len() >= MAX_IDLE {
                warn!(account = %self.acc.id, "idle_folders matches more than {MAX_IDLE} folders; the rest are polled");
                break;
            }
            self.idle.insert(folder.clone());
            let backend = Box::new(ImapBackend::new(settings.clone()));
            self.watch(folder.clone(), Watch::Imap(backend, folder.clone()), Request::Folder(folder));
        }
        Ok(())
    }

    /// Make `request` whenever `watch` reports changes.
    fn watch(&self, what: String, mut watch: Watch, request: Request) {
        let tx = self.acc.tx.clone();
        let account = self.acc.id.clone();
        let mut sign_ins = self.acc.oauth.as_ref().map(|o| o.sign_ins());
        let with_password = self.acc.oauth.is_none();
        let handle = self.rt.spawn(async move {
            let mut last = None::<Instant>;
            loop {
                match watch.wait(Duration::from_secs(25 * 60)).await {
                    Ok(WaitOutcome::Changed) => {
                        // Some servers never stop announcing: once a second
                        // is enough.
                        let pause = last.map(|l| Duration::from_secs(1).saturating_sub(l.elapsed()));
                        tokio::time::sleep(pause.unwrap_or_default()).await;
                        last = Some(Instant::now());
                        if tx.send(request.clone()).is_err() {
                            return;
                        }
                    }
                    Ok(WaitOutcome::Timeout) => {}
                    // The worker tells the user; it logged in with the same.
                    Err(BackendError::Auth(_)) if with_password => {
                        tokio::time::sleep(Duration::from_secs(3600)).await;
                    }
                    Err(BackendError::Auth(_)) => {
                        // Go on once the user has signed in again.
                        let Some(s) = &mut sign_ins else { return };
                        if s.changed().await.is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        info!(%account, watching = %what, "interrupted: {e}");
                        tokio::time::sleep(Duration::from_secs(60)).await;
                    }
                }
            }
        });
        self.acc.tasks.lock().unwrap_or_else(|p| p.into_inner()).push(handle);
    }
}
