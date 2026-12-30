//! Plain data crossing the frontend boundary (ARCHITECTURE.md §4): owned
//! strings, integers, vectors and simple enums only, so `cxx` can map them
//! directly.

use serde::{Deserialize, Serialize};
use tern_config::ConfigFile;

/// Identifies a message: account id + local message id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MessageKey {
    pub account: String,
    pub id: i64,
}

/// Identifies a folder: account id + local folder id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FolderKey {
    pub account: String,
    pub folder: i64,
}

/// What the startup code needs to decide whether to show the profile picker.
#[derive(Debug, Clone, Default)]
pub struct StartupInfo {
    pub profiles: Vec<String>,
    /// Set when the picker can be skipped (single profile, `--profile`, or
    /// `ask_on_startup = false` with a valid `default_profile`).
    pub auto_profile: Option<String>,
    /// Problems in `tern.toml`.
    pub issues: Vec<String>,
}

/// One node of the folder tree, in display order (pre-order). Account roots
/// have `folder == 0` and `depth == 0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderNode {
    pub account: String,
    pub folder: i64,
    pub depth: u32,
    /// Index of the parent node in the same list, or -1 for account roots.
    pub parent: i32,
    /// Display name: account name for roots, leaf name for folders.
    pub name: String,
    /// Full server-side name (empty for account roots).
    pub path: String,
    /// `inbox`, `sent`, ... or empty.
    pub role: String,
    pub selectable: bool,
    pub unread: u32,
    pub total: u32,
}

/// A message list column (and sort key), from `[ui.message_list]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ListColumn {
    Flag,
    Subject,
    From,
    To,
    /// From, or To in Sent and Drafts folders.
    Correspondent,
    Date,
    Attachment,
    Size,
}

/// Quick filters of the message list; all off shows everything. With any
/// on, the list is flat (like search results).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ListFilter {
    pub unread: bool,
    pub flagged: bool,
    pub attachments: bool,
}

impl ListFilter {
    pub fn any(&self) -> bool {
        self.unread || self.flagged || self.attachments
    }
}

/// A date section of the message list (when sorted by date).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DateGroup {
    Today,
    Yesterday,
    /// Earlier this week (see `App::set_week_start`).
    ThisWeek,
    LastWeek,
    /// A calendar month: `year` and `month` of [`ListGroup`].
    Month,
}

/// A section header in the message list, before row `start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListGroup {
    /// Index of the first row (in `list_rows` numbering) of the section.
    pub start: u32,
    pub kind: DateGroup,
    /// For `Month`; 0 otherwise.
    pub year: i32,
    pub month: u32,
}

/// Message list columns and order, as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListLayout {
    /// Left to right.
    pub columns: Vec<ListColumn>,
    /// May be a column that isn't shown.
    pub sort_by: ListColumn,
    pub descending: bool,
    /// Two lines per message instead of columns.
    pub cards: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageRow {
    pub key: MessageKey,
    /// Thread depth (0 in flat mode).
    pub depth: u32,
    /// Messages in the thread, on thread roots in threaded mode; else 0.
    pub thread_size: u32,
    /// Unix seconds.
    pub date: i64,
    pub from: String,
    pub to: String,
    pub subject: String,
    pub unread: bool,
    pub flagged: bool,
    pub answered: bool,
    /// `$Forwarded` keyword (set by Tern and most other clients).
    pub forwarded: bool,
    pub has_attachments: bool,
    pub encrypted: bool,
    /// The beginning of the text. Only with `ListLayout::cards`, and empty
    /// until it is known (then `Event::RowsChanged`).
    pub snippet: String,
    pub size: u32,
    /// In the Drafts folder.
    pub draft: bool,
    /// The folder's name, `/` between levels, when the list covers all
    /// folders; else empty.
    pub folder: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SignatureState {
    #[default]
    None,
    Good,
    /// Valid, but the key isn't trusted or something expired/was revoked.
    Warning,
    Bad,
    /// Missing public key or error.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentInfo {
    pub index: u32,
    pub filename: String,
    pub content_type: String,
    pub size: u64,
}

/// A sender or recipient, for display (name may be empty).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Person {
    pub name: String,
    pub email: String,
}

/// One header field, for the extended header view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderField {
    pub name: String,
    pub value: String,
}

/// A config file for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFileView {
    pub file: ConfigFile,
    /// What is wrong with it.
    pub problems: Vec<String>,
}

/// What a line of the message source is, for coloring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceLine {
    Body,
    /// `Name: value` (message or MIME part header).
    HeaderField,
    /// A folded header line (starts with a space or tab).
    HeaderContinuation,
    /// A multipart boundary line.
    Boundary,
    /// Base64 data.
    Encoded,
    /// `>` quoted text.
    Quote,
    /// `-----BEGIN/END PGP ...` lines.
    Armor,
}

/// A message's source as stored (exactly as received).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageSource {
    /// Suggested file name for saving (`<subject>.eml`).
    pub file_name: String,
    /// The bytes to save.
    pub raw: Vec<u8>,
    /// For display: `raw` as text, one line per raw line.
    pub text: String,
    /// One entry per line of `text`.
    pub lines: Vec<SourceLine>,
}

/// The rendered message, as decided by the shared rendering policy (§10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageView {
    pub key: MessageKey,
    pub subject: String,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub date: i64,
    /// `tern-msg:` URL of the document to show by default (HTML or the
    /// plain-text rendering, depending on content and preference).
    pub url: String,
    /// `tern-msg:` URL of the plain-text rendering (always available).
    pub text_url: String,
    /// Plain text body (for quoting, copying).
    pub text: String,
    pub has_html: bool,
    pub has_remote_content: bool,
    /// Remote content may be loaded (per message or sender allow-list).
    pub remote_allowed: bool,
    pub attachments: Vec<AttachmentInfo>,
    pub encrypted: bool,
    /// Decryption failed: the body is the error explanation.
    pub decryption_failed: bool,
    pub signature: SignatureState,
    pub signature_text: String,
    /// All header fields in order (empty while the body is missing).
    pub headers: Vec<HeaderField>,
    /// Structured sender and recipients, for the header pane.
    pub sender: Person,
    pub to_people: Vec<Person>,
    pub cc_people: Vec<Person>,
    /// Empty while the body is missing.
    pub bcc_people: Vec<Person>,
    /// Sender picture (PNG/JPEG/GIF), empty if none; see `[avatars]`. A
    /// lookup started for this message arrives as `Event::AvatarReady`.
    pub avatar: Vec<u8>,
    /// Body not downloaded yet (header-only sync so far).
    pub body_missing: bool,
    /// The key of this account from another mail program (Autocrypt).
    pub setup: Option<SetupInfo>,
}

/// Editor mode / body format of an outgoing message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BodyFormat {
    #[default]
    Plain,
    Markdown,
    /// `body` is HTML (from a rich-text editor).
    Html,
}

/// How a message is signed and encrypted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CryptoMethod {
    #[default]
    OpenPgp,
    Smime,
}

/// An outgoing message as entered in the composer. Address fields are
/// free-form comma-separated lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Draft {
    /// Names the draft while it is being written (autosave, attachments kept
    /// in memory). Given by the core; frontends pass it back unchanged.
    pub id: String,
    pub account: String,
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    /// In the format given by `format`.
    pub body: String,
    pub format: BodyFormat,
    pub in_reply_to: String,
    /// Space-separated Message-IDs without brackets.
    pub references: String,
    /// Local file paths, or `tern-attachment:<hash>/<file name>` for
    /// attachments of the saved draft this was opened from.
    pub attachments: Vec<String>,
    /// What `sign` and `encrypt` use.
    pub method: CryptoMethod,
    pub sign: bool,
    pub encrypt: bool,
    /// A reply to or forward of encrypted mail: it quotes decrypted text, so
    /// it must stay encrypted (the composer doesn't turn `encrypt` off).
    pub encryption_required: bool,
    /// When replying: mark this message as answered after sending.
    pub reply_to_message: Option<MessageKey>,
    /// When forwarding: attach this message as `message/rfc822`.
    pub forward_message: Option<MessageKey>,
    /// The forwarded message is among `attachments` already (a saved draft
    /// contains it).
    pub forward_attached: bool,
    /// The message in the Drafts folder this was opened from or last saved
    /// as. Saving replaces it; sending removes it.
    pub draft_message: Option<MessageKey>,
    /// Restored after a crash or a failed upload: not saved anywhere else, so
    /// closing the composer must ask.
    pub recovered: bool,
}

/// Which recipients of a draft can be encrypted to, without looking for keys
/// on the network.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecipientKeys {
    /// The address fields could be parsed (not while half-typed).
    pub valid: bool,
    /// Distinct recipient addresses (To, Cc and Bcc).
    pub recipients: u32,
    /// Recipients without a usable key.
    pub missing: Vec<String>,
    /// Recipients whose key may be outdated or came from somebody else
    /// (Autocrypt): ask before encrypting, unless replying to encrypted mail.
    pub unsure: Vec<String>,
    /// Encrypt by default: everybody has a key, and it is wanted
    /// (`encrypt_when_possible`, or both sides prefer it with Autocrypt).
    pub encrypt: bool,
}

impl RecipientKeys {
    /// Every recipient has a key, and there is at least one recipient.
    pub fn all_have_keys(&self) -> bool {
        self.valid && self.recipients > 0 && self.missing.is_empty()
    }
}

/// A message that carries the user's own key to another mail program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupInfo {
    /// It can't be used.
    pub damaged: bool,
    /// The first digits of its code, to tell several apart. May be empty.
    pub code_begins: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutocryptAction {
    /// Only look.
    Status,
    /// Create a key for the account, which must have none.
    CreateKey,
    /// Send the account's secret key to itself, locked with a code.
    SendSetup,
    /// Use the key in a setup message (see `MessageView::setup`).
    Import { message: i64, code: String },
}

/// Result of `App::autocrypt`: what it did, and the state afterwards.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutocryptReply {
    pub request: u64,
    /// Empty if all went well.
    pub error: String,
    /// `[autocrypt]` is on for the account.
    pub enabled: bool,
    /// The account's key; empty if it has none.
    pub key: String,
    /// It is the one in `[pgp]`.
    pub key_from_config: bool,
    pub prefer_encrypt: bool,
    /// Correspondents with a known key.
    pub peers: u32,
    /// After `SendSetup`: the code. It isn't stored anywhere.
    pub code: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyMode {
    Reply,
    ReplyAll,
    Forward,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountInfo {
    pub id: String,
    pub name: String,
    pub email: String,
    pub sign_by_default: bool,
    /// `[pgp] encrypt_when_possible`
    pub encrypt_when_possible: bool,
    pub has_pgp_key: bool,
    /// `[autocrypt]` is on: OpenPGP-encrypted mail should be signed, too.
    pub autocrypt: bool,
    /// `[smime] encrypt_when_possible`
    pub smime_encrypt_when_possible: bool,
    /// Has `[smime]`.
    pub has_smime_key: bool,
    /// An archive folder pattern is configured.
    pub can_archive: bool,
    /// Has `[sieve]`: filters on the server can be edited.
    pub has_sieve: bool,
    pub compose_format: BodyFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountState {
    Connecting,
    Syncing,
    Online,
    Offline,
    /// Needs user action (e.g. authentication failed).
    Error,
    /// The user must sign in through the browser: `App::sign_in`.
    SignIn,
}

/// What to do with the filter scripts on the mail server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SieveAction {
    List,
    Open {
        name: String,
    },
    /// Only have the server look for errors.
    Check {
        script: String,
    },
    Save {
        name: String,
        script: String,
        /// The text it was opened with, `None` for a new script. If the
        /// server has something else, the outcome is `Conflict`.
        original: Option<String>,
        /// Save in any case.
        overwrite: bool,
    },
    /// Run this script (only one can run), or none.
    Activate {
        name: Option<String>,
    },
    Delete {
        name: String,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SieveOutcome {
    #[default]
    Done,
    /// The server said no, usually because the script has an error.
    Refused,
    /// Not saved: the script on the server isn't the one that was opened.
    Conflict,
    /// Couldn't connect or log in, or got an unexpected answer.
    Failed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SieveReply {
    pub request: u64,
    pub outcome: SieveOutcome,
    /// The error, or the server's warnings about a script.
    pub message: String,
    /// Line of the script `message` is about; 0 if unknown.
    pub line: u32,
    /// All scripts, after the action. Empty if the outcome is `Failed`.
    pub scripts: Vec<SieveScript>,
    /// Result of `SieveAction::Open`.
    pub script: String,
    /// Sieve extensions the server has (`fileinto`, `vacation`...).
    pub extensions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SieveScript {
    pub name: String,
    pub active: bool,
}

/// Events delivered to the frontend through the registered callback, on a
/// runtime thread. Frontends must hop to their UI thread before acting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Folders added/removed/renamed or counts changed: re-read the tree.
    FolderTreeChanged,
    /// The current message list changed: re-read `list_rows`.
    ListChanged {
        count: u32,
    },
    /// Same messages in the same order, but `list_rows` has new details.
    RowsChanged,
    /// Result of `open_message`.
    MessageLoaded(MessageView),
    /// Open this draft in a composer: the result of `prepare_reply` or
    /// `edit_draft`, or a draft restored after a crash.
    ComposeReady(Draft),
    AccountStatus {
        account: String,
        state: AccountState,
        text: String,
    },
    /// Download progress of one folder.
    Progress {
        account: String,
        folder: String,
        done: u32,
        total: u32,
    },
    /// The configuration files changed, if only in a comment; `issues` is
    /// empty when they are valid.
    ConfigChanged {
        issues: Vec<String>,
    },
    /// Result of `send`: the message was built and queued in the outbox
    /// (`error` empty), or could not be built (bad address, missing key...).
    DraftQueued {
        request: u64,
        error: String,
    },
    /// Result of `save_draft`: `message` is the saved draft, or `error` says
    /// why it couldn't be saved.
    DraftSaved {
        request: u64,
        error: String,
        message: Option<MessageKey>,
    },
    /// Result of `sieve`.
    SieveReply(SieveReply),
    /// Result of `autocrypt`.
    AutocryptReply(AutocryptReply),
    /// An outgoing message was sent (`ok`) or failed.
    SendResult {
        ok: bool,
        text: String,
    },
    /// Non-fatal error to show in the status bar.
    Error {
        text: String,
    },
    /// Open this address in the user's browser (result of `sign_in`).
    OpenUrl {
        url: String,
    },
    /// Another `tern` process asked this one to show itself.
    RaiseWindow {
        activation_token: String,
    },
    /// Another `tern` process passed on a `mailto:` link: write to it (see
    /// `App::mailto_draft`).
    ComposeMailto {
        url: String,
        activation_token: String,
    },
    /// A sender picture was found (PNG/JPEG/GIF); show it if `email` is the
    /// sender of the message on screen.
    AvatarReady {
        email: String,
        image: Vec<u8>,
    },
    /// Play a sound from the freedesktop sound theme (an event id such as
    /// `message-new-email`).
    PlaySound {
        sound: String,
    },
    /// The user clicked a new-mail notification: raise the window (with the
    /// XDG activation token, if any) and show this message in its folder.
    ShowMessage {
        key: MessageKey,
        folder: FolderKey,
        activation_token: String,
    },
}
