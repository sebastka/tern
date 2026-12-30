//! Configuration file schema (ARCHITECTURE.md §5).
//!
//! All structs use `deny_unknown_fields` so typos are reported instead of
//! silently ignored: the config is the only way to change settings, so it must
//! be strict.

use serde::Deserialize;

/// `tern.toml`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct GlobalConfig {
    pub default_profile: Option<String>,
    pub ask_on_startup: AskOnStartup,
    pub ui: UiConfig,
    pub gpg: GpgConfig,
    pub gpgsm: GpgsmConfig,
    pub compose: ComposeConfig,
    pub memory: MemoryConfig,
    /// Default Sent folder for all profiles (see `AccountConfig`).
    pub sent_folder: Option<String>,
    pub notifications: NotificationsConfig,
    pub avatars: AvatarsConfig,
}

/// `[avatars]` in tern.toml: sender pictures looked up online. A lookup
/// tells the sender's domain (or the avatar service) that you opened their
/// mail, so it's off unless enabled.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct AvatarsConfig {
    pub lookup: AvatarLookup,
    /// Tried in this order.
    pub sources: Vec<AvatarSource>,
}

impl Default for AvatarsConfig {
    fn default() -> Self {
        Self { lookup: AvatarLookup::Off, sources: vec![AvatarSource::Webfinger, AvatarSource::Libravatar] }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AvatarLookup {
    /// Initials only; cached pictures aren't shown either.
    #[default]
    Off,
    /// Only for messages whose remote content is allowed (`allow_senders`,
    /// or "Load" clicked for the message).
    Trusted,
    /// Every sender (once; results are cached).
    All,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AvatarSource {
    /// The sender's domain: `/.well-known/webfinger` avatar link (RFC 7033).
    Webfinger,
    /// libravatar.org, by SHA-256 of the address (falls back to Gravatar).
    Libravatar,
}

/// `[notifications]` in tern.toml, profile.toml or an account file; the
/// most specific setting wins, per key.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct NotificationsConfig {
    /// Desktop notification for new unread mail. Default: on.
    pub enabled: Option<bool>,
    /// Play the sound theme's `message-new-email` sound. Default: on.
    pub sound: Option<bool>,
    /// Folders that notify, `/` between levels. `"*"` is every folder,
    /// `"Lists/*"` is `Lists` and everything below it. Default: `["INBOX"]`.
    pub folders: Option<Vec<String>>,
    /// Folders that never notify, same patterns; they win over `folders`.
    /// Default: none.
    pub exclude_folders: Option<Vec<String>>,
}

/// `[memory]` in tern.toml.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct MemoryConfig {
    /// Upper bound for rendered messages kept in memory (bodies, inline
    /// images and attachments), in MiB. The message on screen is always kept.
    pub message_cache_mb: u32,
    /// Keep a spare Chromium renderer process ready, so the next message
    /// view starts faster (about 30 MiB). Applies after a restart.
    pub spare_renderer: bool,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self { message_cache_mb: 64, spare_renderer: true }
    }
}

/// Wrapper so the default is `true` without a custom serde function per field.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct AskOnStartup(pub bool);

impl Default for AskOnStartup {
    fn default() -> Self {
        Self(true)
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct UiConfig {
    /// Show the plain-text alternative instead of HTML when both exist.
    pub prefer_plain_text: bool,
    /// Show message lists threaded (JWZ) instead of flat.
    pub threaded: bool,
    pub layout: WindowLayout,
    pub menu: MenuStyle,
    /// Darken HTML mail when the desktop uses a dark theme.
    pub dark_html: bool,
    /// Closing the main window hides it in the system tray instead of quitting.
    pub close_to_tray: bool,
    pub message_list: MessageListConfig,
}

/// Where the message is shown.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WindowLayout {
    /// Below the message list.
    #[default]
    Classic,
    /// To the right of it.
    Wide,
}

/// Where the menus are.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MenuStyle {
    #[default]
    Bar,
    /// Behind one button in the toolbar.
    Button,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            prefer_plain_text: false,
            threaded: true,
            layout: WindowLayout::Classic,
            menu: MenuStyle::Bar,
            dark_html: false,
            close_to_tray: false,
            message_list: MessageListConfig::default(),
        }
    }
}

/// `[ui.message_list]` in tern.toml.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct MessageListConfig {
    /// Columns shown, left to right.
    pub columns: Vec<ListField>,
    /// Sort key. It doesn't need to be a shown column. In threaded mode it
    /// orders whole threads (by their newest message for `date`, by the
    /// first message otherwise); messages inside a thread stay chronological.
    pub sort_by: ListField,
    pub sort_order: SortOrder,
    /// Section headers ("Today", "Yesterday", "Last week", months) when
    /// sorted by date.
    pub group_by_date: bool,
    pub style: ListStyle,
    /// Decrypt the subjects of encrypted messages in the background, so the
    /// list shows them before the messages are opened. Asks for the
    /// passphrase or PIN when Tern starts.
    pub decrypt_subjects: bool,
}

/// How a message looks in the list.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ListStyle {
    /// One line with columns.
    #[default]
    Table,
    /// Two lines: sender and date, then subject and the beginning of the
    /// text. `columns` has no effect.
    Cards,
}

impl Default for MessageListConfig {
    fn default() -> Self {
        Self {
            columns: vec![
                ListField::Flag,
                ListField::Subject,
                ListField::Correspondent,
                ListField::Date,
                ListField::Attachment,
            ],
            sort_by: ListField::Date,
            sort_order: SortOrder::Desc,
            group_by_date: true,
            style: ListStyle::Table,
            decrypt_subjects: true,
        }
    }
}

/// A message list column, also usable as sort key.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum ListField {
    /// Flagged / unread / answered / forwarded state. Sorts flagged first, then unread
    /// (with `desc`).
    Flag,
    Subject,
    From,
    To,
    /// From, or To in Sent and Drafts folders.
    Correspondent,
    Date,
    /// Attachment / encrypted marker.
    Attachment,
    Size,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SortOrder {
    Asc,
    #[default]
    Desc,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct GpgConfig {
    /// The gpg binary, looked up in `$PATH` unless absolute.
    pub program: String,
    /// Allow `gpg --locate-keys` (WKD) when a recipient key is missing.
    pub wkd_lookup: bool,
}

impl Default for GpgConfig {
    fn default() -> Self {
        Self { program: "gpg".into(), wkd_lookup: false }
    }
}

/// `[gpgsm]` in tern.toml: S/MIME.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct GpgsmConfig {
    /// The gpgsm binary, looked up in `$PATH` unless absolute.
    pub program: String,
    /// Check whether certificates were revoked. This contacts servers named
    /// in the certificate, which can tell the sender that you read the mail.
    pub crl_checks: bool,
}

impl Default for GpgsmConfig {
    fn default() -> Self {
        Self { program: "gpgsm".into(), crl_checks: false }
    }
}

/// `profiles/<name>/profile.toml`
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ProfileConfig {
    /// Identity defaults, used by accounts that don't set their own.
    pub display_name: Option<String>,
    pub pgp: Option<PgpConfig>,
    pub autocrypt: Option<AutocryptConfig>,
    pub store: StoreConfig,
    pub remote_content: RemoteContentConfig,
    /// Default archive folder pattern for all accounts (see `AccountConfig`).
    pub archive: Option<String>,
    /// Default Sent folder for all accounts (see `AccountConfig`).
    pub sent_folder: Option<String>,
    /// Account ids (file names without `.toml`) in the order they are shown.
    /// Accounts not listed follow, sorted by id.
    pub account_order: Vec<String>,
    pub compose: ComposeConfig,
    pub notifications: NotificationsConfig,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct StoreConfig {
    /// zstd-compress message blobs (§8).
    pub compress: bool,
    /// zstd level, 1..=19.
    pub compression_level: i32,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self { compress: true, compression_level: 3 }
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct RemoteContentConfig {
    /// Senders (exact addresses, or `@domain`) whose remote content is always
    /// loaded.
    pub allow_senders: Vec<String>,
}

impl RemoteContentConfig {
    pub fn allows(&self, sender: &str) -> bool {
        let sender = sender.trim().to_ascii_lowercase();
        self.allow_senders.iter().any(|a| {
            let a = a.trim().to_ascii_lowercase();
            if a.starts_with('@') { sender.ends_with(&a) } else { sender == a }
        })
    }
}

/// `profiles/<name>/accounts/<id>.toml`
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AccountConfig {
    pub name: String,
    pub email: String,
    pub display_name: Option<String>,
    /// Either this and `smtp`, or `jmap`.
    pub imap: Option<ImapConfig>,
    /// With `[jmap]`, only needed if mail is to be sent another way.
    pub smtp: Option<SmtpConfig>,
    pub jmap: Option<JmapConfig>,
    /// Filters on the server; without it, Tern doesn't offer them.
    pub sieve: Option<SieveConfig>,
    /// Sign in through the browser instead of with a password.
    pub oauth2: Option<OAuth2Config>,
    pub pgp: Option<PgpConfig>,
    pub autocrypt: Option<AutocryptConfig>,
    /// S/MIME. Only per account: a certificate is issued for an address.
    pub smime: Option<SmimeConfig>,
    #[serde(default)]
    pub sync: SyncConfig,
    /// Folder for the Archive action, e.g. `"Archive/{year}"`. `{year}` and
    /// `{month}` come from the message date; `/` separates levels. Without
    /// it (here or in profile.toml), archiving is disabled.
    pub archive: Option<String>,
    /// Folder that receives copies of sent mail, e.g. `"Sent Items"`; `/`
    /// separates levels. Created if missing. Without it (here, in
    /// profile.toml or in tern.toml), the server's `\Sent` folder is used.
    pub sent_folder: Option<String>,
    #[serde(default)]
    pub compose: ComposeConfig,
    #[serde(default)]
    pub notifications: NotificationsConfig,
}

impl AccountConfig {
    /// The user name for reading mail.
    pub fn login_name(&self) -> &str {
        match (&self.imap, &self.jmap) {
            (Some(i), _) => &i.username,
            (None, Some(j)) => j.username.as_deref().unwrap_or(&self.email),
            (None, None) => &self.email,
        }
    }
}

/// `[jmap]` in an account file: reads and sends mail over HTTPS.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct JmapConfig {
    /// The server (`https://mail.example.org`), or its JMAP session address if
    /// it isn't at the standard `/.well-known/jmap`.
    pub url: String,
    /// Default: the account's `email`.
    pub username: Option<String>,
    /// Without it and `token`, `[oauth2]` is used.
    pub password: Option<PasswordSource>,
    /// An API token instead of a password (e.g. Fastmail).
    pub token: Option<PasswordSource>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ImapConfig {
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub tls: TlsMode,
    pub username: String,
    /// Without it, `[oauth2]` is used.
    pub password: Option<PasswordSource>,
}

impl ImapConfig {
    pub fn effective_port(&self) -> u16 {
        self.port.unwrap_or(match self.tls {
            TlsMode::Implicit => 993,
            TlsMode::Starttls | TlsMode::InsecurePlaintext => 143,
        })
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SmtpConfig {
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub tls: TlsMode,
    pub username: String,
    /// Without it, `[oauth2]` is used.
    pub password: Option<PasswordSource>,
    /// Append sent mail to the Sent folder. Set to `false` for servers that
    /// already store submitted mail there (e.g. Gmail).
    #[serde(default = "yes")]
    pub save_to_sent: bool,
}

impl SmtpConfig {
    pub fn effective_port(&self) -> u16 {
        self.port.unwrap_or(match self.tls {
            TlsMode::Implicit => 465,
            TlsMode::Starttls | TlsMode::InsecurePlaintext => 587,
        })
    }
}

/// `[sieve]` in an account file: the server's ManageSieve service. What isn't
/// set is taken from `[imap]`, so an empty table is usually enough; with
/// `[jmap]`, `host` is needed.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct SieveConfig {
    pub host: Option<String>,
    /// Default: 4190.
    pub port: Option<u16>,
    /// Default: `starttls`, the only kind in the standard. A test server
    /// without TLS must be marked here, too.
    pub tls: Option<TlsMode>,
    pub username: Option<String>,
    pub password: Option<PasswordSource>,
}

impl SieveConfig {
    pub fn effective_port(&self) -> u16 {
        self.port.unwrap_or(4190)
    }

    pub fn effective_tls(&self) -> TlsMode {
        self.tls.unwrap_or(TlsMode::Starttls)
    }
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TlsMode {
    #[default]
    Implicit,
    Starttls,
    /// No TLS at all. Only for local test servers; rejected unless the host is
    /// a loopback address.
    InsecurePlaintext,
}

/// Format of the message editor.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ComposeFormat {
    #[default]
    Plain,
    Markdown,
    Html,
}

/// `[compose]` in tern.toml, profile.toml or an account file; the most
/// specific setting wins.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct ComposeConfig {
    /// Editor mode for new messages and replies.
    pub format: Option<ComposeFormat>,
    /// Signature file: `.txt`, `.md` or `.html`, relative to the config
    /// directory (`~/.config/tern/`) unless absolute. Not in tern.toml.
    pub signature: Option<String>,
}

/// Where a password comes from. Plaintext passwords are not representable.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PasswordSource {
    /// Shell command; the first line of stdout is the password.
    pub command: Option<String>,
    /// Secret Service lookup; see [`crate::secrets`] for the syntax.
    pub keyring: Option<String>,
}

/// `[oauth2]` in an account file. Tern has no registration of its own with the
/// providers, so the user brings a client id.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OAuth2Config {
    /// Fills in the addresses and scopes; without it they must be given.
    pub provider: Option<OAuth2Provider>,
    pub client_id: String,
    /// Google gives desktop applications one; Microsoft forbids it.
    pub client_secret: Option<PasswordSource>,
    /// Microsoft only: the organization (domain or id). Default: `common`.
    pub tenant: Option<String>,
    pub auth_url: Option<String>,
    pub token_url: Option<String>,
    pub scopes: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OAuth2Provider {
    Google,
    Microsoft,
}

/// Where and how to sign in, from [`OAuth2Config`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuth2Endpoints {
    pub auth_url: String,
    pub token_url: String,
    /// Space-separated.
    pub scope: String,
    /// Host of the loopback redirect address. Microsoft ignores the port only
    /// for `localhost`; Google advises against that name.
    pub redirect_host: &'static str,
}

impl OAuth2Config {
    pub fn endpoints(&self) -> OAuth2Endpoints {
        let (auth_url, token_url, scope, redirect_host) = match self.provider {
            Some(OAuth2Provider::Google) => (
                "https://accounts.google.com/o/oauth2/v2/auth".to_owned(),
                "https://oauth2.googleapis.com/token".to_owned(),
                "https://mail.google.com/",
                "127.0.0.1",
            ),
            Some(OAuth2Provider::Microsoft) => {
                let base = format!(
                    "https://login.microsoftonline.com/{}/oauth2/v2.0",
                    self.tenant.as_deref().unwrap_or("common")
                );
                (
                    format!("{base}/authorize"),
                    format!("{base}/token"),
                    "offline_access https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send",
                    "localhost",
                )
            }
            None => (String::new(), String::new(), "", "127.0.0.1"),
        };
        OAuth2Endpoints {
            auth_url: self.auth_url.clone().unwrap_or(auth_url),
            token_url: self.token_url.clone().unwrap_or(token_url),
            scope: self.scopes.as_ref().map_or_else(|| scope.to_owned(), |s| s.join(" ")),
            redirect_host,
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PgpConfig {
    /// Key ID or fingerprint (`0x` prefix optional).
    pub key: String,
    #[serde(default)]
    pub sign_by_default: bool,
    #[serde(default)]
    pub encrypt_when_possible: bool,
    /// Encrypt the subject too (RFC 9788); servers see "[...]".
    #[serde(default = "yes")]
    pub encrypt_subject: bool,
}

/// `[autocrypt]`: exchange OpenPGP keys through mail headers. On if the table
/// is there.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct AutocryptConfig {
    /// `false` in an account file turns off what profile.toml turned on.
    pub enabled: bool,
    /// Ask others to encrypt to this account by default, and do so with those
    /// who ask for the same. Default: no, or what the program preferred that
    /// the key was imported from.
    pub prefer_encrypt: Option<bool>,
}

impl Default for AutocryptConfig {
    fn default() -> Self {
        Self { enabled: true, prefer_encrypt: None }
    }
}

/// `[smime]` in an account file.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SmimeConfig {
    /// Fingerprint of the account's certificate (`0x` prefix optional).
    pub key: String,
    #[serde(default)]
    pub sign_by_default: bool,
    #[serde(default)]
    pub encrypt_when_possible: bool,
    /// Encrypt the subject too (RFC 9788). Off, unlike for OpenPGP: common
    /// S/MIME clients such as Outlook only show "[...]" then.
    #[serde(default)]
    pub encrypt_subject: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct SyncConfig {
    /// Folders watched with IDLE in addition to INBOX: patterns, as in
    /// `[notifications]`.
    pub idle_folders: Vec<String>,
    /// Polling interval for all other folders, in seconds.
    pub poll_interval_secs: u64,
    /// Folders neither synced nor shown, same patterns.
    pub exclude_folders: Vec<String>,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self { idle_folders: Vec::new(), poll_interval_secs: 300, exclude_folders: Vec::new() }
    }
}
