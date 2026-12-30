//! Config files for display: the text with secrets masked, and what to color.
//! Frontends don't parse TOML themselves (ARCHITECTURE.md §3).

use std::fs;
use std::io::ErrorKind;
use std::ops::Range;
use std::path::{Path, PathBuf};

use toml_parser::parser::{Event, EventKind, RecursionGuard, parse_document};
use toml_parser::{ParseError, Source};

/// Shown instead of a secret, whatever its length.
const MASK: &str = "••••••••";

/// What a part of a config file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigToken {
    Comment,
    /// `[imap]`, brackets included.
    Table,
    Key,
    String,
    /// Numbers, booleans, dates.
    Value,
    /// A masked secret.
    Secret,
    /// Not valid TOML.
    Error,
}

/// A colored part of [`ConfigFile::text`]. Positions count UTF-16 code units,
/// as text widgets do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigSpan {
    pub start: u32,
    pub len: u32,
    pub token: ConfigToken,
}

/// A config file as shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFile {
    pub path: PathBuf,
    pub exists: bool,
    /// Why an existing file can't be shown.
    pub read_error: Option<String>,
    /// The content, with secrets masked.
    pub text: String,
    pub spans: Vec<ConfigSpan>,
}

impl ConfigFile {
    pub fn read(path: PathBuf) -> Self {
        let (exists, read_error, raw) = match fs::read_to_string(&path) {
            Ok(raw) => (true, None, raw),
            Err(e) if e.kind() == ErrorKind::NotFound => (false, None, String::new()),
            Err(e) => (true, Some(e.to_string()), String::new()),
        };
        let (text, spans) = display(&raw);
        Self { path, exists, read_error, text, spans }
    }

    /// `profiles/<profile>/accounts/<account>.toml`; `None` if these can't be
    /// names of a profile and an account.
    pub fn account_path(config_dir: &Path, profile: &str, account: &str) -> Option<PathBuf> {
        (crate::is_valid_id(profile) && crate::is_valid_id(account))
            .then(|| config_dir.join("profiles").join(profile).join("accounts").join(format!("{account}.toml")))
    }
}

/// Does this key hold a secret itself? The config has only references to
/// secrets (`password.command`), but people do type passwords there before
/// they read the error message.
fn is_secret(key: &str) -> bool {
    // Quotes, and the colon of `password: x`.
    let key = key.trim_matches(|c: char| !c.is_alphanumeric()).to_ascii_lowercase();
    ["password", "passwd", "passphrase", "secret", "token"].iter().any(|s| key.ends_with(s))
}

fn events(text: &str) -> Vec<(EventKind, Range<usize>)> {
    let mut events = Vec::new();
    let mut receive = |e: Event| events.push((e.kind(), e.span().start()..e.span().end()));
    let mut errors: Option<ParseError> = None;
    let tokens = Source::new(text).lex().into_vec();
    parse_document(&tokens, &mut RecursionGuard::new(&mut receive, 64), &mut errors);
    events
}

/// The values of secret keys, as byte ranges.
fn secrets(text: &str, events: &[(EventKind, Range<usize>)]) -> Vec<Range<usize>> {
    enum State {
        /// Not in a secret value. Was the last key seen a secret one?
        Outside { secret_key: bool },
        /// After `password =`, with the value so far.
        Inside { value: Option<Range<usize>>, depth: u32 },
    }
    let mut found = Vec::new();
    let mut state = State::Outside { secret_key: false };
    for (kind, span) in events {
        state = match (state, kind) {
            (state, EventKind::Whitespace) => state,
            (State::Outside { .. }, EventKind::SimpleKey) => {
                State::Outside { secret_key: is_secret(&text[span.clone()]) }
            }
            (State::Outside { secret_key: true }, EventKind::KeyValSep) => State::Inside { value: None, depth: 0 },
            // `password hunter2`, `password: hunter2`
            (State::Outside { secret_key: true }, EventKind::Error | EventKind::Scalar) => {
                State::Inside { value: Some(span.clone()), depth: 0 }
            }
            (State::Outside { .. }, _) => State::Outside { secret_key: false },
            // `password = { command = "…" }`: judged by the keys in it.
            (State::Inside { value: None, .. }, EventKind::InlineTableOpen) => State::Outside { secret_key: false },
            (
                State::Inside { value, depth: 0 },
                EventKind::Newline | EventKind::Comment | EventKind::ValueSep | EventKind::InlineTableClose,
            ) => {
                found.extend(value);
                State::Outside { secret_key: false }
            }
            (State::Inside { value, depth }, kind) => {
                let start = value.map_or(span.start, |v| v.start);
                let depth = match kind {
                    EventKind::ArrayOpen | EventKind::InlineTableOpen => depth + 1,
                    EventKind::ArrayClose | EventKind::InlineTableClose => depth.saturating_sub(1),
                    _ => depth,
                };
                State::Inside { value: Some(start..span.end), depth }
            }
        };
    }
    if let State::Inside { value: Some(value), .. } = state {
        found.push(value);
    }
    found.retain(|r| !r.is_empty());
    found
}

/// `raw` for display, and its colored parts in order.
fn display(raw: &str) -> (String, Vec<ConfigSpan>) {
    // Text widgets have `\n` only, and would start a new line at the others.
    let raw = raw.replace("\r\n", "\n").replace(['\r', '\u{2028}', '\u{2029}'], "\u{fffd}");
    let events = events(&raw);
    let secrets = secrets(&raw, &events);

    let mut parts: Vec<(Range<usize>, ConfigToken)> = Vec::new();
    let mut table: Option<usize> = None;
    for (kind, span) in &events {
        let token = match kind {
            EventKind::StdTableOpen | EventKind::ArrayTableOpen => {
                table = Some(span.start);
                continue;
            }
            EventKind::StdTableClose | EventKind::ArrayTableClose => {
                if let Some(start) = table.take() {
                    parts.push((start..span.end, ConfigToken::Table));
                }
                continue;
            }
            EventKind::Newline => {
                table = None;
                continue;
            }
            EventKind::SimpleKey if table.is_none() => ConfigToken::Key,
            EventKind::Scalar if raw[span.clone()].starts_with(['"', '\'']) => ConfigToken::String,
            EventKind::Scalar => ConfigToken::Value,
            EventKind::Comment => ConfigToken::Comment,
            EventKind::Error => ConfigToken::Error,
            _ => continue,
        };
        parts.push((span.clone(), token));
    }
    parts.retain(|(p, _)| !p.is_empty() && !secrets.iter().any(|s| p.start < s.end && s.start < p.end));
    parts.extend(secrets.into_iter().map(|s| (s, ConfigToken::Secret)));
    parts.sort_by_key(|(p, _)| p.start);

    let utf16 = |s: &str| s.encode_utf16().count() as u32;
    let mut text = String::with_capacity(raw.len());
    let mut spans = Vec::with_capacity(parts.len());
    let (mut copied, mut position) = (0, 0);
    for (part, token) in parts {
        // Overlaps would be a bug in the parser: skip instead of repeating.
        let Some(before) = raw.get(copied..part.start) else { continue };
        let shown = if token == ConfigToken::Secret { MASK } else { &raw[part.clone()] };
        text.push_str(before);
        text.push_str(shown);
        let start = position + utf16(before);
        let len = utf16(shown);
        spans.push(ConfigSpan { start, len, token });
        position = start + len;
        copied = part.end;
    }
    text.push_str(&raw[copied..]);
    (text, spans)
}

/// Mask the secrets of the config file `raw` in an error message about it:
/// parse errors quote the line and the value.
pub(crate) fn redact(raw: &str, mut message: String) -> String {
    for secret in secrets(raw, &events(raw)) {
        let quoted = &raw[secret];
        let value = quoted.trim_matches(['"', '\'']);
        if value.is_empty() {
            continue;
        }
        // As written, and as Rust prints it.
        let debug = format!("{value:?}");
        for s in [quoted, value, &debug[1..debug.len() - 1]] {
            message = message.replace(s, MASK);
        }
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The colored parts, as `(token, text)`.
    fn parts(raw: &str) -> (String, Vec<(ConfigToken, String)>) {
        let (text, spans) = display(raw);
        let units: Vec<u16> = text.encode_utf16().collect();
        let part = |s: &ConfigSpan| {
            String::from_utf16(&units[s.start as usize..(s.start + s.len) as usize]).expect("whole characters")
        };
        let parts = spans.iter().map(|s| (s.token, part(s))).collect();
        (text, parts)
    }

    #[test]
    fn colors_each_kind_of_token() {
        use ConfigToken::*;
        let raw = "# 🐦 Tern\nname = \"Zoë 🐦\" # me\n[imap]\nport = 993\npassword.command = 'pass x'\n";
        let (text, parts) = parts(raw);
        assert_eq!(text, raw);
        let expected = [
            (Comment, "# 🐦 Tern"),
            (Key, "name"),
            (String, "\"Zoë 🐦\""),
            (Comment, "# me"),
            (Table, "[imap]"),
            (Key, "port"),
            (Value, "993"),
            (Key, "password"),
            (Key, "command"),
            (String, "'pass x'"),
        ];
        assert_eq!(parts, expected.map(|(t, s)| (t, s.to_owned())));
    }

    #[test]
    fn masks_secrets() {
        for raw in [
            "password = \"hunter2\"",
            "password = 'hunter2' # old\nport = 1",
            "\"password\" = \"hunter2\"",
            "client_secret = \"hunter2\"\n",
            "[jmap]\ntoken = \"hunter2\"\n",
            "imap = { user = \"me\", password = \"hunter2\", port = 1 }",
            "password = [\n  \"hunter2\",\n  \"hunter2\",\n]\nport = 1",
            "password = \"\"\"\nhunter2\nhunter2\"\"\"\nport = 1",
            // Not valid TOML, but just as secret.
            "password = hunter2\nport = 1",
            "password = \"hunter2\nport = 1",
            "password = hunter2 hunter2",
            "password hunter2",
            "password: hunter2",
            "password: \"hunter2\"",
        ] {
            let (text, parts) = parts(raw);
            assert!(!text.contains("hunter2"), "{raw:?} is shown as {text:?}");
            assert!(parts.contains(&(ConfigToken::Secret, MASK.to_owned())), "{raw:?}: {parts:?}");
            assert_eq!(text.contains("port = 1"), raw.contains("port = 1"), "{raw:?} is shown as {text:?}");
        }
    }

    #[test]
    fn shows_where_secrets_come_from() {
        for raw in [
            "password.command = \"pass show mail\"",
            "password = { command = \"pass show mail\" }",
            "[imap.password]\nkeyring = \"service=mail\"",
            "token_url = \"https://example.org/token\"",
        ] {
            assert_eq!(display(raw).0, raw);
        }
    }

    #[test]
    fn line_ends_are_the_widgets() {
        assert_eq!(display("a = 1\r\nb = 2\r\n").0, "a = 1\nb = 2\n");
        assert_eq!(display("# a\u{2028}b").0, "# a\u{fffd}b");
    }

    #[test]
    fn redacts_error_messages() {
        let raw = "password = 'hunter\\2'";
        let message = "invalid type: string \"hunter\\\\2\"\n1 | password = 'hunter\\2'".to_owned();
        assert_eq!(redact(raw, message), format!("invalid type: string \"{MASK}\"\n1 | password = {MASK}"));
    }

    #[test]
    fn missing_and_unreadable_files() {
        let t = tempfile::tempdir().expect("temporary directory");
        let missing = ConfigFile::read(t.path().join("tern.toml"));
        assert!(!missing.exists && missing.read_error.is_none() && missing.text.is_empty());
        let directory = ConfigFile::read(t.path().to_owned());
        assert!(directory.exists && directory.read_error.is_some());
        assert_eq!(ConfigFile::account_path(t.path(), "work", "../../x"), None);
    }
}
