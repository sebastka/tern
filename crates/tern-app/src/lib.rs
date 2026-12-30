//! UI-agnostic application facade (ARCHITECTURE.md §4).
//!
//! Frontends talk only to [`App`]: commands are plain method calls, results
//! and changes arrive as [`Event`]s through the callback given to
//! [`App::new`], on a runtime thread. Read models (folder tree, message list
//! windows) are synchronous reads of the local store: the UI never waits for
//! the network.

mod account;
mod autocrypt;
mod avatar;
mod cache;
pub mod compose;
pub mod crypto;
mod dbus;
pub mod drafts;
mod export;
pub mod format;
mod groups;
mod hub;
mod logging;
mod notify;
mod oauth;
pub mod render;
mod search;
mod sieve;
mod snippet;
mod sort;
mod source;
mod subjects;
mod time;
mod tree;
pub mod types;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, Weak};
use std::time::Duration;

use tern_autocrypt::Advice;
use tern_config::{AvatarLookup, ConfigWatcher, Dirs, GlobalConfig, Profile};
use tern_core::lock::{LockError, ProfileLock};
use tern_core::thread::ThreadRow;
use tern_core::{Flags, ops};
use tern_pgp::Gpg;
use tern_pgp::smime::Gpgsm;
use tracing::{info, warn};

use crate::account::{AccountRt, Request};
use crate::crypto::{Crypto, OwnKey};
pub use crate::export::{ExportOptions, export_mail};
use crate::hub::Hub;
use crate::render::{RenderOptions, Rendered};
pub use crate::types::*;
pub use tern_config::{ConfigFile, ConfigSpan, ConfigToken};
pub use tern_core::export::{ExportFormat, ExportReport};

pub const URL_SCHEME: &str = "tern-msg";

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("profile {0:?} is already open in another Tern window")]
    AlreadyRunning(String),
    #[error("no profile named {0:?}")]
    NoSuchProfile(String),
    #[error("{0}")]
    Other(String),
}

struct ProfileState {
    name: String,
    config: Option<Profile>,
    accounts: Vec<Arc<AccountRt>>,
    /// Problems in the profile's files.
    issues: Vec<String>,
    /// Problems in tern.toml.
    global_issues: Vec<String>,
    /// Problems with the configured OpenPGP keys and S/MIME certificates.
    pgp_issues: Vec<String>,
    /// Sender pictures, cached in this profile's cache directory.
    avatars: Arc<avatar::Avatars>,
    /// Desktop notifications; `None` without a notification server.
    notifier: Option<Arc<notify::Notifier>>,
    _lock: ProfileLock,
    _watcher: Option<ConfigWatcher>,
    _dbus: Option<zbus::Connection>,
}

impl ProfileState {
    /// The account's OpenPGP settings: `[pgp]`, else the key that Tern created
    /// or imported for Autocrypt.
    fn pgp(&self, account: &tern_config::Account) -> Option<tern_config::PgpConfig> {
        let configured = self.config.as_ref().and_then(|p| account.pgp(&p.config));
        configured.cloned().or_else(|| self.accounts.iter().find(|a| a.id == account.id)?.autocrypt()?.own_key())
    }

    fn all_issues(&self) -> Vec<String> {
        self.global_issues.iter().chain(&self.issues).chain(&self.pgp_issues).cloned().collect()
    }
}

fn issue_strings(e: &tern_config::ConfigErrors) -> Vec<String> {
    e.0.iter().map(|i| i.to_string()).collect()
}

impl Drop for ProfileState {
    fn drop(&mut self) {
        for a in &self.accounts {
            a.stop();
        }
    }
}

#[derive(Default)]
struct ListState {
    folder: Option<FolderKey>,
    threaded: bool,
    query: String,
    /// Search all folders of the account.
    all_folders: bool,
    filter: ListFilter,
    /// With a filter on: rows already shown stay until the list is reopened
    /// (opening an unread message must not make it vanish).
    sticky: HashSet<i64>,
    rows: Vec<ThreadRow>,
    groups: Vec<ListGroup>,
}

impl ListState {
    /// Does the list show messages of all folders? Only searches can.
    fn everywhere(&self) -> bool {
        self.all_folders && !self.query.is_empty()
    }

    /// The folder to read from the store, `None` for all.
    fn scope(&self) -> Option<i64> {
        self.folder.as_ref().filter(|_| !self.everywhere()).map(|f| f.folder)
    }
}

struct Inner {
    dirs: Dirs,
    hub: Arc<Hub>,
    rt: tokio::runtime::Handle,
    global: RwLock<GlobalConfig>,
    profile: Mutex<Option<ProfileState>>,
    list: Mutex<ListState>,
    /// Days from Monday to the first day of the week.
    week_start: AtomicU8,
    /// Rendered messages, bounded by `[memory] message_cache_mb`. Decrypted
    /// content stays here (memory only).
    cache: Mutex<cache::RenderCache>,
    current: Mutex<Option<MessageKey>>,
    remote_allowed: Mutex<HashSet<MessageKey>>,
    /// Subjects learnt by decrypting, by blob. Like all decrypted content,
    /// only in memory.
    subjects: Mutex<HashMap<String, String>>,
    subject_work: Mutex<subjects::Work>,
    drafts: Mutex<HashMap<String, OpenDraft>>,
}

/// What the core keeps about a draft while it is written.
#[derive(Default)]
struct OpenDraft {
    /// Autosaves with a lower number are outdated: they run in the background
    /// and may finish after a newer one, or after the draft was sent.
    revision: u64,
    /// Attachments of the message it was opened from.
    held: Arc<drafts::Held>,
    /// The blob of that message, to find them again after a crash.
    source_blob: Option<String>,
    /// The blob of the saved draft: message ids can be reused once another
    /// client deleted it, and then name a different message.
    saved_blob: Option<String>,
    /// An autosave failed; the user was told once.
    warned: bool,
}

/// Numbers for requests and autosaves, increasing.
fn next_number() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Settings a frontend needs before it starts its toolkit (they can't change
/// at runtime).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupSettings {
    /// `[memory] spare_renderer`
    pub spare_renderer: bool,
}

/// Read [`StartupSettings`] from tern.toml (defaults if missing or invalid;
/// the App reports config problems later).
pub fn startup_settings() -> StartupSettings {
    let g = tern_config::load_global(&Dirs::from_env().config).unwrap_or_default();
    StartupSettings { spare_renderer: g.memory.spare_renderer }
}

pub struct App {
    inner: Arc<Inner>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl App {
    /// Create the app with XDG directories from the environment. `sink`
    /// receives events on runtime threads.
    pub fn new(sink: impl Fn(Event) + Send + Sync + 'static) -> Self {
        Self::with_dirs(Dirs::from_env(), sink)
    }

    pub fn with_dirs(dirs: Dirs, sink: impl Fn(Event) + Send + Sync + 'static) -> Self {
        // Mail, and what the log says about it, is nobody else's business.
        for dir in [&dirs.data, &dirs.state, &dirs.cache] {
            if let Err(e) = tern_core::lock::private_dir(dir) {
                eprintln!("tern: {}: {e}", dir.display());
            }
        }
        logging::init(&dirs.logs());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("tern-rt")
            .enable_all()
            .build()
            .expect("tokio runtime");
        let global = tern_config::load_global(&dirs.config).unwrap_or_default();
        let inner = Arc::new(Inner {
            dirs,
            hub: Arc::new(Hub::new(Arc::new(sink))),
            rt: runtime.handle().clone(),
            list: Mutex::new(ListState { threaded: global.ui.threaded, ..Default::default() }),
            week_start: AtomicU8::new(0),
            global: RwLock::new(global),
            profile: Mutex::new(None),
            cache: Mutex::new(cache::RenderCache::default()),
            current: Mutex::new(None),
            remote_allowed: Mutex::new(HashSet::new()),
            subjects: Mutex::new(HashMap::new()),
            subject_work: Mutex::default(),
            drafts: Mutex::new(HashMap::new()),
        });
        runtime.spawn(ticker(Arc::downgrade(&inner)));
        info!("Tern {} started", env!("CARGO_PKG_VERSION"));
        Self { inner, runtime: Some(runtime) }
    }

    // ------------------------------------------------------------- profiles

    /// Profiles and whether the picker can be skipped. `requested` is the
    /// `--profile` argument.
    pub fn startup_info(&self, requested: Option<&str>) -> StartupInfo {
        let dirs = &self.inner.dirs;
        let profiles = tern_config::list_profiles(&dirs.config);
        let (global, issues) = match tern_config::load_global(&dirs.config) {
            Ok(g) => (g, Vec::new()),
            Err(e) => (GlobalConfig::default(), e.0.iter().map(|i| i.to_string()).collect()),
        };
        let auto_profile = match requested {
            Some(p) => Some(p.to_owned()),
            None if profiles.len() == 1 => profiles.first().cloned(),
            None if !global.ask_on_startup.0 => global.default_profile.clone().filter(|p| profiles.contains(p)),
            None => None,
        };
        StartupInfo { profiles, auto_profile, issues }
    }

    /// The profile used last (for preselection in the picker).
    pub fn last_profile(&self) -> Option<String> {
        std::fs::read_to_string(self.inner.dirs.state.join("last_profile")).ok().map(|s| s.trim().to_owned())
    }

    /// Lock and open a profile, start syncing its accounts.
    pub fn open_profile(&self, name: &str) -> Result<(), OpenError> {
        let inner = &self.inner;
        if !tern_config::list_profiles(&inner.dirs.config).iter().any(|p| p == name) {
            return Err(OpenError::NoSuchProfile(name.to_owned()));
        }
        let profile_lock = ProfileLock::acquire(&inner.dirs.lock_file(name)).map_err(|e| match e {
            LockError::Held => OpenError::AlreadyRunning(name.to_owned()),
            e => OpenError::Other(e.to_string()),
        })?;
        let _ = std::fs::create_dir_all(&inner.dirs.state);
        let _ = std::fs::write(inner.dirs.state.join("last_profile"), name);

        let (config, issues) = match tern_config::load_profile(&inner.dirs.config, name) {
            Ok(p) => (Some(p), Vec::new()),
            Err(e) => (None, issue_strings(&e)),
        };
        let global_issues =
            tern_config::load_global(&inner.dirs.config).err().map(|e| issue_strings(&e)).unwrap_or_default();
        let accounts = config.as_ref().map(|p| inner.start_accounts(p, &[])).unwrap_or_default();

        let weak = Arc::downgrade(inner);
        let watcher = ConfigWatcher::spawn(&inner.dirs.config, move || {
            if let Some(inner) = weak.upgrade() {
                inner.reload();
                inner.check_keys();
            }
        })
        .map_err(|e| warn!("config watcher: {e}"))
        .ok();

        let sink = inner.hub.sink.clone();
        let dbus = inner
            .rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(3), dbus::serve(name, sink)).await })
            .map_err(|_| "timeout".to_owned())
            .and_then(|r| r.map_err(|e| e.to_string()))
            .map_err(|e| warn!("D-Bus single-instance service unavailable: {e}"))
            .ok();
        let notifier = inner
            .rt
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(3), notify::Notifier::connect(inner.hub.sink.clone())).await
            })
            .map_err(|_| "timeout".to_owned())
            .and_then(|r| r.map_err(|e| e.to_string()))
            .map_err(|e| warn!("desktop notifications unavailable: {e}"))
            .ok();

        let state = ProfileState {
            name: name.to_owned(),
            config,
            accounts,
            issues,
            global_issues,
            pgp_issues: Vec::new(),
            avatars: Arc::new(avatar::Avatars::new(inner.dirs.profile_cache(name).join("avatars"))),
            notifier,
            _lock: profile_lock,
            _watcher: watcher,
            _dbus: dbus,
        };
        let issues = state.all_issues();
        *lock(&inner.profile) = Some(state);
        info!(profile = name, "profile opened");
        for i in &issues {
            warn!("configuration problem: {i}");
        }
        inner.hub.emit(Event::ConfigChanged { issues });
        inner.hub.emit(Event::FolderTreeChanged);
        inner.check_keys();
        // The accounts run already, but only now can they be found.
        inner.hub.mail_stored();
        for acc in inner.accounts() {
            match acc.autosaves.list() {
                Ok(ids) if !ids.is_empty() => {
                    let inner = inner.clone();
                    inner.rt.clone().spawn(async move {
                        for id in ids {
                            inner.recover_draft(&acc, &id).await;
                        }
                    });
                }
                Ok(_) => {}
                Err(e) => warn!("autosaved drafts: {e}"),
            }
        }
        Ok(())
    }

    /// Ask the process that has `profile` open to show its window.
    pub fn raise_existing(&self, profile: &str, activation_token: &str) -> bool {
        self.inner
            .rt
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(3), dbus::raise_existing(profile, activation_token)).await
            })
            .map(|r| r.is_ok())
            .unwrap_or(false)
    }

    /// Ask the process that has `profile` open to write to a `mailto:` link.
    pub fn compose_existing(&self, profile: &str, url: &str, activation_token: &str) -> bool {
        self.inner
            .rt
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(3), dbus::compose_existing(profile, url, activation_token))
                    .await
            })
            .map(|r| r.is_ok())
            .unwrap_or(false)
    }

    pub fn profile_name(&self) -> Option<String> {
        lock(&self.inner.profile).as_ref().map(|p| p.name.clone())
    }

    pub fn config_issues(&self) -> Vec<String> {
        lock(&self.inner.profile).as_ref().map(ProfileState::all_issues).unwrap_or_default()
    }

    /// The config files as they are now, for display: the account's, or
    /// tern.toml and profile.toml if `account` is empty.
    pub fn config_files(&self, account: &str) -> Vec<ConfigFileView> {
        let (profile, issues) = match lock(&self.inner.profile).as_ref() {
            Some(p) => (p.name.clone(), p.all_issues()),
            None => return Vec::new(),
        };
        let config = &self.inner.dirs.config;
        let paths = if account.is_empty() {
            vec![config.join("tern.toml"), config.join("profiles").join(&profile).join("profile.toml")]
        } else {
            tern_config::ConfigFile::account_path(config, &profile, account).into_iter().collect()
        };
        let view = |path: std::path::PathBuf| {
            let prefix = format!("{}: ", path.display());
            let problems = issues.iter().filter_map(|i| i.strip_prefix(&prefix)).map(str::to_owned).collect();
            ConfigFileView { file: tern_config::ConfigFile::read(path), problems }
        };
        paths.into_iter().map(view).collect()
    }

    pub fn accounts(&self) -> Vec<AccountInfo> {
        let p = lock(&self.inner.profile);
        let Some(p) = p.as_ref() else { return Vec::new() };
        let Some(profile) = &p.config else { return Vec::new() };
        profile
            .accounts
            .iter()
            .map(|a| {
                let pgp = p.pgp(a);
                let pgp = pgp.as_ref();
                let smime = a.config.smime.as_ref();
                AccountInfo {
                    id: a.id.clone(),
                    name: a.config.name.clone(),
                    email: a.config.email.clone(),
                    sign_by_default: pgp.is_some_and(|p| p.sign_by_default),
                    encrypt_when_possible: pgp.is_some_and(|p| p.encrypt_when_possible),
                    has_pgp_key: pgp.is_some(),
                    autocrypt: a.autocrypt(&profile.config).is_some(),
                    smime_encrypt_when_possible: smime.is_some_and(|s| s.encrypt_when_possible),
                    has_smime_key: smime.is_some(),
                    can_archive: a.archive(&profile.config).is_some(),
                    has_sieve: a.config.sieve.is_some(),
                    compose_format: a.compose_format(&profile.config, &self.inner.global_config()).into(),
                }
            })
            .collect()
    }

    /// The first day of the week where the user lives, for date sections: 1
    /// (Monday, the default) to 7 (Sunday). Only frontends know the locale.
    pub fn set_week_start(&self, day: u8) {
        self.inner.week_start.store(day.clamp(1, 7) - 1, Ordering::Relaxed);
    }

    /// UI preferences from `tern.toml`.
    pub fn prefer_plain_text(&self) -> bool {
        self.inner.global.read().unwrap_or_else(|p| p.into_inner()).ui.prefer_plain_text
    }

    pub fn threaded_by_default(&self) -> bool {
        self.inner.global.read().unwrap_or_else(|p| p.into_inner()).ui.threaded
    }

    /// `[ui] layout`: the message to the right of the list instead of below.
    pub fn wide_layout(&self) -> bool {
        self.inner.global_config().ui.layout == tern_config::WindowLayout::Wide
    }

    /// `[ui] menu`: the menus behind a button instead of in a menu bar.
    pub fn menu_button(&self) -> bool {
        self.inner.global_config().ui.menu == tern_config::MenuStyle::Button
    }

    /// `[ui] close_to_tray`: closing the main window hides it in the system tray.
    pub fn close_to_tray(&self) -> bool {
        self.inner.global_config().ui.close_to_tray
    }

    /// `[ui] dark_html`: darken HTML mail while the desktop is dark.
    pub fn dark_html(&self) -> bool {
        self.inner.global_config().ui.dark_html
    }

    /// Message list columns and sort order (`[ui.message_list]`). Re-read
    /// on `Event::ConfigChanged`.
    pub fn list_layout(&self) -> ListLayout {
        let g = self.inner.global.read().unwrap_or_else(|p| p.into_inner());
        let l = &g.ui.message_list;
        ListLayout {
            columns: l.columns.iter().map(|&c| c.into()).collect(),
            sort_by: l.sort_by.into(),
            descending: l.sort_order == tern_config::SortOrder::Desc,
            cards: l.style == tern_config::ListStyle::Cards,
        }
    }

    // ------------------------------------------------------------ read models

    /// Accounts in the configured order (`account_order`).
    pub fn folder_tree(&self) -> Vec<FolderNode> {
        let mut out = Vec::new();
        for acc in self.inner.accounts() {
            let folders = tree::hide_excluded(acc.store.folders().unwrap_or_default(), |f| acc.excludes(f));
            let sent = acc.sent_folder_name().ok().flatten();
            tree::append_account(&mut out, &acc.id, &acc.config.config.name, &folders, sent.as_deref());
        }
        out
    }

    /// Make `folder` the current message list. An empty `query` lists all
    /// messages, otherwise search results (flat), with `all_folders` from the
    /// whole account. Rows are in the configured order. Returns the row count.
    pub fn open_list(
        &self,
        folder: FolderKey,
        threaded: bool,
        query: &str,
        all_folders: bool,
        filter: ListFilter,
    ) -> u32 {
        let mut l = lock(&self.inner.list);
        l.folder = Some(folder);
        l.threaded = threaded;
        l.query = query.trim().to_owned();
        l.all_folders = all_folders;
        l.filter = filter;
        l.sticky.clear();
        self.inner.recompute_list(&mut l);
        l.rows.len() as u32
    }

    /// Date sections of the current list (empty unless sorted by date and
    /// `group_by_date` is on). Re-read after `open_list` and `ListChanged`.
    pub fn list_groups(&self) -> Vec<ListGroup> {
        lock(&self.inner.list).groups.clone()
    }

    pub fn close_list(&self) {
        *lock(&self.inner.list) = ListState::default();
    }

    pub fn list_count(&self) -> u32 {
        lock(&self.inner.list).rows.len() as u32
    }

    /// A window of the current list.
    pub fn list_rows(&self, offset: u32, count: u32) -> Vec<MessageRow> {
        let (account, window, everywhere) = {
            let l = lock(&self.inner.list);
            let Some(folder) = &l.folder else { return Vec::new() };
            let start = (offset as usize).min(l.rows.len());
            let end = (start + count as usize).min(l.rows.len());
            (folder.account.clone(), l.rows[start..end].to_vec(), l.everywhere())
        };
        let Some(acc) = self.inner.account(&account) else { return Vec::new() };
        let folders = acc.store.folder_names().unwrap_or_default();
        let cards = self.inner.global_config().ui.message_list.style == tern_config::ListStyle::Cards;
        let decrypted = lock(&self.inner.subjects);
        window
            .iter()
            .filter_map(|r| {
                let m = acc.store.message(r.id).ok().flatten()?;
                let e = &m.envelope;
                let (folder, role) = folders.get(&m.folder_id).cloned().unwrap_or_default();
                Some(MessageRow {
                    key: MessageKey { account: account.clone(), id: m.id },
                    depth: r.depth,
                    thread_size: r.thread_size,
                    date: e.date,
                    from: e.from.first().map(|a| a.short().to_owned()).unwrap_or_default(),
                    to: e.to.first().map(|a| a.short().to_owned()).unwrap_or_default(),
                    subject: m.blob.as_ref().and_then(|b| decrypted.get(b)).unwrap_or(&e.subject).clone(),
                    unread: !m.flags.contains(Flags::SEEN),
                    flagged: m.flags.contains(Flags::FLAGGED),
                    answered: m.flags.contains(Flags::ANSWERED),
                    forwarded: m.flags.contains(Flags::FORWARDED),
                    has_attachments: e.has_attachments,
                    encrypted: e.encrypted,
                    snippet: m
                        .blob
                        .as_deref()
                        .filter(|_| cards)
                        .and_then(|b| acc.store.snippet(b).ok().flatten())
                        .unwrap_or_default(),
                    size: m.size,
                    draft: role == Some(tern_core::FolderRole::Drafts),
                    folder: if everywhere { folder } else { String::new() },
                })
            })
            .collect()
    }

    /// Position of a message in the current list (to keep the selection
    /// across refreshes).
    pub fn list_index_of(&self, key: &MessageKey) -> Option<u32> {
        let l = lock(&self.inner.list);
        if l.folder.as_ref().is_none_or(|f| f.account != key.account) {
            return None;
        }
        l.rows.iter().position(|r| r.id == key.id).map(|i| i as u32)
    }

    /// The next unread message of the current list after (or before) index
    /// `from`, going on at the other end. `None`: start at that end.
    pub fn next_unread(&self, from: Option<u32>, forward: bool) -> Option<u32> {
        let (account, scope, mut rows) = {
            let l = lock(&self.inner.list);
            (l.folder.as_ref()?.account.clone(), l.scope(), l.rows.iter().map(|r| r.id).collect::<Vec<_>>())
        };
        let unread = self.inner.account(&account)?.store.unread_ids(scope).ok()?;
        let count = rows.len();
        let mut from = from.map(|f| f as usize).filter(|f| *f < count);
        if !forward {
            rows.reverse();
            from = from.map(|f| count - 1 - f);
        }
        let start = from.map_or(0, |f| f + 1);
        let found = (start..count).chain(0..from.unwrap_or(0)).find(|&i| unread.contains(&rows[i]))?;
        Some(if forward { found } else { count - 1 - found } as u32)
    }

    // ------------------------------------------------------------- messages

    /// Render a message; the result arrives as `Event::MessageLoaded`.
    pub fn open_message(&self, key: MessageKey, allow_remote: bool) {
        *lock(&self.inner.current) = Some(key.clone());
        if allow_remote {
            lock(&self.inner.remote_allowed).insert(key.clone());
        }
        let inner = self.inner.clone();
        self.inner.rt.spawn(async move { inner.load_message(key).await });
    }

    /// Serve a `tern-msg:` URL: (MIME type, bytes).
    pub fn resource(&self, url: &str) -> Option<(String, Vec<u8>)> {
        let path = url.strip_prefix(URL_SCHEME)?.strip_prefix(':')?.trim_start_matches('/');
        let path = path.split(['?', '#']).next().unwrap_or(path);
        let mut it = path.splitn(4, '/');
        let account = it.next()?;
        let id: i64 = it.next()?.parse().ok()?;
        let kind = it.next()?;
        let rest = it.next();
        let r = self.inner.cached(&MessageKey { account: account.to_owned(), id })?;
        let html = "text/html; charset=utf-8".to_owned();
        match (kind, rest) {
            ("html", _) => r.html_doc.clone().map(|d| (html, d.into_bytes())),
            ("text", _) => Some((html, r.text_doc.clone().into_bytes())),
            ("cid", Some(cid)) => r.cids.get(&render::percent_decode(cid)).map(|(t, d)| (t.clone(), d.clone())),
            _ => None,
        }
    }

    /// An attachment of a loaded message: (file name, bytes).
    pub fn attachment(&self, key: &MessageKey, index: u32) -> Option<(String, Vec<u8>)> {
        let r = self.inner.cached(key)?;
        r.attachments.iter().find(|(a, _)| a.index == index).map(|(a, d)| (a.filename.clone(), d.clone()))
    }

    /// The message exactly as stored (as received from the server), with a
    /// display version for "View Source". `None` if it isn't downloaded yet
    /// (the download is then requested).
    pub fn message_source(&self, key: &MessageKey) -> Option<MessageSource> {
        let acc = self.inner.account(&key.account)?;
        let m = acc.store.message(key.id).ok()??;
        let Some(raw) = acc.read_blob(m.blob.as_deref()).ok()? else {
            acc.request(Request::Body(key.id));
            return None;
        };
        let (text, lines) = source::classify(&raw);
        Some(MessageSource { file_name: source::file_name(&m.envelope.subject), raw, text, lines })
    }

    pub fn mark_read(&self, keys: &[MessageKey], read: bool) {
        let (add, remove) = if read { (Flags::SEEN, Flags::empty()) } else { (Flags::empty(), Flags::SEEN) };
        self.inner.change(keys, |acc, ids| ops::set_flags(&acc.store, ids, add, remove));
    }

    pub fn mark_flagged(&self, keys: &[MessageKey], flagged: bool) {
        let (add, remove) = if flagged { (Flags::FLAGGED, Flags::empty()) } else { (Flags::empty(), Flags::FLAGGED) };
        self.inner.change(keys, |acc, ids| ops::set_flags(&acc.store, ids, add, remove));
    }

    /// Move messages to a folder of the same account.
    pub fn move_messages(&self, keys: &[MessageKey], target: &FolderKey) {
        if keys.iter().any(|k| k.account != target.account) {
            self.inner.hub.error("Moving messages between accounts is not supported".into());
            return;
        }
        self.inner.change(keys, |acc, ids| ops::move_messages(&acc.store, ids, target.folder));
    }

    /// Move to Trash, or delete permanently from Trash.
    pub fn delete_messages(&self, keys: &[MessageKey]) {
        self.inner.change(keys, |acc, ids| ops::delete(&acc.store, ids));
    }

    /// Archive: move to the account's Archive folder, if it has one.
    /// Archive: move each message to the account's `archive` folder pattern
    /// (e.g. `Archive/{year}` with the message's year), creating folders as
    /// needed. Accounts without a pattern are skipped.
    pub fn archive_messages(&self, keys: &[MessageKey]) {
        for (account, group) in group_by_account(keys) {
            let Some(acc) = self.inner.account(&account) else { continue };
            let pattern = {
                let p = lock(&self.inner.profile);
                p.as_ref()
                    .and_then(|p| p.config.as_ref())
                    .and_then(|prof| prof.account(&account).and_then(|a| a.archive(&prof.config)).map(str::to_owned))
            };
            let Some(pattern) = pattern else {
                self.inner.hub.error(format!("{}: no archive folder configured", acc.config.config.name));
                continue;
            };
            if let Err(e) = self.inner.archive(&acc, &group, &pattern) {
                self.inner.hub.error(format!("Archiving failed: {e}"));
            }
        }
    }

    /// Sync all accounts now.
    pub fn sync_now(&self) {
        for a in self.inner.accounts() {
            a.request(Request::Sync);
        }
    }

    /// Sign in to an account that uses OAuth 2.0: `Event::OpenUrl` gives the
    /// address for the browser. The account syncs once the user is done.
    pub fn sign_in(&self, account: &str) {
        let Some(acc) = self.inner.account(account) else { return };
        let Some(oauth) = acc.oauth.clone() else { return };
        let hub = self.inner.hub.clone();
        let result_hub = hub.clone();
        oauth.sign_in(
            &self.inner.rt,
            move |url| hub.emit(Event::OpenUrl { url }),
            move |result| match result {
                Ok(not_kept) => {
                    acc.request(Request::Sync);
                    if let Some(e) = not_kept {
                        result_hub.error(format!(
                            "{}: signed in, but only until Tern closes. The keyring didn't take the sign-in: {e}",
                            acc.config.config.name
                        ));
                    }
                }
                Err(e) => result_hub.error(format!("{}: signing in failed: {e}", acc.config.config.name)),
            },
        );
    }

    /// Look at or change the filter scripts on the account's mail server. The
    /// result arrives as `Event::SieveReply` with the returned request id.
    pub fn sieve(&self, account: &str, action: SieveAction) -> u64 {
        let request = next_number();
        let acc = self.inner.account(account);
        let hub = self.inner.hub.clone();
        self.inner.rt.spawn(async move {
            let reply = match acc {
                Some(acc) => sieve::run(&acc, action).await,
                None => SieveReply {
                    outcome: SieveOutcome::Failed,
                    message: "the account is not running".into(),
                    ..Default::default()
                },
            };
            hub.emit(Event::SieveReply(SieveReply { request, ..reply }));
        });
        request
    }

    /// Look at or change what Autocrypt does for an account. The result
    /// arrives as `Event::AutocryptReply` with the returned request id.
    pub fn autocrypt(&self, account: &str, action: AutocryptAction) -> u64 {
        let request = next_number();
        let inner = self.inner.clone();
        let account = account.to_owned();
        self.inner.rt.spawn(async move {
            let reply = inner.autocrypt(&account, action).await;
            inner.hub.emit(Event::AutocryptReply(AutocryptReply { request, ..reply }));
        });
        request
    }

    // -------------------------------------------------------------- compose

    /// Prepare a reply/forward; the draft arrives as `Event::ComposeReady`.
    pub fn prepare_reply(&self, key: MessageKey, mode: ReplyMode) {
        let inner = self.inner.clone();
        self.inner.rt.spawn(async move {
            let rendered = match inner.cached(&key) {
                Some(r) => Some(r),
                None => inner.render(&key).await,
            };
            let Some(r) = rendered else {
                inner.hub.error("The message body is not downloaded yet".into());
                return;
            };
            let Some(acc) = inner.account(&key.account) else { return };
            let (fmt, sig) = inner.compose_settings(&key.account);
            let mut draft = compose::reply_template(&key, &r, mode, &acc.config.config.email, fmt, sig.as_ref());
            draft.id = tern_smtp::mime::random_token();
            inner.apply_crypto_defaults(&mut draft, r.encrypted, r.method);
            if !draft.encrypt {
                let (to, cc, bcc) = (&draft.to, &draft.cc, &draft.bcc);
                draft.encrypt = inner.recipient_keys(&draft.account, draft.method, to, cc, bcc).await.encrypt;
            }
            // Autocrypt wants encrypted mail to be signed.
            if draft.encrypt && draft.method == CryptoMethod::OpenPgp && acc.autocrypt().is_some() {
                draft.sign |= inner.identity(&draft.account).is_ok_and(|who| who.pgp.is_some());
            }
            inner.hub.emit(Event::ComposeReady(draft));
        });
    }

    /// An empty draft for an account: its editor format, signature and PGP
    /// defaults. It has no recipients yet, so it isn't encrypted; the
    /// composer follows `encrypt_when_possible` with [`Self::recipient_keys`]
    /// as recipients are entered.
    pub fn new_draft(&self, account: &str) -> Draft {
        let (format, sig) = self.inner.compose_settings(account);
        let mut d = Draft {
            id: tern_smtp::mime::random_token(),
            account: account.to_owned(),
            body: compose::new_body(format, sig.as_ref()),
            format,
            ..Default::default()
        };
        self.inner.apply_crypto_defaults(&mut d, false, None);
        d
    }

    /// A new draft with the recipients, subject and text of a `mailto:` link.
    pub fn mailto_draft(&self, account: &str, url: &str) -> Draft {
        let mut d = self.new_draft(account);
        compose::apply_mailto(&mut d, url);
        d
    }

    /// Which recipients in the address fields (free-form, as typed) have an
    /// encryption key (or certificate) here, and whether to encrypt by default.
    /// Quick (local gpg calls), for the composer to follow while the user
    /// types.
    pub fn recipient_keys(&self, account: &str, method: CryptoMethod, to: &str, cc: &str, bcc: &str) -> RecipientKeys {
        self.inner.rt.block_on(self.inner.recipient_keys(account, method, to, cc, bcc))
    }

    /// Convert a draft body when the user switches editor mode.
    pub fn convert_body(&self, body: &str, from: BodyFormat, to: BodyFormat) -> String {
        format::convert(body, from, to)
    }

    /// HTML document previewing a Markdown body as it will be sent.
    pub fn markdown_preview(&self, markdown: &str) -> String {
        format::markdown_preview(markdown)
    }

    /// Build the message (sign/encrypt), put it in the outbox and send it in
    /// the background. Returns a request id: `Event::DraftQueued` reports
    /// whether the message could be built and queued, `Event::SendResult`
    /// later reports the SMTP outcome.
    pub fn send(&self, draft: Draft) -> u64 {
        let request = next_number();
        let inner = self.inner.clone();
        self.inner.rt.spawn(async move {
            let error = inner.send(draft).await.err().unwrap_or_default();
            inner.hub.emit(Event::DraftQueued { request, error });
        });
        request
    }

    /// Keep a copy of a draft being written, so a crash doesn't lose it. In
    /// the background, and quick enough to call every few seconds. The copy is
    /// removed by `save_draft`, `send` and `close_draft`.
    pub fn autosave_draft(&self, draft: Draft) {
        let revision = next_number();
        let inner = self.inner.clone();
        self.inner.rt.spawn(async move {
            if let Err(e) = inner.autosave(&draft, revision).await {
                warn!("autosave: {e}");
                let first = {
                    let mut open = lock(&inner.drafts);
                    open.get_mut(&draft.id).is_some_and(|o| !std::mem::replace(&mut o.warned, true))
                };
                if first {
                    inner.hub.error(format!("The message you are writing is not being autosaved: {e}"));
                }
            }
        });
    }

    /// Save a draft to the account's Drafts folder, replacing the version it
    /// was opened from. The result arrives as `Event::DraftSaved` with the
    /// returned request id.
    pub fn save_draft(&self, draft: Draft) -> u64 {
        let request = next_number();
        let inner = self.inner.clone();
        self.inner.rt.spawn(async move {
            let (error, message) = match inner.save_draft(draft, request).await {
                Ok(key) => (String::new(), Some(key)),
                Err(e) => (e, None),
            };
            inner.hub.emit(Event::DraftSaved { request, error, message });
        });
        request
    }

    /// The composer of this draft was closed: forget its autosave.
    pub fn close_draft(&self, id: &str) {
        self.inner.close_draft(id);
    }

    /// Open a message of the Drafts folder in a composer; it arrives as
    /// `Event::ComposeReady`.
    pub fn edit_draft(&self, key: MessageKey) {
        let inner = self.inner.clone();
        self.inner.rt.spawn(async move {
            match inner.edit_draft(&key).await {
                Ok(d) => inner.hub.emit(Event::ComposeReady(d)),
                Err(e) => inner.hub.error(format!("Cannot open the draft: {e}")),
            }
        });
    }

    /// Stop all background work and release the profile.
    pub fn close_profile(&self) {
        let state = lock(&self.inner.profile).take();
        drop(state);
        *lock(&self.inner.list) = ListState::default();
        lock(&self.inner.cache).clear();
        lock(&self.inner.subjects).clear();
        lock(&self.inner.subject_work).forget();
        // Autosaves may still be running: without the revisions, an outdated
        // one would replace a newer one or bring back a closed draft.
        for o in lock(&self.inner.drafts).values_mut() {
            *o = OpenDraft { revision: o.revision, ..Default::default() };
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.close_profile();
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_secs(2));
        }
    }
}

fn person(a: &tern_core::Address) -> Person {
    Person { name: a.name.clone().unwrap_or_default(), email: a.email.clone() }
}

/// Does the folder hold outgoing mail (Sent, Drafts or the configured Sent
/// folder)? Same rule as the `sent`/`drafts` roles in the folder tree.
fn is_outgoing(acc: &AccountRt, folder: i64) -> bool {
    let Ok(Some(f)) = acc.store.folder(folder) else { return false };
    matches!(f.role, Some(tern_core::FolderRole::Sent | tern_core::FolderRole::Drafts))
        || acc.sent_folder_name().ok().flatten().as_deref() == Some(f.name.as_str())
}

fn group_by_account(keys: &[MessageKey]) -> BTreeMap<String, Vec<MessageKey>> {
    let mut map: BTreeMap<String, Vec<MessageKey>> = BTreeMap::new();
    for k in keys {
        map.entry(k.account.clone()).or_default().push(k.clone());
    }
    map
}

impl Inner {
    fn accounts(&self) -> Vec<Arc<AccountRt>> {
        lock(&self.profile).as_ref().map(|p| p.accounts.clone()).unwrap_or_default()
    }

    fn account(&self, id: &str) -> Option<Arc<AccountRt>> {
        self.accounts().into_iter().find(|a| a.id == id)
    }

    fn crypto(&self) -> Crypto {
        let g = self.global.read().unwrap_or_else(|p| p.into_inner());
        Crypto {
            gpg: Gpg::new(g.gpg.program.clone()).with_wkd(g.gpg.wkd_lookup),
            gpgsm: Gpgsm::new(g.gpgsm.program.clone()).with_crl_checks(g.gpgsm.crl_checks),
        }
    }

    /// Start runtimes for `profile`'s accounts, reusing `keep` entries whose
    /// configuration is unchanged.
    fn start_accounts(&self, profile: &Profile, keep: &[Arc<AccountRt>]) -> Vec<Arc<AccountRt>> {
        let data = self.dirs.profile_data(&profile.name);
        let index = self.dirs.profile_cache(&profile.name).join("search");
        let accounts: Vec<Arc<AccountRt>> = profile
            .accounts
            .iter()
            .filter_map(|a| {
                if let Some(existing) = keep.iter().find(|k| k.id == a.id && k.config == *a) {
                    return Some(existing.clone());
                }
                match account::start(&data, &index, a.clone(), profile, self.hub.clone(), &self.rt) {
                    Ok(rt) => Some(rt),
                    Err(e) => {
                        self.hub.error(format!("{}: cannot open local store: {e}", a.config.name));
                        None
                    }
                }
            })
            .collect();
        self.apply_inherited_settings(profile, &accounts);
        accounts
    }

    /// Check every account's `pgp.key` and `smime.key` against the keyrings
    /// (exists, valid, belongs to the account's address, secret keys reachable) and
    /// report problems with the configuration problems. Runs in the
    /// background: gpg may be slow, and the profile must open regardless.
    fn check_keys(self: &Arc<Self>) {
        let (checks, certs) = {
            let p = lock(&self.profile);
            let Some(prof) = p.as_ref().and_then(|s| s.config.as_ref()) else { return };
            let dir = self.dirs.config.join("profiles").join(&prof.name);
            let certs: Vec<(String, String, String)> = prof
                .accounts
                .iter()
                .filter_map(|a| {
                    let key = &a.config.smime.as_ref()?.key;
                    let file = dir.join("accounts").join(format!("{}.toml", a.id));
                    let label = format!("{}: smime.key {key} ({})", file.display(), a.config.email);
                    Some((label, key.clone(), a.config.email.clone()))
                })
                .collect();
            let keys: Vec<(String, String, String, bool)> = prof
                .accounts
                .iter()
                .filter_map(|a| {
                    let pgp = a.pgp(&prof.config)?;
                    // The file the key is configured in.
                    let file = if a.config.pgp.is_some() {
                        dir.join("accounts").join(format!("{}.toml", a.id))
                    } else {
                        dir.join("profile.toml")
                    };
                    let label = format!("{}: pgp.key {} ({})", file.display(), pgp.key, a.config.email);
                    Some((label, pgp.key.clone(), a.config.email.clone(), pgp.sign_by_default))
                })
                .collect();
            (keys, certs)
        };
        let inner = self.clone();
        self.rt.spawn(async move {
            let crypto = inner.crypto();
            let mut found = Vec::new();
            for (label, key, email, sign) in checks {
                match crypto.gpg.check_own_key(&key, &email, sign).await {
                    Ok(problems) => found.extend(problems.into_iter().map(|p| format!("{label}: {p}"))),
                    Err(e) => {
                        // gpg can't run at all: one message is enough.
                        found.push(format!("gpg.program: {e}"));
                        break;
                    }
                }
            }
            for (label, key, email) in certs {
                match crypto.gpgsm.check_own_cert(crypto::cert_id(&key), &email).await {
                    Ok(problems) => found.extend(problems.into_iter().map(|p| format!("{label}: {p}"))),
                    Err(e) => {
                        found.push(format!("gpgsm.program: {e}"));
                        break;
                    }
                }
            }
            for f in &found {
                warn!("Encryption key problem: {f}");
            }
            let issues = {
                let mut p = lock(&inner.profile);
                let Some(state) = p.as_mut() else { return };
                if state.pgp_issues == found {
                    return;
                }
                state.pgp_issues = found;
                state.all_issues()
            };
            inner.hub.emit(Event::ConfigChanged { issues });
        });
    }

    /// Settings an account inherits from profile.toml or tern.toml, which
    /// can change without the account being restarted.
    fn apply_inherited_settings(&self, profile: &Profile, accounts: &[Arc<AccountRt>]) {
        let global = self.global_config();
        for acc in accounts {
            let sent = profile.account(&acc.id).and_then(|a| a.sent_folder(&profile.config, &global));
            *lock(&acc.sent_folder) = sent.map(str::to_owned);
            acc.set_autocrypt(profile.account(&acc.id).and_then(|a| a.autocrypt(&profile.config)));
            acc.use_snippets(global.ui.message_list.style == tern_config::ListStyle::Cards);
        }
    }

    /// Hot reload: keep the last valid config on errors (§5).
    fn reload(&self) {
        let (global_changed, global_issues) = match tern_config::load_global(&self.dirs.config) {
            Ok(g) => {
                let mut current = self.global.write().unwrap_or_else(|p| p.into_inner());
                let changed = *current != g;
                *current = g;
                // It may ask to decrypt subjects now.
                self.hub.mail_stored();
                (changed, Vec::new())
            }
            Err(e) => {
                warn!("tern.toml has errors, keeping the previous version");
                let issues = issue_strings(&e);
                for i in &issues {
                    warn!("configuration problem: {i}");
                }
                (false, issues)
            }
        };
        let mut guard = lock(&self.profile);
        let Some(state) = guard.as_mut() else { return };
        let mut changed = global_changed || state.global_issues != global_issues;
        state.global_issues = global_issues;
        match tern_config::load_profile(&self.dirs.config, &state.name) {
            Ok(profile) if state.config.as_ref() != Some(&profile) || !state.issues.is_empty() => {
                // Uses the new tern.toml too.
                let new = self.start_accounts(&profile, &state.accounts);
                for old in &state.accounts {
                    if !new.iter().any(|n| Arc::ptr_eq(n, old)) {
                        old.stop();
                    }
                }
                state.accounts = new;
                state.config = Some(profile);
                state.issues.clear();
                info!("configuration reloaded");
                changed = true;
            }
            Ok(_) => {}
            Err(e) => {
                state.issues = issue_strings(&e);
                warn!("configuration has errors, keeping the previous one");
                for i in &state.issues {
                    warn!("configuration problem: {i}");
                }
                changed = true;
            }
        }
        if !changed {
            // Comments, for example: only the shown files are different.
            let issues = state.all_issues();
            drop(guard);
            self.hub.emit(Event::ConfigChanged { issues });
            return;
        }
        if global_changed && let Some(profile) = &state.config {
            self.apply_inherited_settings(profile, &state.accounts);
        }
        let issues = state.all_issues();
        drop(guard);
        self.hub.emit(Event::ConfigChanged { issues });
        self.hub.emit(Event::FolderTreeChanged);
    }

    /// Messages matching `query` in their headers or text, newest first.
    /// `folder`: `None` searches all folders shown in the folder tree.
    fn search(&self, acc: &AccountRt, folder: Option<i64>, query: &str) -> Vec<i64> {
        let blobs = acc.index.as_ref().map(|i| i.search(query)).unwrap_or_default();
        let mut hits = acc
            .store
            .search(folder, query, &blobs)
            .map_err(|e| warn!(account = %acc.id, "search: {e}"))
            .unwrap_or_default();
        if folder.is_none() {
            // Gmail's "All Mail" and "Starred" show messages of other folders
            // again: one result is enough.
            use tern_core::FolderRole::{All, Flagged};
            let folders = acc.store.folders().unwrap_or_default();
            let excluded: HashSet<i64> = folders.iter().filter(|f| acc.excludes(f)).map(|f| f.id).collect();
            let views: HashSet<i64> =
                folders.iter().filter(|f| matches!(f.role, Some(All | Flagged))).map(|f| f.id).collect();
            hits.retain(|h| !excluded.contains(&h.folder));
            let elsewhere: HashSet<String> =
                hits.iter().filter(|h| !views.contains(&h.folder)).filter_map(|h| h.blob.clone()).collect();
            hits.retain(|h| !views.contains(&h.folder) || h.blob.as_ref().is_none_or(|b| !elsewhere.contains(b)));
        }
        hits.into_iter().map(|h| h.id).collect()
    }

    fn recompute_list(&self, l: &mut ListState) {
        let Some(folder) = &l.folder else {
            l.rows.clear();
            l.groups.clear();
            return;
        };
        let Some(acc) = self.account(&folder.account) else {
            l.rows.clear();
            l.groups.clear();
            return;
        };
        let (field, order, group_by_date) = {
            let g = self.global.read().unwrap_or_else(|p| p.into_inner());
            let m = &g.ui.message_list;
            (m.sort_by, m.sort_order, m.group_by_date)
        };
        let filtered = l.filter.any();
        let scope = l.scope();
        // Sort fields (incl. flags) are needed to re-sort or to filter.
        let inputs =
            (!sort::is_default(field, order) || filtered).then(|| acc.store.sort_inputs(scope).unwrap_or_default());
        let outgoing = scope.is_some_and(|f| is_outgoing(&acc, f));
        // Store and threading give newest first; other orders re-sort.
        let custom = inputs.as_ref().filter(|_| !sort::is_default(field, order));
        let flat = |ids: Vec<i64>| -> Vec<ThreadRow> {
            let ids = match custom {
                Some(inputs) => sort::sort_flat(ids, inputs, field, order, outgoing),
                None => ids,
            };
            ids.into_iter().map(|id| ThreadRow { id, depth: 0, thread_size: 0 }).collect()
        };
        let threaded = l.threaded && l.query.is_empty() && !filtered;
        l.rows = if filtered {
            let ids = if l.query.is_empty() {
                acc.store.ids_by_date(folder.folder).unwrap_or_default()
            } else {
                self.search(&acc, scope, &l.query)
            };
            let by_id: HashMap<i64, &tern_core::store::SortInput> =
                inputs.iter().flatten().map(|m| (m.id, m)).collect();
            let f = l.filter;
            let matches = |m: &tern_core::store::SortInput| {
                (!f.unread || !m.flags.contains(Flags::SEEN))
                    && (!f.flagged || m.flags.contains(Flags::FLAGGED))
                    && (!f.attachments || m.has_attachments)
            };
            let sticky = &l.sticky;
            flat(
                ids.into_iter().filter(|id| sticky.contains(id) || by_id.get(id).is_some_and(|m| matches(m))).collect(),
            )
        } else if !l.query.is_empty() {
            flat(self.search(&acc, scope, &l.query))
        } else if threaded {
            let rows = tern_core::thread::thread(&acc.store.thread_inputs(folder.folder).unwrap_or_default());
            match custom {
                Some(inputs) => sort::sort_threads(rows, inputs, field, order, outgoing),
                None => rows,
            }
        } else {
            flat(acc.store.ids_by_date(folder.folder).unwrap_or_default())
        };
        if filtered {
            l.sticky = l.rows.iter().map(|r| r.id).collect();
        }
        l.groups = if group_by_date && field == tern_config::ListField::Date {
            let dates = acc.store.dates(scope).unwrap_or_default();
            groups::date_groups(&l.rows, &dates, threaded, time::today(), self.week_start.load(Ordering::Relaxed))
        } else {
            Vec::new()
        };
    }

    /// Apply a local change grouped by account, then refresh and queue the
    /// server replay.
    fn change(&self, keys: &[MessageKey], f: impl Fn(&AccountRt, &[i64]) -> tern_core::Result<()>) {
        for (account, group) in group_by_account(keys) {
            let Some(acc) = self.account(&account) else { continue };
            let ids: Vec<i64> = group.iter().map(|k| k.id).collect();
            let folders: HashSet<i64> =
                acc.store.messages(&ids).unwrap_or_default().iter().map(|m| m.folder_id).collect();
            match f(&acc, &ids) {
                Ok(()) => {
                    for folder in folders {
                        self.hub.folder_dirty(&account, folder);
                    }
                    // Moves change the target folder too.
                    for m in acc.store.messages(&ids).unwrap_or_default() {
                        self.hub.folder_dirty(&account, m.folder_id);
                    }
                    acc.request(Request::Replay);
                }
                Err(e) => self.hub.error(e.to_string()),
            }
        }
    }

    fn cached(&self, key: &MessageKey) -> Option<Arc<Rendered>> {
        lock(&self.cache).get(key)
    }

    /// Render from the local store (None if the body isn't downloaded).
    async fn render(&self, key: &MessageKey) -> Option<Arc<Rendered>> {
        let acc = self.account(&key.account)?;
        let m = acc.store.message(key.id).ok()??;
        let raw = acc.read_blob(m.blob.as_deref()).ok()??;
        let sender = m.envelope.from.first().map(|a| a.email.clone()).unwrap_or_default();
        let allow_remote = lock(&self.remote_allowed).contains(key)
            || lock(&self.profile)
                .as_ref()
                .and_then(|p| p.config.as_ref())
                .is_some_and(|p| p.config.remote_content.allows(&sender));
        let mut crypto = self.crypto();
        let autocrypt = acc.autocrypt();
        // Junk teaches nothing, but what is known can still be used.
        let counts = autocrypt::counts(&acc, m.folder_id);
        if let Some(state) = &autocrypt {
            if let Some(blob) = m.blob.as_deref().filter(|_| counts) {
                autocrypt::learn_one(&acc, state, blob, &raw);
            }
            if let Some(key) = state.verification_key(&sender) {
                crypto.gpg = crypto.gpg.with_peer_key(key);
            }
        }
        let opts = RenderOptions {
            crypto: &crypto,
            allow_remote,
            url_base: format!("{URL_SCHEME}:/{}/{}", key.account, key.id),
        };
        let mut r = render::render(&raw, &opts).await;
        if r.date <= 0 {
            // No (readable) Date field: when it arrived.
            r.date = m.envelope.date;
        }
        if let Some(state) = &autocrypt {
            if counts {
                autocrypt::learn_gossip(&acc, state, &r);
            }
            r.setup = autocrypt::setup_info(&acc, &raw, &r);
        }
        let r = Arc::new(r);
        if let Some(blob) = m.blob.filter(|_| r.subject_decrypted)
            && lock(&self.subjects).insert(blob, r.subject.clone()).as_ref() != Some(&r.subject)
        {
            // The message list can show it now.
            self.hub.folder_dirty(&key.account, m.folder_id);
        }
        let limit = self.global_config().memory.message_cache_mb as usize * 1024 * 1024;
        let current = lock(&self.current).clone();
        let mut cache = lock(&self.cache);
        cache.insert(key.clone(), r.clone(), limit, current.as_ref());
        tracing::debug!(entries = cache.len(), bytes = cache.bytes(), "render cache");
        Some(r)
    }

    async fn load_message(self: &Arc<Self>, key: MessageKey) {
        let Some(acc) = self.account(&key.account) else { return };
        let Some(m) = acc.store.message(key.id).ok().flatten() else {
            self.hub.error("Message not found".into());
            return;
        };
        let base = format!("{URL_SCHEME}:/{}/{}", key.account, key.id);
        // Also when the file is missing: it is then downloaded again.
        let missing = match m.blob.as_deref() {
            Some(b) => !acc.blobs.contains(b) && matches!(acc.read_blob(Some(b)), Ok(None)),
            None => true,
        };
        if missing {
            acc.request(Request::Body(key.id));
            let e = &m.envelope;
            let list = |l: &[tern_core::Address]| l.iter().map(|a| a.display()).collect::<Vec<_>>().join(", ");
            self.hub.emit(Event::MessageLoaded(MessageView {
                key,
                subject: e.subject.clone(),
                from: list(&e.from),
                to: list(&e.to),
                cc: list(&e.cc),
                date: e.date,
                url: String::new(),
                text_url: String::new(),
                text: String::new(),
                has_html: false,
                has_remote_content: false,
                remote_allowed: false,
                attachments: Vec::new(),
                encrypted: e.encrypted,
                decryption_failed: false,
                signature: SignatureState::None,
                signature_text: String::new(),
                headers: Vec::new(),
                sender: e.from.first().map(person).unwrap_or_default(),
                to_people: e.to.iter().map(person).collect(),
                cc_people: e.cc.iter().map(person).collect(),
                bcc_people: Vec::new(),
                // Not rendered yet, so remote content isn't known to be allowed:
                // only a cached picture.
                avatar: self.sender_avatar(e.from.first().map(|a| a.email.as_str()).unwrap_or_default(), false),
                body_missing: true,
                setup: None,
            }));
            return;
        }
        let Some(r) = self.render(&key).await else { return };
        if r.encrypted && !r.decryption_failed {
            self.key_works(r.method);
        }
        // The user may have moved on while gpg was running.
        if lock(&self.current).as_ref() != Some(&key) {
            return;
        }
        let has_html = r.html_doc.is_some();
        self.hub.emit(Event::MessageLoaded(MessageView {
            key,
            subject: r.subject.clone(),
            from: r.from.clone(),
            to: r.to.clone(),
            cc: r.cc.clone(),
            date: r.date,
            // The frontend applies `prefer_plain_text` (switching to `text_url`),
            // so HTML stays one click away.
            url: if has_html { format!("{base}/html") } else { format!("{base}/text") },
            text_url: format!("{base}/text"),
            text: r.text.clone(),
            has_html,
            has_remote_content: r.has_remote_content,
            remote_allowed: r.remote_allowed,
            attachments: r.attachments.iter().map(|(a, _)| a.clone()).collect(),
            encrypted: r.encrypted,
            decryption_failed: r.decryption_failed,
            signature: r.signature,
            signature_text: r.signature_text.clone(),
            headers: r
                .headers
                .iter()
                .map(|(name, value)| HeaderField { name: name.clone(), value: value.clone() })
                .collect(),
            sender: r.sender.clone(),
            to_people: r.to_people.clone(),
            cc_people: r.cc_people.clone(),
            bcc_people: r.bcc_people.clone(),
            avatar: self.sender_avatar(&r.sender.email, r.remote_allowed),
            body_missing: false,
            setup: r.setup.clone(),
        }));
    }

    /// Notify about arrivals, per account: unread messages in the folders
    /// its `[notifications]` settings watch. One notification per account,
    /// and at most one sound per batch.
    async fn notify_new_mail(&self, arrivals: BTreeMap<(String, i64), Vec<i64>>) {
        let global = self.global_config();
        let (settings, names, notifier) = {
            let p = lock(&self.profile);
            let Some(state) = p.as_ref() else { return };
            let Some(prof) = &state.config else { return };
            let settings: HashMap<String, tern_config::Notifications> =
                prof.accounts.iter().map(|a| (a.id.clone(), a.notifications(&prof.config, &global))).collect();
            // Name the account only when there is more than one.
            let names: HashMap<String, String> = if prof.accounts.len() > 1 {
                prof.accounts.iter().map(|a| (a.id.clone(), a.config.name.clone())).collect()
            } else {
                HashMap::new()
            };
            (settings, names, state.notifier.clone())
        };

        let mut per_account: BTreeMap<String, Vec<(tern_core::MessageSummary, i64)>> = BTreeMap::new();
        for ((account, folder), ids) in arrivals {
            let Some(n) = settings.get(&account) else { continue };
            if !n.enabled && !n.sound {
                continue;
            }
            let Some(acc) = self.account(&account) else { continue };
            let Ok(Some(f)) = acc.store.folder(folder) else { continue };
            if !n.watches(&f.name, f.delimiter.as_deref().unwrap_or("/")) {
                continue;
            }
            let unread = acc
                .store
                .messages(&ids)
                .unwrap_or_default()
                .into_iter()
                .filter(|m| !m.flags.contains(Flags::SEEN) && !m.flags.contains(Flags::DELETED));
            per_account.entry(account).or_default().extend(unread.map(|m| (m, folder)));
        }

        let mut sound = false;
        for (account, mut msgs) in per_account {
            if msgs.is_empty() {
                continue;
            }
            let n = &settings[&account];
            sound |= n.sound;
            let Some(notifier) = notifier.as_ref().filter(|_| n.enabled) else { continue };
            msgs.sort_by_key(|(m, _)| std::cmp::Reverse(m.envelope.date));
            let arrivals: Vec<notify::Arrival> = msgs
                .iter()
                .map(|(m, _)| notify::Arrival {
                    sender: m.envelope.from.first().map(|a| a.short().to_owned()).unwrap_or_default(),
                    subject: m.envelope.subject.clone(),
                })
                .collect();
            let (summary, lines) = notify::compose(&arrivals, names.get(&account).map(String::as_str));
            // Clicking shows the newest message.
            let (newest, folder) = &msgs[0];
            let target = (
                MessageKey { account: account.clone(), id: newest.id },
                FolderKey { account: account.clone(), folder: *folder },
            );
            notifier.show(&summary, &lines, target).await;
        }
        if sound {
            self.hub.emit(Event::PlaySound { sound: notify::NEW_MAIL_SOUND.to_owned() });
        }
    }

    /// The cached picture of `email` (empty if none or `[avatars]` is off),
    /// and a background lookup when the policy allows it and the cache is
    /// stale: `all`, or `trusted` and this message may load remote content.
    /// A found picture arrives as `Event::AvatarReady`.
    fn sender_avatar(self: &Arc<Self>, email: &str, remote_allowed: bool) -> Vec<u8> {
        let cfg = self.global_config().avatars;
        if cfg.lookup == AvatarLookup::Off || email.is_empty() {
            return Vec::new();
        }
        let Some(avatars) = lock(&self.profile).as_ref().map(|p| p.avatars.clone()) else { return Vec::new() };
        let cached = avatars.cached(email);
        let may_look_up = cfg.lookup == AvatarLookup::All || (cfg.lookup == AvatarLookup::Trusted && remote_allowed);
        if cached.stale && may_look_up && avatars.begin(email) {
            let inner = self.clone();
            let email = email.to_owned();
            // Blocking HTTP: off the async workers.
            self.rt.spawn_blocking(move || {
                if let avatar::Lookup::Found(image) = avatars.lookup(&email, &cfg.sources) {
                    inner.hub.emit(Event::AvatarReady { email, image });
                }
            });
        }
        cached.image.unwrap_or_default()
    }

    fn global_config(&self) -> GlobalConfig {
        self.global.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Editor format and signature for an account. A signature that can't be
    /// read is reported and left out.
    fn compose_settings(&self, account: &str) -> (BodyFormat, Option<format::Signature>) {
        let global = self.global_config();
        let (fmt, sig_path) = {
            let p = lock(&self.profile);
            let Some(prof) = p.as_ref().and_then(|p| p.config.as_ref()) else {
                return (BodyFormat::Plain, None);
            };
            let Some(a) = prof.account(account) else { return (BodyFormat::Plain, None) };
            (a.compose_format(&prof.config, &global), a.signature(&prof.config, &self.dirs.config))
        };
        let sig = sig_path.and_then(|path| match format::load_signature(&path) {
            Ok(s) => Some(s),
            Err(e) => {
                self.hub.error(format!("Signature not added: {e}"));
                None
            }
        });
        (fmt.into(), sig)
    }

    /// Move messages into folders expanded from an archive pattern.
    fn archive(&self, acc: &AccountRt, keys: &[MessageKey], pattern: &str) -> tern_core::Result<()> {
        let folders = acc.store.folders()?;
        let delimiter = folders.iter().find_map(|f| f.delimiter.clone()).unwrap_or_else(|| "/".into());
        let ids: Vec<i64> = keys.iter().map(|k| k.id).collect();
        let mut targets: BTreeMap<String, Vec<i64>> = BTreeMap::new();
        for m in acc.store.messages(&ids)? {
            let date = time::local(m.envelope.date);
            let name = pattern
                .replace("{year}", &format!("{:04}", date.year()))
                .replace("{month}", &format!("{:02}", date.month()))
                .replace('/', &delimiter);
            targets.entry(name).or_default().push(m.id);
        }
        let sources: HashSet<i64> = acc.store.messages(&ids)?.iter().map(|m| m.folder_id).collect();
        for (name, ids) in targets {
            let folder = ops::ensure_folder(&acc.store, &name, Some(&delimiter))?;
            ops::move_messages(&acc.store, &ids, folder)?;
            self.hub.folder_dirty(&acc.id, folder);
        }
        for f in sources {
            self.hub.folder_dirty(&acc.id, f);
        }
        acc.request(Request::Replay);
        Ok(())
    }

    /// Sign and encrypt defaults that don't depend on the recipients.
    /// Whether to encrypt otherwise is known once there are recipients (see
    /// [`Self::recipient_keys`]).
    /// `original` is what the message replied to uses, if anything.
    fn apply_crypto_defaults(&self, d: &mut Draft, replying_to_encrypted: bool, original: Option<CryptoMethod>) {
        // Replies to encrypted mail stay encrypted, configured or not: the
        // quoted text was decrypted with the user's keyring.
        d.encryption_required = replying_to_encrypted;
        d.encrypt = replying_to_encrypted;
        d.method = original.filter(|_| replying_to_encrypted).unwrap_or_default();
        let p = lock(&self.profile);
        let Some(p) = p.as_ref() else { return };
        let Some(acc) = p.config.as_ref().and_then(|c| c.account(&d.account)) else { return };
        let pgp = p.pgp(acc);
        let (pgp, smime) = (pgp.as_ref(), acc.config.smime.as_ref());
        if !replying_to_encrypted {
            d.method = match (pgp, smime, original) {
                (None, Some(_), _) | (Some(_), Some(_), Some(CryptoMethod::Smime)) => CryptoMethod::Smime,
                // Only a default of the profile: the account's own setting wins.
                (Some(_), Some(_), None) if acc.config.pgp.is_none() => CryptoMethod::Smime,
                _ => CryptoMethod::OpenPgp,
            };
        }
        d.sign = match d.method {
            CryptoMethod::OpenPgp => pgp.is_some_and(|p| p.sign_by_default),
            CryptoMethod::Smime => smime.is_some_and(|s| s.sign_by_default),
        };
    }

    /// Which recipients of the address fields have a key here (no network
    /// lookup), and whether to encrypt by default.
    async fn recipient_keys(
        &self,
        account: &str,
        method: CryptoMethod,
        to: &str,
        cc: &str,
        bcc: &str,
    ) -> RecipientKeys {
        let mut emails: Vec<String> = Vec::new();
        for field in [to, cc, bcc] {
            match compose::parse_addresses(field) {
                Ok(list) => emails.extend(list.into_iter().map(|a| a.email.to_ascii_lowercase())),
                Err(_) => return RecipientKeys::default(),
            }
        }
        emails.sort();
        emails.dedup();
        let crypto = self.crypto();
        let found = crypto.without_key(method, &emails).await.map(|mut missing| {
            if method == CryptoMethod::Smime {
                // See `compose::build`: would be visible to the others.
                let bcc = compose::parse_addresses(bcc).unwrap_or_default();
                missing.extend(bcc.into_iter().map(|a| format!("{} (Bcc isn't possible with S/MIME)", a.email)));
            }
            missing
        });
        let missing = match found {
            Ok(missing) => missing,
            Err(e) => {
                self.hub.error(format!("Cannot check recipient keys: {e}"));
                return RecipientKeys::default();
            }
        };
        let mut keys = RecipientKeys { valid: true, recipients: emails.len() as u32, missing, ..Default::default() };
        let who = self.identity(account).ok();
        let state = who.as_ref().filter(|_| method == CryptoMethod::OpenPgp).and_then(|w| w.acc.autocrypt());
        let wanted = who.as_ref().is_some_and(|w| match method {
            CryptoMethod::OpenPgp => w.pgp.as_ref().is_some_and(|p| p.encrypt_when_possible),
            CryptoMethod::Smime => w.smime.as_ref().is_some_and(|s| s.encrypt_when_possible),
        });
        let mut all_want = wanted;
        if let (Some(state), Some(who)) = (state, &who) {
            // Without a key of one's own, nobody could answer encrypted.
            let mutual = who.pgp.is_some() && (wanted || state.mutual());
            all_want = true;
            let without = std::mem::take(&mut keys.missing);
            for email in &emails {
                let known = !without.contains(email);
                if known && wanted {
                    continue;
                }
                let (advice, _) = autocrypt::advice(&state, &crypto.gpg, email, mutual).await;
                all_want &= advice == Advice::Encrypt;
                match advice {
                    _ if known => {}
                    Advice::Disable => keys.missing.push(email.clone()),
                    Advice::Discourage => keys.unsure.push(email.clone()),
                    Advice::Available | Advice::Encrypt => {}
                }
            }
        }
        keys.encrypt = all_want && keys.all_have_keys();
        keys
    }

    /// The account a draft is written for, and its identity.
    fn identity(&self, account: &str) -> Result<Identity, String> {
        let (from, pgp, pgp_configured, smime) = {
            let p = lock(&self.profile);
            let p = p.as_ref().ok_or("no profile open")?;
            let profile = p.config.as_ref().ok_or("no profile open")?;
            let a = profile.account(account).ok_or("unknown account")?;
            let from = tern_core::Address {
                name: a.display_name(&profile.config).map(str::to_owned),
                email: a.config.email.clone(),
            };
            (from, p.pgp(a), a.pgp(&profile.config).is_some(), a.config.smime.clone())
        };
        // Not inside the block above: `account()` takes the profile lock too.
        let acc = self.account(account).ok_or("account not running")?;
        Ok(Identity { acc, from, pgp, pgp_configured, smime })
    }

    /// The message a draft forwards, unless it is attached already.
    fn forwarded(&self, draft: &Draft) -> Result<Option<drafts::Forwarded>, String> {
        let Some(k) = draft.forward_message.as_ref().filter(|_| !draft.forward_attached) else { return Ok(None) };
        // The account of the original, not of the sender.
        let acc = self.account(&k.account).ok_or("the forwarded message's account is not running")?;
        let m = acc.store.message(k.id).map_err(|e| e.to_string())?.ok_or("forwarded message not found")?;
        let raw = acc.read_blob(m.blob.as_deref()).map_err(|e| e.to_string())?;
        let Some(raw) = raw else {
            acc.request(Request::Body(k.id));
            return Err("the forwarded message is not downloaded yet; try again in a moment".into());
        };
        Ok(Some(drafts::Forwarded { raw, message_id: m.envelope.message_id }))
    }

    fn held(&self, id: &str) -> Arc<drafts::Held> {
        lock(&self.drafts).get(id).map(|o| o.held.clone()).unwrap_or_default()
    }

    /// The key a draft's stored copies must be encrypted to, if they must:
    /// when the message will be encrypted, may still become so once it has
    /// recipients (`encrypt_when_possible`), or quotes decrypted text.
    fn draft_key<'a>(draft: &Draft, who: &'a Identity) -> Result<Option<OwnKey<'a>>, String> {
        if !(draft.encrypt || draft.encryption_required || who.encrypts()) {
            return Ok(None);
        }
        // The copy is for the user alone: the other method will do, too.
        let other = match draft.method {
            CryptoMethod::OpenPgp => CryptoMethod::Smime,
            CryptoMethod::Smime => CryptoMethod::OpenPgp,
        };
        who.key(draft.method).or_else(|| who.key(other)).map(Some).ok_or_else(|| {
            "it is to be encrypted, but the account has no PGP key or S/MIME certificate to encrypt the draft to \
             (`[pgp]` or `[smime]` in its configuration)"
                .into()
        })
    }

    async fn autosave(&self, draft: &Draft, revision: u64) -> Result<(), String> {
        let (source_blob, saved_blob) = {
            let mut open = lock(&self.drafts);
            let o = open.entry(draft.id.clone()).or_default();
            if o.revision > revision {
                return Ok(());
            }
            (o.source_blob.clone(), o.saved_blob.clone())
        };
        let who = self.identity(&draft.account)?;
        let key = match Self::draft_key(draft, &who) {
            Ok(key) => key,
            Err(e) => {
                // An earlier autosave, from before Encrypt was on, is in clear.
                self.drop_autosave(&draft.id, revision);
                return Err(e);
            }
        };
        let state = drafts::Autosave { draft: draft.clone(), source_blob, saved_blob };
        let mut data = serde_json::to_vec(&state).map_err(|e| e.to_string())?;
        if let Some(key) = key {
            data = self.crypto().encrypt_to_self(&data, key).await.map_err(|e| e.to_string())?;
        }
        self.write_autosave(&who.acc, &draft.id, &data, key.is_some(), revision).map_err(|e| e.to_string())
    }

    /// Store an autosave, unless a newer one was stored or the draft closed.
    fn write_autosave(
        &self,
        acc: &AccountRt,
        id: &str,
        data: &[u8],
        encrypted: bool,
        revision: u64,
    ) -> std::io::Result<()> {
        // Under the lock: nothing may close the draft in the middle.
        let mut open = lock(&self.drafts);
        let o = open.entry(id.to_owned()).or_default();
        if o.revision > revision {
            return Ok(());
        }
        o.revision = revision;
        acc.autosaves.save(id, data, encrypted)?;
        // The From account may have changed since the last one.
        for other in self.accounts().iter().filter(|a| a.id != acc.id) {
            other.autosaves.remove(id)?;
        }
        Ok(())
    }

    /// Forget the autosave if it is older than `revision`.
    fn drop_autosave(&self, id: &str, revision: u64) {
        let accounts = self.accounts();
        let mut open = lock(&self.drafts);
        let o = open.entry(id.to_owned()).or_default();
        if o.revision > revision {
            return;
        }
        o.revision = revision;
        for acc in accounts {
            if let Err(e) = acc.autosaves.remove(id) {
                warn!("cannot remove autosaved draft {id}: {e}");
            }
        }
    }

    fn close_draft(&self, id: &str) {
        self.drop_autosave(id, u64::MAX);
        // The entry stays (an autosave may still be running); its attachments
        // needn't.
        if let Some(o) = lock(&self.drafts).get_mut(id) {
            o.held = Arc::default();
        }
    }

    async fn save_draft(&self, draft: Draft, revision: u64) -> Result<MessageKey, String> {
        let who = self.identity(&draft.account)?;
        let key = Self::draft_key(&draft, &who)?;
        let forwarded = self.forwarded(&draft)?;
        let held = self.held(&draft.id);
        let raw = drafts::build(&draft, &who.from, &self.crypto(), &held, forwarded, key).await?;
        if key.is_some() {
            lock(&self.subjects).insert(tern_core::blobs::hash(&raw), draft.subject.clone());
        }
        let acc = &who.acc;
        let (folder, id) = acc
            .drafts_folder()
            .and_then(|f| Ok((f, ops::append(&acc.store, &acc.blobs, f, &raw, Flags::DRAFT | Flags::SEEN)?)))
            .map_err(|e| e.to_string())?;
        let old_blob = {
            let mut open = lock(&self.drafts);
            let o = open.entry(draft.id.clone()).or_default();
            o.saved_blob.replace(tern_core::blobs::hash(&raw))
        };
        self.drop_autosave(&draft.id, revision);
        self.hub.folder_dirty(&acc.id, folder);
        acc.request(Request::Replay);
        if let Some(old) = &draft.draft_message {
            self.remove_saved_draft(old, old_blob.as_deref());
        }
        Ok(MessageKey { account: acc.id.clone(), id })
    }

    /// Remove a draft that was sent or replaced from the Drafts folder. Best
    /// effort: a leftover copy is harmless. `blob` is the content it must have:
    /// a version written by another client meanwhile is left alone.
    fn remove_saved_draft(&self, key: &MessageKey, blob: Option<&str>) {
        let Some(acc) = self.account(&key.account) else { return };
        let removed = acc.store.message(key.id).and_then(|m| {
            let Some(m) = m.filter(|m| m.blob.is_some() && m.blob.as_deref() == blob && is_draft(&acc, m)) else {
                return Ok(None);
            };
            ops::remove_permanently(&acc.store, &[m.id])?;
            Ok(Some(m.folder_id))
        });
        match removed {
            Ok(Some(folder)) => {
                self.hub.folder_dirty(&acc.id, folder);
                acc.request(Request::Replay);
            }
            Ok(None) => {}
            Err(e) => self.hub.error(format!("The previous version of the draft was not removed: {e}")),
        }
    }

    async fn edit_draft(&self, key: &MessageKey) -> Result<Draft, String> {
        let acc = self.account(&key.account).ok_or("account not running")?;
        let m = acc.store.message(key.id).map_err(|e| e.to_string())?.ok_or("message not found")?;
        if !is_draft(&acc, &m) {
            return Err("the message is not a draft".into());
        }
        let Some(raw) = acc.read_blob(m.blob.as_deref()).map_err(|e| e.to_string())? else {
            acc.request(Request::Body(key.id));
            return Err("it is not downloaded yet; try again in a moment".into());
        };
        let mut draft = self.open_draft(&acc, &raw, tern_smtp::mime::random_token()).await?;
        draft.draft_message = Some(key.clone());
        if let Some(o) = lock(&self.drafts).get_mut(&draft.id) {
            o.saved_blob = m.blob;
        }
        Ok(draft)
    }

    /// Read a draft message and keep its attachments for the composer.
    async fn open_draft(&self, acc: &AccountRt, raw: &[u8], id: String) -> Result<Draft, String> {
        let opened = drafts::open(raw, &self.crypto()).await?;
        let mut draft = opened.draft;
        draft.id = id;
        draft.account = acc.id.clone();
        let find = |message_id: &str| {
            let id = acc.store.message_by_message_id(message_id).ok().flatten()?;
            Some(MessageKey { account: acc.id.clone(), id })
        };
        draft.reply_to_message = Some(draft.in_reply_to.as_str()).filter(|s| !s.is_empty()).and_then(find);
        draft.forward_message = opened.forwarded_id.as_deref().and_then(find);
        draft.forward_attached = true;
        if !opened.by_tern {
            // Another client's draft: this account's defaults, and what was
            // encrypted stays encrypted.
            let method = opened.was_encrypted.then_some(draft.method);
            self.apply_crypto_defaults(&mut draft, opened.was_encrypted, method);
        }
        let mut open = lock(&self.drafts);
        let o = open.entry(draft.id.clone()).or_default();
        o.held = Arc::new(opened.held);
        o.source_blob = Some(tern_core::blobs::hash(raw));
        Ok(draft)
    }

    /// Open an autosaved draft in a composer again (left by a crash, or
    /// refused by the server). It stays on disk until the composer closes.
    async fn recover_draft(&self, acc: &Arc<AccountRt>, id: &str) {
        match self.load_autosave(acc, id).await {
            Ok(mut d) => {
                info!(account = %acc.id, "restoring an unsaved draft");
                d.recovered = true;
                self.hub.emit(Event::ComposeReady(d));
            }
            Err(e) => {
                self.hub.error(format!("An unsaved message could not be restored (Tern will try again): {e}"));
            }
        }
    }

    async fn load_autosave(&self, acc: &Arc<AccountRt>, id: &str) -> Result<Draft, String> {
        let saved = match acc.autosaves.load(id).map_err(|e| e.to_string())? {
            drafts::Leftover::Plain(s) => *s,
            drafts::Leftover::Encrypted(data) => {
                let plain = self.crypto().decrypt_own(&data).await.map_err(|e| e.to_string())?;
                serde_json::from_slice(&plain).map_err(|e| e.to_string())?
            }
            drafts::Leftover::Message(raw) => {
                // Its attachments are looked up in the blob store later.
                acc.blobs.put(&raw).map_err(|e| e.to_string())?;
                return self.open_draft(acc, &raw, id.to_owned()).await;
            }
        };
        let mut draft = saved.draft;
        draft.id = id.to_owned();
        draft.account = acc.id.clone();
        lock(&self.drafts).entry(draft.id.clone()).or_default().saved_blob = saved.saved_blob;
        let is_held = |a: &String| a.starts_with(drafts::HELD_SCHEME);
        if !draft.attachments.iter().any(is_held) {
            return Ok(draft);
        }
        // The message they come from may be in another account (the From
        // address was changed).
        let raw = saved.source_blob.as_deref().and_then(|b| self.accounts().iter().find_map(|a| a.blobs.get(b).ok()));
        let Some(raw) = raw else {
            // The text matters more than waiting for something that is gone.
            let (lost, kept): (Vec<_>, Vec<_>) = draft.attachments.into_iter().partition(is_held);
            draft.attachments = kept;
            let names: Vec<&str> = lost.iter().filter_map(|a| Some(a.split_once('/')?.1)).collect();
            self.hub.error(format!("Restored a message without its attachments: {}", names.join(", ")));
            return Ok(draft);
        };
        // Unreferenced once the draft was saved again: keep it from GC.
        acc.blobs.put(&raw).map_err(|e| e.to_string())?;
        let opened = drafts::open(&raw, &self.crypto()).await?;
        let mut open = lock(&self.drafts);
        let o = open.entry(draft.id.clone()).or_default();
        o.held = Arc::new(opened.held);
        o.source_blob = saved.source_blob;
        Ok(draft)
    }

    async fn send(&self, draft: Draft) -> Result<(), String> {
        let who = self.identity(&draft.account)?;
        let acc = &who.acc;
        let key = who.key(draft.method).map(|k| k.key);
        let encrypt_subject = match draft.method {
            CryptoMethod::OpenPgp => who.pgp.as_ref().is_none_or(|p| p.encrypt_subject),
            CryptoMethod::Smime => who.smime.as_ref().is_some_and(|s| s.encrypt_subject),
        };
        let forwarded = self.forwarded(&draft)?.map(|f| f.raw);
        let crypto = self.crypto();
        let autocrypt = match acc.autocrypt() {
            Some(state) => {
                let mut to = Vec::new();
                if draft.encrypt && draft.method == CryptoMethod::OpenPgp {
                    for field in [&draft.to, &draft.cc, &draft.bcc] {
                        to.extend(compose::parse_addresses(field)?.into_iter().map(|a| a.email));
                    }
                }
                Some(autocrypt::for_sending(&who, &state, &crypto.gpg, &to).await)
            }
            None => None,
        };
        let sender = compose::Sender { from: who.from.clone(), key, encrypt_subject, autocrypt };
        let built = compose::build(&draft, &sender, &crypto, &self.held(&draft.id), forwarded).await?;
        if built.subject_hidden {
            // The copy in Sent has the same bytes.
            lock(&self.subjects).insert(tern_core::blobs::hash(&built.raw), draft.subject.clone());
        }
        let meta = tern_smtp::OutboxMeta {
            from: built.from,
            recipients: built.recipients,
            // Stored in clear.
            subject: if built.subject_hidden { "encrypted message".into() } else { draft.subject.clone() },
            queued_at: time::now_unix(),
            attempts: 0,
            last_error: None,
            failed: false,
            // A JMAP server files the copy itself.
            save_to_sent: acc.config.config.smtp.as_ref().is_some_and(|s| s.save_to_sent),
            reply_to_message: draft.reply_to_message.as_ref().filter(|k| k.account == acc.id).map(|k| k.id),
            // Encrypted without a key of our own: nobody here can open it.
            draft_state: if draft.encrypt && key.is_none() { String::new() } else { drafts::state_of(&draft) },
            forwarded_message: draft.forward_message.as_ref().filter(|k| k.account == acc.id).map(|k| k.id),
        };
        acc.outbox.enqueue(&built.raw, &meta).map_err(|e| format!("cannot write to the outbox: {e}"))?;
        acc.request(Request::Outbox);
        // Safe in the outbox: the draft has served its purpose.
        let saved_blob = lock(&self.drafts).get(&draft.id).and_then(|o| o.saved_blob.clone());
        if !draft.id.is_empty() {
            self.close_draft(&draft.id);
        }
        if let Some(saved) = &draft.draft_message {
            self.remove_saved_draft(saved, saved_blob.as_deref());
        }
        Ok(())
    }
}

/// An account as the sender of a draft.
struct Identity {
    acc: Arc<AccountRt>,
    from: tern_core::Address,
    pgp: Option<tern_config::PgpConfig>,
    /// `pgp` is from the configuration, not made for Autocrypt.
    pgp_configured: bool,
    smime: Option<tern_config::SmimeConfig>,
}

impl Identity {
    fn key(&self, method: CryptoMethod) -> Option<OwnKey<'_>> {
        let key = match method {
            CryptoMethod::OpenPgp => self.pgp.as_ref().map(|p| p.key.as_str()),
            CryptoMethod::Smime => self.smime.as_ref().map(|s| s.key.as_str()),
        };
        key.map(|key| OwnKey { method, key })
    }

    /// May encrypt without being asked, with either method: it can still be
    /// changed.
    fn encrypts(&self) -> bool {
        let autocrypt = || self.pgp.is_some() && self.acc.autocrypt().is_some_and(|a| a.mutual());
        self.pgp.as_ref().is_some_and(|p| p.encrypt_when_possible)
            || self.smime.as_ref().is_some_and(|s| s.encrypt_when_possible)
            || autocrypt()
    }
}

/// Marked as a draft, or in the Drafts folder (not every client sets the flag).
fn is_draft(acc: &AccountRt, m: &tern_core::MessageSummary) -> bool {
    m.flags.contains(Flags::DRAFT)
        || matches!(acc.store.folder(m.folder_id), Ok(Some(f)) if f.role == Some(tern_core::FolderRole::Drafts))
}

/// Coalesce hub notifications into frontend events.
async fn ticker(weak: Weak<Inner>) {
    let mut interval = tokio::time::interval(Duration::from_millis(250));
    loop {
        interval.tick().await;
        let Some(inner) = weak.upgrade() else { return };
        let dirty = inner.hub.take();
        if dirty.tree {
            inner.hub.emit(Event::FolderTreeChanged);
        }
        let changed_count = {
            let mut l = lock(&inner.list);
            let hit = l.folder.as_ref().is_some_and(|f| {
                dirty.folders.iter().any(|(a, id)| *a == f.account && (*id == f.folder || l.everywhere()))
                    || (!l.query.is_empty() && dirty.search.contains(&f.account))
            });
            if hit {
                inner.recompute_list(&mut l);
                Some(l.rows.len() as u32)
            } else {
                None
            }
        };
        if let Some(count) = changed_count {
            inner.hub.emit(Event::ListChanged { count });
        }
        if changed_count.is_none() && lock(&inner.list).folder.as_ref().is_some_and(|f| dirty.rows.contains(&f.account))
        {
            inner.hub.emit(Event::RowsChanged);
        }
        if dirty.stored {
            inner.learn_subjects();
        }
        for ((account, folder), (done, total)) in dirty.progress {
            inner.hub.emit(Event::Progress { account, folder, done, total });
        }
        if !dirty.new_mail.is_empty() {
            let inner = inner.clone();
            tokio::spawn(async move { inner.notify_new_mail(dirty.new_mail).await });
        }
        for (account, id) in dirty.refused_drafts {
            if let Some(acc) = inner.account(&account) {
                let inner = inner.clone();
                tokio::spawn(async move { inner.recover_draft(&acc, &id).await });
            }
        }
        let current = lock(&inner.current).clone();
        for key in dirty.bodies {
            if current.as_ref() == Some(&key) {
                // Not awaited: gpg may wait for a passphrase, and the ticker
                // must keep delivering list updates meanwhile.
                let inner = inner.clone();
                tokio::spawn(async move { inner.load_message(key).await });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An autosave can still be running when Tern quits.
    #[test]
    fn late_autosaves_are_discarded_after_closing_the_profile() {
        let root = tempfile::tempdir().unwrap();
        let dirs = tern_config::Dirs::rooted(root.path());
        let accounts = dirs.config.join("profiles/test/accounts");
        std::fs::create_dir_all(&accounts).unwrap();
        let server = "host = \"127.0.0.1\"\nport = 9\ntls = \"insecure-plaintext\"\nusername = \"me\"\npassword.command = \"echo x\"\n";
        let config = format!("name = \"Me\"\nemail = \"me@example.org\"\n[imap]\n{server}[smtp]\n{server}");
        std::fs::write(accounts.join("local.toml"), config).unwrap();
        let app = App::with_dirs(dirs, |_| {});
        app.open_profile("test").unwrap();
        let inner = app.inner.clone();
        let acc = inner.account("local").unwrap();

        let (older, newer) = (next_number(), next_number());
        inner.write_autosave(&acc, "edited", b"newer", false, newer).unwrap();
        inner.write_autosave(&acc, "sent", b"text", false, older).unwrap();
        inner.close_draft("sent");
        app.close_profile();
        inner.write_autosave(&acc, "edited", b"older", false, older).unwrap();
        inner.write_autosave(&acc, "sent", b"text", false, newer).unwrap();

        let dir = tern_config::Dirs::rooted(root.path()).profile_data("test").join("local/drafts");
        assert_eq!(std::fs::read(dir.join("edited.json")).unwrap(), b"newer");
        assert!(!dir.join("sent.json").exists());
    }

    /// Not once per message: each would be a passphrase or PIN dialog.
    #[test]
    fn a_refused_key_is_asked_for_once() {
        let root = tempfile::tempdir().unwrap();
        let dirs = tern_config::Dirs::rooted(root.path());
        let accounts = dirs.config.join("profiles/test/accounts");
        std::fs::create_dir_all(&accounts).unwrap();
        let server = "host = \"127.0.0.1\"\nport = 9\ntls = \"insecure-plaintext\"\nusername = \"me\"\npassword.command = \"echo x\"\n";
        let config = format!("name = \"Me\"\nemail = \"me@example.org\"\n[imap]\n{server}[smtp]\n{server}");
        std::fs::write(accounts.join("local.toml"), config).unwrap();
        let (gpg, asked) = (root.path().join("gpg"), root.path().join("asked"));
        let script = format!(
            "#!/bin/sh\ncat > /dev/null\ncase \"$*\" in *--decrypt*) echo x >> {};; esac\n\
             echo '[GNUPG:] ERROR pkdecrypt_failed 83886179' >&2\nexit 2\n",
            asked.display()
        );
        std::fs::write(&gpg, script).unwrap();
        std::fs::set_permissions(&gpg, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::write(dirs.config.join("tern.toml"), format!("[gpg]\nprogram = \"{}\"\n", gpg.display())).unwrap();
        let asked = || std::fs::read_to_string(&asked).unwrap_or_default().lines().count();
        let wait_for = |n: usize| {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while asked() < n {
                assert!(std::time::Instant::now() < deadline, "gpg was asked {} times, not {n}", asked());
                std::thread::sleep(Duration::from_millis(50));
            }
            // Would it ask again?
            std::thread::sleep(Duration::from_secs(2));
            assert_eq!(asked(), n);
        };

        let app = App::with_dirs(dirs, |_| {});
        app.open_profile("test").unwrap();
        let acc = app.inner.account("local").unwrap();
        let folder = acc.store.create_folder_local("INBOX", None).unwrap();
        for i in 1..=3 {
            let raw = format!(
                "Subject: [...]\r\nMessage-ID: <{i}@x>\r\nContent-Type: multipart/encrypted; boundary=b\r\n\r\n\
                 --b\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n\
                 --b\r\nContent-Type: application/octet-stream\r\n\r\nsecret\r\n--b--\r\n"
            );
            let blob = acc.blobs.put(raw.as_bytes()).unwrap();
            let envelope = tern_core::headers::parse_envelope(raw.as_bytes(), None);
            acc.store.insert_local(folder, &blob, Flags::empty(), 1, &envelope).unwrap();
        }
        app.inner.hub.mail_stored();
        wait_for(1);
        app.inner.hub.mail_stored();
        wait_for(1);
        // The user opened an encrypted message, and it worked.
        app.inner.key_works(Some(CryptoMethod::OpenPgp));
        wait_for(2);
    }

    #[test]
    fn config_files_show_their_problems_but_no_secrets() {
        let root = tempfile::tempdir().unwrap();
        let dirs = tern_config::Dirs::rooted(root.path());
        let profile = dirs.config.join("profiles/test");
        std::fs::create_dir_all(profile.join("accounts")).unwrap();
        std::fs::write(profile.join("profile.toml"), "# Nothing special\n").unwrap();
        std::fs::write(profile.join("accounts/a.toml"), "[imap]\npassword = \"hunter2\"\n").unwrap();
        let app = App::with_dirs(dirs, |_| {});
        assert!(app.config_files("").is_empty(), "no profile is open");
        app.open_profile("test").unwrap();

        let global = app.config_files("");
        let shown: Vec<_> = global.iter().map(|f| (f.file.exists, f.file.text.as_str(), f.problems.len())).collect();
        assert_eq!(shown, [(false, "", 0), (true, "# Nothing special\n", 0)]);

        let account = app.config_files("a");
        assert_eq!(account.len(), 1);
        assert_eq!(account[0].problems.len(), 1);
        assert!(!format!("{account:?}").contains("hunter2"));
        assert!(app.config_files("../profile").is_empty());
    }
}
