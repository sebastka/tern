//! Drafts: the autosave files that survive a crash, and the messages in the
//! server's Drafts folder.
//!
//! * **Autosave** (while a composer is open): `<account>/drafts/<id>.json`, or
//!   `<id>.asc` when it must be encrypted (OpenPGP, or S/MIME in binary form). Holds the composer's fields only;
//!   files are referenced by path. Left behind by a crash, it is opened again
//!   at the next start.
//! * **Saved draft**: a normal message in the Drafts folder, with its
//!   attachments and Bcc, that other mail clients can open too. What they don't
//!   need to understand (editor mode, PGP choices) is in `X-Tern-*` fields.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;

use mail_parser::{Message, MessageParser, MimeHeaders, PartType};
use serde::{Deserialize, Serialize};
use tern_core::Address;
use tern_smtp::mime::{self, Attachment};
use tern_smtp::outbox::write_atomic;

use crate::compose;
use crate::crypto::{Crypto, OwnKey};
use crate::format;
use crate::render::{self, Rendered};
use crate::types::{BodyFormat, CryptoMethod, Draft};

/// `Draft::attachments` entries that aren't files but attachments of the
/// message the draft was opened from: `tern-attachment:<hash>/<file name>`.
/// They stay in memory, because they may have been decrypted.
pub const HELD_SCHEME: &str = "tern-attachment:";

/// Attachments behind [`HELD_SCHEME`] entries, by content hash.
pub type Held = HashMap<String, Attachment>;

const STATE_HEADER: &str = "X-Tern-Draft";
/// Set by Thunderbird too: the Message-ID of the forwarded message.
const FORWARDED_HEADER: &str = "X-Forwarded-Message-Id";

/// What an autosave file holds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Autosave {
    pub draft: Draft,
    /// Blob of the message the [`HELD_SCHEME`] attachments come from.
    pub source_blob: Option<String>,
    /// Blob of `draft.draft_message`, to recognize it.
    pub saved_blob: Option<String>,
}

/// A draft left behind by a previous run.
pub enum Leftover {
    Plain(Box<Autosave>),
    /// ASCII-armored [`Autosave`] JSON.
    Encrypted(Vec<u8>),
    /// A complete message the server refused to store.
    Message(Vec<u8>),
}

/// The autosave files of one account.
#[derive(Debug, Clone)]
pub struct Autosaves {
    dir: PathBuf,
}

impl Autosaves {
    pub fn open(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    fn path(&self, id: &str, ext: &str) -> io::Result<PathBuf> {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid draft id"));
        }
        Ok(self.dir.join(format!("{id}.{ext}")))
    }

    fn write(&self, id: &str, ext: &str, data: &[u8]) -> io::Result<()> {
        write_atomic(&self.path(id, ext)?, data)?;
        // Only the newest version: the kind changes with the Encrypt setting.
        for other in ["json", "asc", "eml"].into_iter().filter(|e| *e != ext) {
            remove_if_exists(&self.path(id, other)?)?;
        }
        Ok(())
    }

    /// `data` is [`Autosave`] JSON, armored if `encrypted`.
    pub fn save(&self, id: &str, data: &[u8], encrypted: bool) -> io::Result<()> {
        self.write(id, if encrypted { "asc" } else { "json" }, data)
    }

    pub fn save_message(&self, id: &str, raw: &[u8]) -> io::Result<()> {
        self.write(id, "eml", raw)
    }

    pub fn remove(&self, id: &str) -> io::Result<()> {
        for ext in ["json", "asc", "eml"] {
            remove_if_exists(&self.path(id, ext)?)?;
        }
        Ok(())
    }

    /// Ids of the drafts stored here.
    pub fn list(&self) -> io::Result<Vec<String>> {
        let mut ids: Vec<String> = fs::read_dir(&self.dir)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "json" || e == "asc" || e == "eml"))
            .filter_map(|p| Some(p.file_stem()?.to_str()?.to_owned()))
            .collect();
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    pub fn load(&self, id: &str) -> io::Result<Leftover> {
        for (ext, kind) in [("json", 0), ("asc", 1), ("eml", 2)] {
            let data = match fs::read(self.path(id, ext)?) {
                Ok(d) => d,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            return Ok(match kind {
                0 => Leftover::Plain(Box::new(serde_json::from_slice(&data)?)),
                1 => Leftover::Encrypted(data),
                _ => Leftover::Message(data),
            });
        }
        Err(io::ErrorKind::NotFound.into())
    }
}

fn remove_if_exists(path: &std::path::Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The forwarded message, to attach to a draft.
pub struct Forwarded {
    pub raw: Vec<u8>,
    pub message_id: Option<String>,
}

/// Build the message for the Drafts folder. With `encrypt_to` (the user's own
/// key) the content and the subject are encrypted to them alone; the other
/// header fields aren't.
pub async fn build(
    draft: &Draft,
    from: &Address,
    crypto: &Crypto,
    held: &Held,
    forwarded: Option<Forwarded>,
    encrypt_to: Option<OwnKey<'_>>,
) -> Result<Vec<u8>, String> {
    let mut extra = Vec::new();
    // Half-typed addresses don't fit an address field: kept as text.
    let mut field = |name: &str, text: &str| match compose::parse_addresses(text) {
        Ok(list) => list,
        Err(_) => {
            extra.push((format!("X-Tern-{name}"), mime::encode_header_text(text)));
            Vec::new()
        }
    };
    let (to, cc, bcc) = (field("To", &draft.to), field("Cc", &draft.cc), field("Bcc", &draft.bcc));
    if !bcc.is_empty() {
        extra.push(("Bcc".into(), mime::format_address_list(&bcc)));
    }
    extra.push((STATE_HEADER.into(), State::of(draft).to_header()));
    let (forwarded, forwarded_id) = match forwarded {
        Some(f) => (Some(f.raw), f.message_id),
        None => (None, None),
    };
    if let Some(id) = forwarded_id.map(|id| compose::clean_msgid(&id)).filter(|id| !id.is_empty()) {
        extra.push((FORWARDED_HEADER.into(), format!("<{id}>")));
    }

    let attachments = compose::attachments(draft, held, forwarded)?;
    let content = match draft.format {
        BodyFormat::Plain => mime::draft_body_entity(&draft.body, None, &attachments),
        // The source is what gets edited again; the HTML is for other clients.
        BodyFormat::Markdown => mime::draft_body_entity(
            &draft.body,
            Some(&format::outgoing_html_document(&format::markdown_to_html(&draft.body))),
            &attachments,
        ),
        BodyFormat::Html => {
            let fragment = format::clean_html(&draft.body);
            mime::draft_body_entity(
                &format::html_to_text(&fragment),
                Some(&format::outgoing_html_document(&fragment)),
                &attachments,
            )
        }
    };
    let mut headers = compose::headers(draft, from, to, cc);
    let content = match encrypt_to {
        Some(key) => {
            let (outer, content) = mime::protect_headers(&headers, &content);
            headers = outer;
            crypto.entity_to_self(&content, key).await.map_err(|e| e.to_string())?
        }
        None => content,
    };
    headers.extra = extra;
    Ok(mime::message(&headers, &content))
}

/// Composer settings of a draft without a standard header field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct State {
    format: BodyFormat,
    method: CryptoMethod,
    sign: bool,
    encrypt: bool,
    encryption_required: bool,
}

/// The settings line kept with an outgoing message, so that it can become a
/// draft again.
pub fn state_of(draft: &Draft) -> String {
    State::of(draft).to_header()
}

/// A message that was rejected when sending, as a draft again: with the Bcc
/// recipients (only the envelope has them) and the composer's settings.
pub fn from_rejected(raw: &[u8], recipients: &[String], state: &str) -> Vec<u8> {
    let visible: Vec<String> = MessageParser::default()
        .parse_headers(raw)
        .map(|m| [m.to(), m.cc()].into_iter().flat_map(tern_core::headers::addresses_of).map(|a| a.email).collect())
        .unwrap_or_default();
    let bcc: Vec<&str> = recipients.iter().filter(|r| !visible.contains(r)).map(String::as_str).collect();
    let mut out = format!("{STATE_HEADER}: {state}\r\n");
    if !bcc.is_empty() {
        out.push_str(&format!("Bcc: {}\r\n", bcc.join(",\r\n ")));
    }
    let mut out = out.into_bytes();
    out.extend_from_slice(raw);
    out
}

impl State {
    fn of(d: &Draft) -> Self {
        Self {
            format: d.format,
            method: d.method,
            sign: d.sign,
            encrypt: d.encrypt,
            encryption_required: d.encryption_required,
        }
    }

    fn to_header(self) -> String {
        let format = match self.format {
            BodyFormat::Plain => "plain",
            BodyFormat::Markdown => "markdown",
            BodyFormat::Html => "html",
        };
        let mut s = format!("format={format}");
        for (name, on) in [
            ("smime", self.method == CryptoMethod::Smime),
            ("sign", self.sign),
            ("encrypt", self.encrypt),
            ("encryption-required", self.encryption_required),
        ] {
            if on {
                s.push_str("; ");
                s.push_str(name);
            }
        }
        s
    }

    fn parse(header: &str) -> Self {
        let mut s = Self {
            format: BodyFormat::Plain,
            method: CryptoMethod::OpenPgp,
            sign: false,
            encrypt: false,
            encryption_required: false,
        };
        for item in header.split(';').map(str::trim) {
            match item {
                "format=markdown" => s.format = BodyFormat::Markdown,
                "format=html" => s.format = BodyFormat::Html,
                "smime" => s.method = CryptoMethod::Smime,
                "sign" => s.sign = true,
                "encrypt" => s.encrypt = true,
                "encryption-required" => s.encryption_required = true,
                _ => {}
            }
        }
        s
    }
}

/// A draft read back from a message.
pub struct Opened {
    /// Without account, id and message keys: the caller knows those.
    pub draft: Draft,
    pub held: Held,
    /// Message-ID of the forwarded message, if known.
    pub forwarded_id: Option<String>,
    /// Written by Tern: `sign` and `encrypt` are the user's choices.
    pub by_tern: bool,
    pub was_encrypted: bool,
}

/// A header field's text, with encoded words decoded.
fn header_text(msg: &Message<'_>, name: &str) -> Option<String> {
    let raw = msg.header_raw(name)?.trim();
    let line = format!("Subject: {raw}\r\n\r\n");
    Some(MessageParser::default().parse_headers(line.as_bytes())?.subject().unwrap_or_default().to_owned())
}

/// Open a message from the Drafts folder in the composer, whichever client
/// wrote it.
pub async fn open(raw: &[u8], crypto: &Crypto) -> Result<Opened, String> {
    let parser = MessageParser::default();
    let outer = parser.parse(raw).ok_or("the message cannot be read")?;
    let mut r = Rendered::default();
    let Some(content) = render::unwrap_crypto(raw, crypto, &mut r).await else { return Err(r.text) };
    let inner = parser.parse(&content).ok_or("the message cannot be read")?;

    let state = header_text(&outer, STATE_HEADER).map(|h| State::parse(&h));
    let html = inner.html_body.iter().filter_map(|&i| inner.parts.get(i as usize)).find_map(|p| match &p.body {
        PartType::Html(h) => Some(h.as_ref()),
        _ => None,
    });
    let format = match state {
        Some(s) => s.format,
        None if html.is_some() => BodyFormat::Html,
        None => BodyFormat::Plain,
    };
    let body = match (format, html) {
        (BodyFormat::Html, Some(html)) => format::clean_html(html),
        _ => render::body_text(&inner).replace("\r\n", "\n"),
    };

    let mut held = Held::new();
    let mut attachments = Vec::new();
    for (n, part) in inner.attachments().enumerate() {
        let filename = part.attachment_name().map(str::to_owned).unwrap_or_else(|| format!("attachment-{}", n + 1));
        let content_type = part
            .content_type()
            .map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("octet-stream")).to_ascii_lowercase())
            .filter(|t| t.bytes().all(|b| b.is_ascii_alphanumeric() || b"/.+-_".contains(&b)))
            .unwrap_or_else(|| "application/octet-stream".into());
        let content_type = match part.content_type().and_then(|c| c.attribute("charset")) {
            Some(cs) if cs.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b)) => {
                format!("{content_type}; charset={cs}")
            }
            _ => content_type,
        };
        let data = render::attachment_bytes(&inner, part);
        let hash = tern_core::blobs::hash(&data);
        attachments.push(format!("{HELD_SCHEME}{hash}/{filename}"));
        held.insert(hash, Attachment { filename, content_type, data });
    }

    let field = |name: &str, list: Option<&mail_parser::Address<'_>>| {
        header_text(&outer, &format!("X-Tern-{name}")).unwrap_or_else(|| render::addr_list(list).1.join(", "))
    };
    let references: Vec<String> = match outer.references() {
        mail_parser::HeaderValue::Text(t) => vec![t.to_string()],
        mail_parser::HeaderValue::TextList(l) => l.iter().map(|s| s.to_string()).collect(),
        _ => Vec::new(),
    };
    let forwarded_id = outer.header_raw(FORWARDED_HEADER).map(compose::clean_msgid).filter(|s| !s.is_empty());
    let draft = Draft {
        to: field("To", outer.to()),
        cc: field("Cc", outer.cc()),
        bcc: field("Bcc", outer.bcc()),
        subject: render::protected_subject(&inner, &r).or(outer.subject()).unwrap_or_default().to_owned(),
        body,
        format,
        in_reply_to: outer.in_reply_to().as_text().unwrap_or_default().to_owned(),
        references: references.join(" "),
        attachments,
        method: state.map_or(r.method.unwrap_or_default(), |s| s.method),
        sign: state.is_some_and(|s| s.sign),
        encrypt: state.map_or(r.encrypted, |s| s.encrypt),
        encryption_required: state.is_some_and(|s| s.encryption_required),
        ..Default::default()
    };
    Ok(Opened { draft, held, forwarded_id, by_tern: state.is_some(), was_encrypted: r.encrypted })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> Address {
        Address { name: Some("Me".into()), email: "me@x.org".into() }
    }

    async fn reopen(d: &Draft, held: &Held, forwarded: Option<Forwarded>) -> (Vec<u8>, Opened) {
        let gpg = Crypto::from(tern_pgp::Gpg::new("gpg"));
        let raw = build(d, &me(), &gpg, held, forwarded, None).await.unwrap();
        assert!(raw.is_ascii());
        let opened = open(&raw, &gpg).await.unwrap();
        (raw, opened)
    }

    #[tokio::test]
    async fn fields_survive_saving() {
        for (format, body) in [
            (BodyFormat::Plain, "Grüße  \n\n> quoted\n>> deeper\nFrom here \n.dot\n\n-- \nSeb\n\n"),
            (BodyFormat::Markdown, "**bold**  \n\n    code\n\n-- \nSeb\n"),
            (BodyFormat::Plain, ""),
        ] {
            let d = Draft {
                to: "\"Doe, J\" <j@example.com>, bob@example.net".into(),
                cc: "Ann <ann@exam".into(), // half-typed
                bcc: "secret@example.org".into(),
                subject: "Überraschung für alle".into(),
                body: body.into(),
                format,
                in_reply_to: "p@x".into(),
                references: "r@x p@x".into(),
                sign: true,
                encryption_required: true,
                method: CryptoMethod::Smime,
                ..Default::default()
            };
            let (_, o) = reopen(&d, &Held::new(), None).await;
            assert_eq!(o.draft, d);
            assert!(o.by_tern && !o.was_encrypted && o.held.is_empty());
        }
    }

    #[tokio::test]
    async fn half_typed_non_ascii_recipient() {
        let d = Draft { to: format!("Jörg Müller, {}", "ä".repeat(80)), ..Default::default() };
        let (_, o) = reopen(&d, &Held::new(), None).await;
        assert_eq!(o.draft.to, d.to);
    }

    #[tokio::test]
    async fn html_draft() {
        let d = Draft {
            body: "<p>Hello <b>there</b><script>x()</script></p>".into(),
            format: BodyFormat::Html,
            ..Default::default()
        };
        let (_, o) = reopen(&d, &Held::new(), None).await;
        assert_eq!(o.draft.format, BodyFormat::Html);
        assert!(o.draft.body.contains("<b>there</b>") && !o.draft.body.contains("script"), "{}", o.draft.body);
        // Saving it again doesn't pile up document wrappers.
        let (_, again) = reopen(&o.draft, &Held::new(), None).await;
        assert_eq!(again.draft.body.trim(), o.draft.body.trim());
    }

    #[tokio::test]
    async fn attachments_and_forwarded_message() {
        let t = tempfile::tempdir().unwrap();
        let file = t.path().join("räksmörgås.bin");
        std::fs::write(&file, [0u8, 1, 2, 255]).unwrap();
        let original = b"From: a@x.org\r\nSubject: orig\r\nMessage-ID: <orig@x>\r\n\r\nbody\r\n".to_vec();
        let d = Draft {
            subject: "Fwd: orig".into(),
            body: "see below".into(),
            attachments: vec![file.to_str().unwrap().into()],
            ..Default::default()
        };
        let forwarded = Forwarded { raw: original.clone(), message_id: Some("orig@x".into()) };
        let (_, o) = reopen(&d, &Held::new(), Some(forwarded)).await;
        assert_eq!(o.forwarded_id.as_deref(), Some("orig@x"));
        assert_eq!(o.draft.attachments.len(), 2);
        assert!(o.draft.attachments[0].ends_with("/räksmörgås.bin"));

        // Saved a second time from memory: the same files again.
        std::fs::remove_file(&file).unwrap();
        let (_, again) = reopen(&o.draft, &o.held, None).await;
        assert_eq!(again.draft.attachments, o.draft.attachments);
        let list = compose::attachments(&again.draft, &again.held, None).unwrap();
        assert_eq!(list[0].data, [0u8, 1, 2, 255]);
        assert_eq!(list[1].data, original);
        assert_eq!(list[1].content_type, "message/rfc822");
        // Without the memory copy it's an error, not a silent omission.
        assert!(compose::attachments(&again.draft, &Held::new(), None).is_err());
    }

    #[tokio::test]
    async fn draft_from_another_client() {
        let raw = b"From: me@x.org\r\nTo: Ann <ann@x.org>\r\nBcc: b@x.org\r\nSubject: Hi\r\n\
Content-Type: text/plain; format=flowed\r\n\r\none \r\ntwo\r\n";
        let o = open(raw, &tern_pgp::Gpg::new("gpg").into()).await.unwrap();
        assert!(!o.by_tern);
        assert_eq!(o.draft.format, BodyFormat::Plain);
        assert_eq!(o.draft.to, "\"Ann\" <ann@x.org>");
        assert_eq!(o.draft.bcc, "b@x.org");
        assert_eq!(o.draft.body.trim_end(), "one two");
        // A message can't name files on this machine.
        assert!(o.draft.attachments.is_empty());
    }

    #[tokio::test]
    async fn attachments_keep_their_exact_bytes() {
        // Thunderbird attaches messages unencoded.
        let raw = b"From: me@x.org\r\nBcc: secret@x.org\r\nSubject: Fwd\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nhi\r\n\
--b\r\nContent-Type: message/rfc822\r\nContent-Disposition: attachment; filename=o.eml\r\n\r\n\
From: a@x.org\r\nSubject: orig\r\n\r\nbody\r\n--b--\r\n";
        let o = open(raw, &tern_pgp::Gpg::new("gpg").into()).await.unwrap();
        let att = o.held.values().next().unwrap();
        assert_eq!(String::from_utf8_lossy(&att.data).trim_end(), "From: a@x.org\r\nSubject: orig\r\n\r\nbody");

        // Text that isn't UTF-8, saved over and over.
        let t = tempfile::tempdir().unwrap();
        let latin1 = b"caf\xe9;na\xefve\nx\r\ny\n".to_vec();
        std::fs::write(t.path().join("a.csv"), &latin1).unwrap();
        let file = t.path().join("a.csv").to_str().unwrap().to_owned();
        let d = Draft { attachments: vec![file], ..Default::default() };
        let (_, o) = reopen(&d, &Held::new(), None).await;
        let (_, o) = reopen(&o.draft, &o.held, None).await;
        assert_eq!(o.held.values().next().unwrap().data, latin1);

        let raw = b"From: me@x.org\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n\
--b\r\nContent-Type: text/plain\r\n\r\nhi\r\n--b\r\nContent-Type: text/plain; charset=iso-8859-1\r\n\
Content-Transfer-Encoding: quoted-printable\r\nContent-Disposition: attachment; filename=a.txt\r\n\r\n\
caf=E9\r\n--b--\r\n";
        let o = open(raw, &tern_pgp::Gpg::new("gpg").into()).await.unwrap();
        let att = o.held.values().next().unwrap();
        assert_eq!(
            (att.data.as_slice(), att.content_type.as_str()),
            (&b"caf\xe9"[..], "text/plain; charset=iso-8859-1")
        );
    }

    #[test]
    fn autosave_files() {
        let t = tempfile::tempdir().unwrap();
        let s = Autosaves::open(t.path().join("drafts")).unwrap();
        let a = Autosave {
            draft: Draft { id: "abc1".into(), body: "text".into(), ..Default::default() },
            ..Default::default()
        };
        s.save("abc1", &serde_json::to_vec(&a).unwrap(), false).unwrap();
        assert_eq!(s.list().unwrap(), ["abc1"]);
        assert!(matches!(s.load("abc1").unwrap(), Leftover::Plain(l) if *l == a));
        // Switching to encryption leaves no plain copy behind.
        s.save("abc1", b"armored", true).unwrap();
        assert!(matches!(s.load("abc1").unwrap(), Leftover::Encrypted(d) if d == b"armored"));
        assert_eq!(std::fs::read_dir(t.path().join("drafts")).unwrap().count(), 1);
        s.remove("abc1").unwrap();
        s.remove("abc1").unwrap();
        assert!(s.list().unwrap().is_empty());
        assert!(s.save("../x", b"", false).is_err());
    }
}
