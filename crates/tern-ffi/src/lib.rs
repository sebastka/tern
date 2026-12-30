//! cxx bridge over `tern-app` for the C++/Qt frontend (ARCHITECTURE.md §3, §4).
//!
//! Only plain data crosses: shared structs, strings, vectors, integers. The
//! C++ side implements `EventSink`; Rust calls it from runtime threads.

use tern_app as app;

#[cxx::bridge(namespace = "tern::ffi")]
mod ffi {
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct MessageKey {
        account: String,
        id: i64,
    }

    struct StartupInfo {
        profiles: Vec<String>,
        /// Empty when the picker must be shown.
        auto_profile: String,
        issues: Vec<String>,
    }

    struct OpenResult {
        ok: bool,
        already_running: bool,
        message: String,
    }

    struct AccountInfo {
        id: String,
        name: String,
        email: String,
        sign_by_default: bool,
        encrypt_when_possible: bool,
        has_pgp_key: bool,
        /// Encrypted OpenPGP mail should be signed.
        autocrypt: bool,
        smime_encrypt_when_possible: bool,
        has_smime_key: bool,
        can_archive: bool,
        has_sieve: bool,
        compose_format: BodyFormat,
    }

    struct FolderNode {
        account: String,
        folder: i64,
        depth: u32,
        parent: i32,
        name: String,
        path: String,
        role: String,
        selectable: bool,
        unread: u32,
        total: u32,
    }

    #[derive(Clone)]
    struct MessageRow {
        key: MessageKey,
        depth: u32,
        thread_size: u32,
        date: i64,
        from: String,
        to: String,
        subject: String,
        unread: bool,
        flagged: bool,
        answered: bool,
        forwarded: bool,
        has_attachments: bool,
        encrypted: bool,
        snippet: String,
        size: u32,
        draft: bool,
        /// Only when the list covers all folders.
        folder: String,
    }

    #[derive(Clone)]
    struct AttachmentInfo {
        index: u32,
        filename: String,
        content_type: String,
        size: u64,
    }

    #[repr(u8)]
    enum SignatureState {
        None,
        Good,
        Warning,
        Bad,
        Unknown,
    }

    #[repr(u8)]
    enum AccountState {
        Connecting,
        Syncing,
        Online,
        Offline,
        Error,
        SignIn,
    }

    #[repr(u8)]
    enum BodyFormat {
        Plain,
        Markdown,
        Html,
    }

    #[repr(u8)]
    enum ListColumn {
        Flag,
        Subject,
        From,
        To,
        Correspondent,
        Date,
        Attachment,
        Size,
    }

    /// See `tern_app::ListFilter`.
    #[derive(Clone, Copy)]
    struct ListFilter {
        unread: bool,
        flagged: bool,
        attachments: bool,
    }

    #[repr(u8)]
    enum DateGroup {
        Today,
        Yesterday,
        ThisWeek,
        LastWeek,
        Month,
    }

    /// A date section header before row `start` (see `tern_app::ListGroup`).
    struct ListGroup {
        start: u32,
        kind: DateGroup,
        year: i32,
        month: u32,
    }

    struct ListLayout {
        columns: Vec<ListColumn>,
        sort_by: ListColumn,
        descending: bool,
        cards: bool,
    }

    #[repr(u8)]
    enum SieveActionKind {
        List,
        Open,
        Check,
        Save,
        /// An empty name runs no script.
        Activate,
        Delete,
    }

    /// See `tern_app::SieveAction`.
    struct SieveAction {
        kind: SieveActionKind,
        name: String,
        script: String,
        /// A new script, so `original` means nothing.
        is_new: bool,
        original: String,
        overwrite: bool,
    }

    #[repr(u8)]
    enum SieveOutcome {
        Done,
        Refused,
        Conflict,
        Failed,
    }

    struct SieveScript {
        name: String,
        active: bool,
    }

    /// See `tern_app::SieveReply`.
    struct SieveReply {
        request: u64,
        outcome: SieveOutcome,
        message: String,
        line: u32,
        scripts: Vec<SieveScript>,
        script: String,
        extensions: Vec<String>,
    }

    #[repr(u8)]
    enum AutocryptActionKind {
        Status,
        CreateKey,
        SendSetup,
        /// Needs `message` and `code`.
        Import,
    }

    /// See `tern_app::AutocryptAction`.
    struct AutocryptAction {
        kind: AutocryptActionKind,
        message: i64,
        code: String,
    }

    /// See `tern_app::AutocryptReply`.
    struct AutocryptReply {
        request: u64,
        error: String,
        enabled: bool,
        key: String,
        key_from_config: bool,
        prefer_encrypt: bool,
        peers: u32,
        code: String,
    }

    /// See `tern_app::ExportOptions`; empty means not given.
    struct ExportOptions {
        profile: String,
        accounts: Vec<String>,
        maildir: bool,
        target: String,
    }

    #[repr(u8)]
    enum ReplyMode {
        Reply,
        ReplyAll,
        Forward,
    }

    #[derive(Clone)]
    struct Person {
        /// May be empty.
        name: String,
        email: String,
    }

    #[derive(Clone)]
    struct HeaderField {
        name: String,
        value: String,
    }

    #[repr(u8)]
    enum SourceLine {
        Body,
        HeaderField,
        HeaderContinuation,
        Boundary,
        Encoded,
        Quote,
        Armor,
    }

    enum ConfigToken {
        Comment,
        Table,
        Key,
        String,
        Value,
        Secret,
        Error,
    }

    /// Position in `ConfigFile::text` in UTF-16 code units, as in QString.
    struct ConfigSpan {
        start: u32,
        len: u32,
        token: ConfigToken,
    }

    /// A config file for display, with secrets masked.
    struct ConfigFile {
        path: String,
        exists: bool,
        text: String,
        spans: Vec<ConfigSpan>,
        problems: Vec<String>,
    }

    /// `found == false`: not downloaded yet (the download was requested).
    struct MessageSource {
        found: bool,
        file_name: String,
        raw: Vec<u8>,
        text: String,
        lines: Vec<SourceLine>,
    }

    struct MessageView {
        key: MessageKey,
        subject: String,
        from: String,
        to: String,
        cc: String,
        date: i64,
        url: String,
        text_url: String,
        text: String,
        has_html: bool,
        has_remote_content: bool,
        remote_allowed: bool,
        attachments: Vec<AttachmentInfo>,
        encrypted: bool,
        decryption_failed: bool,
        signature: SignatureState,
        signature_text: String,
        headers: Vec<HeaderField>,
        sender: Person,
        to_people: Vec<Person>,
        cc_people: Vec<Person>,
        bcc_people: Vec<Person>,
        /// PNG/JPEG/GIF, empty if none.
        avatar: Vec<u8>,
        body_missing: bool,
        /// Carries the account's key from another mail program.
        is_setup: bool,
        /// But it can't be used.
        setup_damaged: bool,
        /// First digits of its code, if known.
        setup_code_begins: String,
    }

    #[derive(Clone)]
    struct Draft {
        /// Given by the core; pass it back unchanged.
        id: String,
        account: String,
        to: String,
        cc: String,
        bcc: String,
        subject: String,
        body: String,
        format: BodyFormat,
        in_reply_to: String,
        references: String,
        /// File paths, or `tern-attachment:<hash>/<file name>`.
        attachments: Vec<String>,
        /// `sign` and `encrypt` use S/MIME, not OpenPGP.
        smime: bool,
        sign: bool,
        encrypt: bool,
        /// Reply to or forward of encrypted mail: must stay encrypted.
        encryption_required: bool,
        /// `account` empty: not a reply.
        reply_to_message: MessageKey,
        /// `account` empty: not a forward.
        forward_message: MessageKey,
        /// The forwarded message is among `attachments` already.
        forward_attached: bool,
        /// The saved draft this replaces; `account` empty: never saved.
        draft_message: MessageKey,
        /// Restored after a crash: not saved anywhere else.
        recovered: bool,
    }

    /// See `tern_app::RecipientKeys`.
    struct RecipientKeys {
        valid: bool,
        recipients: u32,
        missing: Vec<String>,
        unsure: Vec<String>,
        encrypt: bool,
    }

    /// A served resource or attachment; `found == false` if unavailable.
    struct Resource {
        found: bool,
        /// MIME type for resources, file name for attachments.
        name: String,
        data: Vec<u8>,
    }

    /// Read before the toolkit starts (see `tern_app::startup_settings`).
    struct StartupSettings {
        spare_renderer: bool,
    }

    extern "Rust" {
        type App;

        fn startup_settings() -> StartupSettings;
        /// `tern export`: prints progress and errors, returns the exit code.
        fn export_mail(options: &ExportOptions) -> i32;

        fn app_new(sink: UniquePtr<EventSink>) -> Box<App>;

        fn startup_info(self: &App, requested: &str) -> StartupInfo;
        fn last_profile(self: &App) -> String;
        fn open_profile(self: &App, name: &str) -> OpenResult;
        fn raise_existing(self: &App, profile: &str, activation_token: &str) -> bool;
        fn compose_existing(self: &App, profile: &str, url: &str, activation_token: &str) -> bool;
        fn close_profile(self: &App);
        fn profile_name(self: &App) -> String;
        fn config_issues(self: &App) -> Vec<String>;
        /// tern.toml and profile.toml, or the file of `account`.
        fn config_files(self: &App, account: &str) -> Vec<ConfigFile>;
        fn accounts(self: &App) -> Vec<AccountInfo>;
        fn prefer_plain_text(self: &App) -> bool;
        fn threaded_by_default(self: &App) -> bool;
        fn list_layout(self: &App) -> ListLayout;
        fn wide_layout(self: &App) -> bool;
        fn menu_button(self: &App) -> bool;
        fn dark_html(self: &App) -> bool;
        fn close_to_tray(self: &App) -> bool;
        /// 1 (Monday) to 7 (Sunday).
        fn set_week_start(self: &App, day: u8);

        fn folder_tree(self: &App) -> Vec<FolderNode>;
        fn open_list(
            self: &App,
            account: &str,
            folder: i64,
            threaded: bool,
            query: &str,
            all_folders: bool,
            filter: ListFilter,
        ) -> u32;
        fn list_groups(self: &App) -> Vec<ListGroup>;
        fn close_list(self: &App);
        fn list_count(self: &App) -> u32;
        fn list_rows(self: &App, offset: u32, count: u32) -> Vec<MessageRow>;
        /// -1 if not in the current list.
        fn list_index_of(self: &App, key: &MessageKey) -> i64;
        /// `from` -1: from the start (or end); returns -1 if there is none.
        fn next_unread(self: &App, from: i64, forward: bool) -> i64;

        fn open_message(self: &App, key: &MessageKey, allow_remote: bool);
        fn resource(self: &App, url: &str) -> Resource;
        fn attachment(self: &App, key: &MessageKey, index: u32) -> Resource;
        fn message_source(self: &App, key: &MessageKey) -> MessageSource;
        fn mark_read(self: &App, keys: &[MessageKey], read: bool);
        fn mark_flagged(self: &App, keys: &[MessageKey], flagged: bool);
        fn move_messages(self: &App, keys: &[MessageKey], account: &str, folder: i64);
        fn delete_messages(self: &App, keys: &[MessageKey]);
        fn archive_messages(self: &App, keys: &[MessageKey]);
        fn sync_now(self: &App);
        /// The address for the browser arrives through `open_url`.
        fn sign_in(self: &App, account: &str);
        /// The result arrives through `sieve_reply` with this request id.
        fn sieve(self: &App, account: &str, action: SieveAction) -> u64;
        /// The result arrives through `autocrypt_reply` with this request id.
        fn autocrypt(self: &App, account: &str, action: AutocryptAction) -> u64;

        fn prepare_reply(self: &App, key: &MessageKey, mode: ReplyMode);
        fn new_draft(self: &App, account: &str) -> Draft;
        fn mailto_draft(self: &App, account: &str, url: &str) -> Draft;
        fn recipient_keys(self: &App, account: &str, smime: bool, to: &str, cc: &str, bcc: &str) -> RecipientKeys;
        fn send(self: &App, draft: Draft) -> u64;
        fn autosave_draft(self: &App, draft: Draft);
        fn save_draft(self: &App, draft: Draft) -> u64;
        fn close_draft(self: &App, id: &str);
        fn edit_draft(self: &App, key: &MessageKey);
        fn convert_body(self: &App, body: &str, from: BodyFormat, to: BodyFormat) -> String;
        fn markdown_preview(self: &App, markdown: &str) -> String;
    }

    unsafe extern "C++" {
        include!("tern-ffi/include/sink.h");

        type EventSink;

        fn folder_tree_changed(self: &EventSink);
        fn list_changed(self: &EventSink, count: u32);
        fn rows_changed(self: &EventSink);
        fn message_loaded(self: &EventSink, view: MessageView);
        fn compose_ready(self: &EventSink, draft: Draft);
        fn account_status(self: &EventSink, account: String, state: u8, text: String);
        fn progress(self: &EventSink, account: String, folder: String, done: u32, total: u32);
        fn config_changed(self: &EventSink, issues: Vec<String>);
        fn draft_queued(self: &EventSink, request: u64, error: String);
        fn draft_saved(self: &EventSink, request: u64, error: String, message: MessageKey);
        fn send_result(self: &EventSink, ok: bool, text: String);
        fn sieve_reply(self: &EventSink, reply: SieveReply);
        fn autocrypt_reply(self: &EventSink, reply: AutocryptReply);
        fn error(self: &EventSink, text: String);
        /// Open this address in the user's browser.
        fn open_url(self: &EventSink, url: String);
        fn raise_window(self: &EventSink, activation_token: String);
        fn compose_mailto(self: &EventSink, url: String, activation_token: String);
        /// A sender picture was found for `email` (PNG/JPEG/GIF).
        fn avatar_ready(self: &EventSink, email: String, image: Vec<u8>);
        /// A freedesktop sound theme event id, e.g. `message-new-email`.
        fn play_sound(self: &EventSink, sound: String);
        /// A new-mail notification was clicked.
        fn show_message(self: &EventSink, key: MessageKey, folder: i64, activation_token: String);
    }

    // C++ builds key lists to pass as slices.
    impl Vec<MessageKey> {}
}

use ffi::*;

/// The C++ sink only posts to the GUI thread (documented contract in
/// `sink.h`), so calling it from any thread is fine.
struct SharedSink(cxx::UniquePtr<EventSink>);
unsafe impl Send for SharedSink {}
unsafe impl Sync for SharedSink {}

impl SharedSink {
    fn get(&self) -> Option<&EventSink> {
        self.0.as_ref()
    }
}

pub struct App(app::App);

fn key_in(k: &MessageKey) -> app::MessageKey {
    app::MessageKey { account: k.account.clone(), id: k.id }
}

fn key_out(k: app::MessageKey) -> MessageKey {
    MessageKey { account: k.account, id: k.id }
}

fn opt_key_out(k: Option<app::MessageKey>) -> MessageKey {
    k.map(key_out).unwrap_or(MessageKey { account: String::new(), id: 0 })
}

fn opt_key_in(k: &MessageKey) -> Option<app::MessageKey> {
    (!k.account.is_empty()).then(|| key_in(k))
}

fn keys_in(keys: &[MessageKey]) -> Vec<app::MessageKey> {
    keys.iter().map(key_in).collect()
}

fn format_out(f: app::BodyFormat) -> BodyFormat {
    match f {
        app::BodyFormat::Plain => BodyFormat::Plain,
        app::BodyFormat::Markdown => BodyFormat::Markdown,
        app::BodyFormat::Html => BodyFormat::Html,
    }
}

fn format_in(f: BodyFormat) -> app::BodyFormat {
    match f {
        BodyFormat::Markdown => app::BodyFormat::Markdown,
        BodyFormat::Html => app::BodyFormat::Html,
        _ => app::BodyFormat::Plain,
    }
}

fn method_in(smime: bool) -> app::CryptoMethod {
    if smime { app::CryptoMethod::Smime } else { app::CryptoMethod::OpenPgp }
}

fn draft_out(d: app::Draft) -> Draft {
    Draft {
        id: d.id,
        account: d.account,
        to: d.to,
        cc: d.cc,
        bcc: d.bcc,
        subject: d.subject,
        body: d.body,
        format: format_out(d.format),
        smime: d.method == app::CryptoMethod::Smime,
        in_reply_to: d.in_reply_to,
        references: d.references,
        attachments: d.attachments,
        sign: d.sign,
        encrypt: d.encrypt,
        encryption_required: d.encryption_required,
        reply_to_message: opt_key_out(d.reply_to_message),
        forward_message: opt_key_out(d.forward_message),
        forward_attached: d.forward_attached,
        draft_message: opt_key_out(d.draft_message),
        recovered: d.recovered,
    }
}

fn draft_in(d: Draft) -> app::Draft {
    app::Draft {
        reply_to_message: opt_key_in(&d.reply_to_message),
        forward_message: opt_key_in(&d.forward_message),
        forward_attached: d.forward_attached,
        draft_message: opt_key_in(&d.draft_message),
        recovered: d.recovered,
        id: d.id,
        account: d.account,
        to: d.to,
        cc: d.cc,
        bcc: d.bcc,
        subject: d.subject,
        body: d.body,
        format: format_in(d.format),
        method: method_in(d.smime),
        in_reply_to: d.in_reply_to,
        references: d.references,
        attachments: d.attachments,
        sign: d.sign,
        encrypt: d.encrypt,
        encryption_required: d.encryption_required,
    }
}

fn person_out(p: app::Person) -> Person {
    Person { name: p.name, email: p.email }
}

fn view_out(v: app::MessageView) -> MessageView {
    MessageView {
        key: key_out(v.key),
        subject: v.subject,
        from: v.from,
        to: v.to,
        cc: v.cc,
        date: v.date,
        url: v.url,
        text_url: v.text_url,
        text: v.text,
        has_html: v.has_html,
        has_remote_content: v.has_remote_content,
        remote_allowed: v.remote_allowed,
        attachments: v
            .attachments
            .into_iter()
            .map(|a| AttachmentInfo {
                index: a.index,
                filename: a.filename,
                content_type: a.content_type,
                size: a.size,
            })
            .collect(),
        encrypted: v.encrypted,
        decryption_failed: v.decryption_failed,
        signature: match v.signature {
            app::SignatureState::None => SignatureState::None,
            app::SignatureState::Good => SignatureState::Good,
            app::SignatureState::Warning => SignatureState::Warning,
            app::SignatureState::Bad => SignatureState::Bad,
            app::SignatureState::Unknown => SignatureState::Unknown,
        },
        signature_text: v.signature_text,
        headers: v.headers.into_iter().map(|h| HeaderField { name: h.name, value: h.value }).collect(),
        sender: person_out(v.sender),
        to_people: v.to_people.into_iter().map(person_out).collect(),
        cc_people: v.cc_people.into_iter().map(person_out).collect(),
        bcc_people: v.bcc_people.into_iter().map(person_out).collect(),
        avatar: v.avatar,
        body_missing: v.body_missing,
        is_setup: v.setup.is_some(),
        setup_damaged: v.setup.as_ref().is_some_and(|s| s.damaged),
        setup_code_begins: v.setup.map(|s| s.code_begins).unwrap_or_default(),
    }
}

fn sieve_reply_out(r: app::SieveReply) -> SieveReply {
    SieveReply {
        request: r.request,
        outcome: match r.outcome {
            app::SieveOutcome::Done => SieveOutcome::Done,
            app::SieveOutcome::Refused => SieveOutcome::Refused,
            app::SieveOutcome::Conflict => SieveOutcome::Conflict,
            app::SieveOutcome::Failed => SieveOutcome::Failed,
        },
        message: r.message,
        line: r.line,
        scripts: r.scripts.into_iter().map(|s| SieveScript { name: s.name, active: s.active }).collect(),
        script: r.script,
        extensions: r.extensions,
    }
}

fn autocrypt_reply_out(r: app::AutocryptReply) -> AutocryptReply {
    AutocryptReply {
        request: r.request,
        error: r.error,
        enabled: r.enabled,
        key: r.key,
        key_from_config: r.key_from_config,
        prefer_encrypt: r.prefer_encrypt,
        peers: r.peers,
        code: r.code,
    }
}

fn deliver(sink: &EventSink, e: app::Event) {
    match e {
        app::Event::FolderTreeChanged => sink.folder_tree_changed(),
        app::Event::ListChanged { count } => sink.list_changed(count),
        app::Event::RowsChanged => sink.rows_changed(),
        app::Event::SieveReply(r) => sink.sieve_reply(sieve_reply_out(r)),
        app::Event::AutocryptReply(r) => sink.autocrypt_reply(autocrypt_reply_out(r)),
        app::Event::MessageLoaded(v) => sink.message_loaded(view_out(v)),
        app::Event::ComposeReady(d) => sink.compose_ready(draft_out(d)),
        app::Event::AccountStatus { account, state, text } => {
            let s = match state {
                app::AccountState::Connecting => AccountState::Connecting,
                app::AccountState::Syncing => AccountState::Syncing,
                app::AccountState::Online => AccountState::Online,
                app::AccountState::Offline => AccountState::Offline,
                app::AccountState::Error => AccountState::Error,
                app::AccountState::SignIn => AccountState::SignIn,
            };
            sink.account_status(account, s.repr, text)
        }
        app::Event::Progress { account, folder, done, total } => sink.progress(account, folder, done, total),
        app::Event::ConfigChanged { issues } => sink.config_changed(issues),
        app::Event::DraftQueued { request, error } => sink.draft_queued(request, error),
        app::Event::DraftSaved { request, error, message } => sink.draft_saved(request, error, opt_key_out(message)),
        app::Event::SendResult { ok, text } => sink.send_result(ok, text),
        app::Event::Error { text } => sink.error(text),
        app::Event::OpenUrl { url } => sink.open_url(url),
        app::Event::RaiseWindow { activation_token } => sink.raise_window(activation_token),
        app::Event::ComposeMailto { url, activation_token } => sink.compose_mailto(url, activation_token),
        app::Event::AvatarReady { email, image } => sink.avatar_ready(email, image),
        app::Event::PlaySound { sound } => sink.play_sound(sound),
        app::Event::ShowMessage { key, folder, activation_token } => {
            sink.show_message(key_out(key), folder.folder, activation_token)
        }
    }
}

fn startup_settings() -> StartupSettings {
    let s = app::startup_settings();
    StartupSettings { spare_renderer: s.spare_renderer }
}

fn export_mail(o: &ExportOptions) -> i32 {
    let options = app::ExportOptions {
        profile: Some(o.profile.clone()).filter(|p| !p.is_empty()),
        accounts: o.accounts.clone(),
        format: if o.maildir { app::ExportFormat::Maildir } else { app::ExportFormat::Mbox },
    };
    match app::export_mail(&options, std::path::Path::new(&o.target), |line| eprintln!("{line}")) {
        Ok(r) => {
            eprintln!("Exported {} messages in {} folders to {}", r.messages, r.folders, o.target);
            if r.missing > 0 {
                eprintln!("{} messages are missing: Tern hasn't downloaded them yet", r.missing);
            }
            i32::from(r.missing > 0)
        }
        Err(e) => {
            eprintln!("tern export: {e}");
            2
        }
    }
}

fn app_new(sink: cxx::UniquePtr<EventSink>) -> Box<App> {
    let sink = SharedSink(sink);
    Box::new(App(app::App::new(move |e| {
        if let Some(s) = sink.get() {
            deliver(s, e);
        }
    })))
}

impl App {
    fn startup_info(&self, requested: &str) -> StartupInfo {
        let i = self.0.startup_info(Some(requested).filter(|r| !r.is_empty()));
        StartupInfo { profiles: i.profiles, auto_profile: i.auto_profile.unwrap_or_default(), issues: i.issues }
    }

    fn last_profile(&self) -> String {
        self.0.last_profile().unwrap_or_default()
    }

    fn open_profile(&self, name: &str) -> OpenResult {
        match self.0.open_profile(name) {
            Ok(()) => OpenResult { ok: true, already_running: false, message: String::new() },
            Err(e) => OpenResult {
                ok: false,
                already_running: matches!(e, app::OpenError::AlreadyRunning(_)),
                message: e.to_string(),
            },
        }
    }

    fn raise_existing(&self, profile: &str, activation_token: &str) -> bool {
        self.0.raise_existing(profile, activation_token)
    }

    fn compose_existing(&self, profile: &str, url: &str, activation_token: &str) -> bool {
        self.0.compose_existing(profile, url, activation_token)
    }

    fn close_profile(&self) {
        self.0.close_profile();
    }

    fn profile_name(&self) -> String {
        self.0.profile_name().unwrap_or_default()
    }

    fn config_issues(&self) -> Vec<String> {
        self.0.config_issues()
    }

    fn config_files(&self, account: &str) -> Vec<ConfigFile> {
        let span = |s: app::ConfigSpan| ConfigSpan {
            start: s.start,
            len: s.len,
            token: match s.token {
                app::ConfigToken::Comment => ConfigToken::Comment,
                app::ConfigToken::Table => ConfigToken::Table,
                app::ConfigToken::Key => ConfigToken::Key,
                app::ConfigToken::String => ConfigToken::String,
                app::ConfigToken::Value => ConfigToken::Value,
                app::ConfigToken::Secret => ConfigToken::Secret,
                app::ConfigToken::Error => ConfigToken::Error,
            },
        };
        let view = |v: app::ConfigFileView| ConfigFile {
            path: v.file.path.display().to_string(),
            exists: v.file.exists,
            text: v.file.text,
            spans: v.file.spans.into_iter().map(span).collect(),
            problems: v.file.read_error.into_iter().chain(v.problems).collect(),
        };
        self.0.config_files(account).into_iter().map(view).collect()
    }

    fn accounts(&self) -> Vec<AccountInfo> {
        self.0
            .accounts()
            .into_iter()
            .map(|a| AccountInfo {
                id: a.id,
                name: a.name,
                email: a.email,
                sign_by_default: a.sign_by_default,
                encrypt_when_possible: a.encrypt_when_possible,
                has_pgp_key: a.has_pgp_key,
                autocrypt: a.autocrypt,
                smime_encrypt_when_possible: a.smime_encrypt_when_possible,
                has_smime_key: a.has_smime_key,
                can_archive: a.can_archive,
                has_sieve: a.has_sieve,
                compose_format: format_out(a.compose_format),
            })
            .collect()
    }

    fn prefer_plain_text(&self) -> bool {
        self.0.prefer_plain_text()
    }

    fn threaded_by_default(&self) -> bool {
        self.0.threaded_by_default()
    }

    fn wide_layout(&self) -> bool {
        self.0.wide_layout()
    }

    fn menu_button(&self) -> bool {
        self.0.menu_button()
    }

    fn set_week_start(&self, day: u8) {
        self.0.set_week_start(day);
    }

    fn close_to_tray(&self) -> bool {
        self.0.close_to_tray()
    }

    fn dark_html(&self) -> bool {
        self.0.dark_html()
    }

    fn list_layout(&self) -> ListLayout {
        let column = |c: app::ListColumn| match c {
            app::ListColumn::Flag => ListColumn::Flag,
            app::ListColumn::Subject => ListColumn::Subject,
            app::ListColumn::From => ListColumn::From,
            app::ListColumn::To => ListColumn::To,
            app::ListColumn::Correspondent => ListColumn::Correspondent,
            app::ListColumn::Date => ListColumn::Date,
            app::ListColumn::Attachment => ListColumn::Attachment,
            app::ListColumn::Size => ListColumn::Size,
        };
        let l = self.0.list_layout();
        ListLayout {
            columns: l.columns.into_iter().map(column).collect(),
            sort_by: column(l.sort_by),
            descending: l.descending,
            cards: l.cards,
        }
    }

    fn folder_tree(&self) -> Vec<FolderNode> {
        self.0
            .folder_tree()
            .into_iter()
            .map(|n| FolderNode {
                account: n.account,
                folder: n.folder,
                depth: n.depth,
                parent: n.parent,
                name: n.name,
                path: n.path,
                role: n.role,
                selectable: n.selectable,
                unread: n.unread,
                total: n.total,
            })
            .collect()
    }

    fn open_list(
        &self,
        account: &str,
        folder: i64,
        threaded: bool,
        query: &str,
        all_folders: bool,
        filter: ListFilter,
    ) -> u32 {
        let filter =
            app::ListFilter { unread: filter.unread, flagged: filter.flagged, attachments: filter.attachments };
        self.0.open_list(app::FolderKey { account: account.to_owned(), folder }, threaded, query, all_folders, filter)
    }

    fn list_groups(&self) -> Vec<ListGroup> {
        self.0
            .list_groups()
            .into_iter()
            .map(|g| ListGroup {
                start: g.start,
                kind: match g.kind {
                    app::DateGroup::Today => DateGroup::Today,
                    app::DateGroup::Yesterday => DateGroup::Yesterday,
                    app::DateGroup::ThisWeek => DateGroup::ThisWeek,
                    app::DateGroup::LastWeek => DateGroup::LastWeek,
                    app::DateGroup::Month => DateGroup::Month,
                },
                year: g.year,
                month: g.month,
            })
            .collect()
    }

    fn close_list(&self) {
        self.0.close_list();
    }

    fn list_count(&self) -> u32 {
        self.0.list_count()
    }

    fn list_rows(&self, offset: u32, count: u32) -> Vec<MessageRow> {
        self.0
            .list_rows(offset, count)
            .into_iter()
            .map(|r| MessageRow {
                key: key_out(r.key),
                depth: r.depth,
                thread_size: r.thread_size,
                date: r.date,
                from: r.from,
                to: r.to,
                subject: r.subject,
                unread: r.unread,
                flagged: r.flagged,
                answered: r.answered,
                forwarded: r.forwarded,
                has_attachments: r.has_attachments,
                encrypted: r.encrypted,
                snippet: r.snippet,
                size: r.size,
                draft: r.draft,
                folder: r.folder,
            })
            .collect()
    }

    fn list_index_of(&self, key: &MessageKey) -> i64 {
        self.0.list_index_of(&key_in(key)).map(i64::from).unwrap_or(-1)
    }

    fn next_unread(&self, from: i64, forward: bool) -> i64 {
        self.0.next_unread(u32::try_from(from).ok(), forward).map(i64::from).unwrap_or(-1)
    }

    fn open_message(&self, key: &MessageKey, allow_remote: bool) {
        self.0.open_message(key_in(key), allow_remote);
    }

    fn resource(&self, url: &str) -> Resource {
        match self.0.resource(url) {
            Some((name, data)) => Resource { found: true, name, data },
            None => Resource { found: false, name: String::new(), data: Vec::new() },
        }
    }

    fn attachment(&self, key: &MessageKey, index: u32) -> Resource {
        match self.0.attachment(&key_in(key), index) {
            Some((name, data)) => Resource { found: true, name, data },
            None => Resource { found: false, name: String::new(), data: Vec::new() },
        }
    }

    fn message_source(&self, key: &MessageKey) -> MessageSource {
        let line = |l: app::SourceLine| match l {
            app::SourceLine::Body => SourceLine::Body,
            app::SourceLine::HeaderField => SourceLine::HeaderField,
            app::SourceLine::HeaderContinuation => SourceLine::HeaderContinuation,
            app::SourceLine::Boundary => SourceLine::Boundary,
            app::SourceLine::Encoded => SourceLine::Encoded,
            app::SourceLine::Quote => SourceLine::Quote,
            app::SourceLine::Armor => SourceLine::Armor,
        };
        match self.0.message_source(&key_in(key)) {
            Some(s) => MessageSource {
                found: true,
                file_name: s.file_name,
                raw: s.raw,
                text: s.text,
                lines: s.lines.into_iter().map(line).collect(),
            },
            None => MessageSource {
                found: false,
                file_name: String::new(),
                raw: Vec::new(),
                text: String::new(),
                lines: Vec::new(),
            },
        }
    }

    fn mark_read(&self, keys: &[MessageKey], read: bool) {
        self.0.mark_read(&keys_in(keys), read);
    }

    fn mark_flagged(&self, keys: &[MessageKey], flagged: bool) {
        self.0.mark_flagged(&keys_in(keys), flagged);
    }

    fn move_messages(&self, keys: &[MessageKey], account: &str, folder: i64) {
        self.0.move_messages(&keys_in(keys), &app::FolderKey { account: account.to_owned(), folder });
    }

    fn delete_messages(&self, keys: &[MessageKey]) {
        self.0.delete_messages(&keys_in(keys));
    }

    fn archive_messages(&self, keys: &[MessageKey]) {
        self.0.archive_messages(&keys_in(keys));
    }

    fn sync_now(&self) {
        self.0.sync_now();
    }

    fn sign_in(&self, account: &str) {
        self.0.sign_in(account);
    }

    fn sieve(&self, account: &str, a: SieveAction) -> u64 {
        let action = match a.kind {
            SieveActionKind::Open => app::SieveAction::Open { name: a.name },
            SieveActionKind::Check => app::SieveAction::Check { script: a.script },
            SieveActionKind::Save => app::SieveAction::Save {
                name: a.name,
                script: a.script,
                original: (!a.is_new).then_some(a.original),
                overwrite: a.overwrite,
            },
            SieveActionKind::Activate => app::SieveAction::Activate { name: Some(a.name).filter(|n| !n.is_empty()) },
            SieveActionKind::Delete => app::SieveAction::Delete { name: a.name },
            _ => app::SieveAction::List,
        };
        self.0.sieve(account, action)
    }

    fn autocrypt(&self, account: &str, a: AutocryptAction) -> u64 {
        let action = match a.kind {
            AutocryptActionKind::CreateKey => app::AutocryptAction::CreateKey,
            AutocryptActionKind::SendSetup => app::AutocryptAction::SendSetup,
            AutocryptActionKind::Import => app::AutocryptAction::Import { message: a.message, code: a.code },
            _ => app::AutocryptAction::Status,
        };
        self.0.autocrypt(account, action)
    }

    fn prepare_reply(&self, key: &MessageKey, mode: ReplyMode) {
        let mode = match mode {
            ReplyMode::ReplyAll => app::ReplyMode::ReplyAll,
            ReplyMode::Forward => app::ReplyMode::Forward,
            _ => app::ReplyMode::Reply,
        };
        self.0.prepare_reply(key_in(key), mode);
    }

    fn new_draft(&self, account: &str) -> Draft {
        draft_out(self.0.new_draft(account))
    }

    fn mailto_draft(&self, account: &str, url: &str) -> Draft {
        draft_out(self.0.mailto_draft(account, url))
    }

    fn recipient_keys(&self, account: &str, smime: bool, to: &str, cc: &str, bcc: &str) -> RecipientKeys {
        let k = self.0.recipient_keys(account, method_in(smime), to, cc, bcc);
        RecipientKeys {
            valid: k.valid,
            recipients: k.recipients,
            missing: k.missing,
            unsure: k.unsure,
            encrypt: k.encrypt,
        }
    }

    fn send(&self, draft: Draft) -> u64 {
        self.0.send(draft_in(draft))
    }

    fn autosave_draft(&self, draft: Draft) {
        self.0.autosave_draft(draft_in(draft));
    }

    fn save_draft(&self, draft: Draft) -> u64 {
        self.0.save_draft(draft_in(draft))
    }

    fn close_draft(&self, id: &str) {
        self.0.close_draft(id);
    }

    fn edit_draft(&self, key: &MessageKey) {
        self.0.edit_draft(key_in(key));
    }

    fn convert_body(&self, body: &str, from: BodyFormat, to: BodyFormat) -> String {
        self.0.convert_body(body, format_in(from), format_in(to))
    }

    fn markdown_preview(&self, markdown: &str) -> String {
        self.0.markdown_preview(markdown)
    }
}
