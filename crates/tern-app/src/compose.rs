//! Composing: address parsing, reply/forward templates and building the
//! outgoing RFC 5322 message, signed and/or encrypted with PGP/MIME or S/MIME.

use std::collections::HashMap;

use mail_parser::MessageParser;
use tern_autocrypt::canonical;
use tern_core::headers::base_subject;
use tern_core::model::Address;
use tern_pgp::Recipient;
use tern_smtp::mime::{self, Attachment, Headers};

use crate::crypto::Crypto;
use crate::drafts::{HELD_SCHEME, Held};
use crate::format::{self, Signature, signature_block};
use crate::render::Rendered;
use crate::types::{BodyFormat, CryptoMethod, Draft, MessageKey, ReplyMode};

/// Parse a free-form address list ("Ann <a@x>, b@y, \"Doe, J\" <j@z>").
pub fn parse_addresses(input: &str) -> Result<Vec<Address>, String> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(Vec::new());
    }
    // What looks encoded was decoded before, or typed like that. Decoding it
    // (again) could bring back line breaks, for example.
    const BREAK: &str = "=\u{e000}?";
    let header = format!("To: {}\r\n\r\n", input.replace(char::is_control, " ").replace("=?", BREAK));
    let msg = MessageParser::default().parse_headers(header.as_bytes()).ok_or("cannot parse addresses")?;
    let mut list = tern_core::headers::addresses_of(msg.to());
    for a in &mut list {
        a.name = a.name.take().map(|n| n.replace(BREAK, "=?"));
        a.email = a.email.replace(BREAK, "=?");
    }
    if list.is_empty() || list.iter().any(|a| !valid_email(&a.email)) {
        return Err(format!("invalid address in {input:?}"));
    }
    Ok(list)
}

fn valid_email(e: &str) -> bool {
    matches!(e.rsplit_once('@'), Some((l, d)) if !l.is_empty() && (d.contains('.') || d == "localhost"))
        && !e.contains(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | ',' | ';'))
}

fn quote_text(text: &str) -> String {
    text.lines()
        .map(|l| if l.starts_with('>') { format!(">{l}") } else { format!("> {l}") })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_date(ts: i64) -> String {
    crate::time::short_local(ts)
}

/// Body of a new message: room to write, then the signature.
pub fn new_body(format: BodyFormat, sig: Option<&Signature>) -> String {
    assemble(format, sig, None)
}

/// Set what a `mailto:` link (RFC 6068) asks for. Only recipients, subject and
/// text: a link on a web page must not be able to attach files, for example.
/// The text goes above the signature already in the draft.
pub fn apply_mailto(d: &mut Draft, url: &str) {
    let Some(rest) = url.get(..7).filter(|s| s.eq_ignore_ascii_case("mailto:")).map(|_| &url[7..]) else { return };
    let rest = rest.split('#').next().unwrap_or_default();
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let fields = query.split('&').filter_map(|f| f.split_once('='));
    let line = |s: &str| crate::render::percent_decode(s).replace(char::is_control, " ").trim().to_owned();
    fn add(field: &mut String, more: String) {
        if !field.is_empty() && !more.is_empty() {
            field.push_str(", ");
        }
        field.push_str(&more);
    }
    let mut text = String::new();
    add(&mut d.to, line(path));
    for (name, value) in fields {
        match name.to_ascii_lowercase().as_str() {
            "to" => add(&mut d.to, line(value)),
            "cc" => add(&mut d.cc, line(value)),
            "bcc" => add(&mut d.bcc, line(value)),
            "subject" => d.subject = line(value),
            "body" => text = crate::render::percent_decode(value).replace("\r\n", "\n").replace('\0', ""),
            _ => {}
        }
    }
    if !text.is_empty() {
        d.body = format!("{}{}", format::convert(&text, BodyFormat::Plain, d.format), d.body);
    }
}

/// `lead` (space to write) + signature + `tail` (quote or forwarded
/// message, given as plain text and converted to the editor's format).
fn assemble(format: BodyFormat, sig: Option<&Signature>, tail: Option<&str>) -> String {
    let sig = sig.map(|s| signature_block(s, format));
    let tail = tail.map(|t| format::convert(t, BodyFormat::Plain, format));
    match format {
        BodyFormat::Plain | BodyFormat::Markdown => {
            let mut body = String::from("\n\n");
            if let Some(s) = sig {
                body.push_str(&s);
                body.push_str("\n\n");
            }
            if let Some(t) = tail {
                body.push_str(&t);
                body.push('\n');
            }
            body
        }
        BodyFormat::Html => {
            let mut body = String::from("<p><br></p>\n");
            if let Some(s) = sig {
                body.push_str(&s);
                body.push_str("\n<p><br></p>\n");
            }
            if let Some(t) = tail {
                body.push_str(&t);
            }
            body
        }
    }
}

/// A reply/forward template for `original`, in the editor `format`.
pub fn reply_template(
    key: &MessageKey,
    original: &Rendered,
    mode: ReplyMode,
    own_address: &str,
    format: BodyFormat,
    sig: Option<&Signature>,
) -> Draft {
    let base = base_subject(&original.subject);
    let own = own_address.to_ascii_lowercase();
    let not_me = |a: &&String| !a.to_ascii_lowercase().contains(&format!("<{own}>")) && a.to_ascii_lowercase() != own;
    let mut d = Draft { account: key.account.clone(), format, ..Default::default() };
    match mode {
        ReplyMode::Reply | ReplyMode::ReplyAll => {
            d.subject = format!("Re: {base}");
            d.to = original.reply_to.clone();
            if mode == ReplyMode::ReplyAll {
                let mut to: Vec<&String> = original.to_list.iter().filter(not_me).collect();
                let reply_to = original.reply_to.to_ascii_lowercase();
                to.retain(|a| !reply_to.contains(&a.to_ascii_lowercase()));
                if !to.is_empty() {
                    d.to = std::iter::once(&d.to).chain(to).cloned().collect::<Vec<_>>().join(", ");
                }
                d.cc = original.cc_list.iter().filter(not_me).cloned().collect::<Vec<_>>().join(", ");
            }
            let tail =
                format!("On {}, {} wrote:\n{}", format_date(original.date), original.from, quote_text(&original.text));
            d.body = assemble(format, sig, Some(&tail));
            if let Some(mid) = &original.message_id {
                d.in_reply_to = mid.clone();
                let mut refs = original.references.clone();
                refs.push(mid.clone());
                d.references = refs.join(" ");
            }
            d.reply_to_message = Some(key.clone());
        }
        ReplyMode::Forward => {
            d.subject = format!("Fwd: {base}");
            let tail = format!(
                "---------- Forwarded message ----------\nFrom: {}\nDate: {}\nSubject: {}\nTo: {}\n\n{}",
                original.from,
                format_date(original.date),
                original.subject,
                original.to,
                original.text
            );
            d.body = assemble(format, sig, Some(&tail));
            d.forward_message = Some(key.clone());
        }
    }
    d
}

/// Guess a MIME type from a file name.
fn content_type_for(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "txt" | "text" | "log" => "text/plain",
        "html" | "htm" => "text/html",
        "csv" => "text/csv",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "json" => "application/json",
        "xml" => "application/xml",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "eml" => "message/rfc822",
        "ics" => "text/calendar",
        "asc" => "application/pgp-keys",
        _ => "application/octet-stream",
    }
}

/// Identity of the sending account, and its settings for the method the
/// message uses.
pub struct Sender<'a> {
    pub from: Address,
    /// `[pgp] key` or `[smime] key`
    pub key: Option<&'a str>,
    pub encrypt_subject: bool,
    pub autocrypt: Option<Autocrypt>,
}

/// For accounts with `[autocrypt]`.
#[derive(Debug, Default)]
pub struct Autocrypt {
    /// The `Autocrypt` field with the sender's own key, if it has one.
    pub header: Option<String>,
    /// Keys of recipients, by canonical address, for those without one in the
    /// user's keyring.
    pub keys: HashMap<String, Vec<u8>>,
}

/// A message ready for the outbox.
pub struct Built {
    pub raw: Vec<u8>,
    pub from: String,
    /// To + Cc + Bcc.
    pub recipients: Vec<String>,
    /// The subject is only inside the encrypted part.
    pub subject_hidden: bool,
}

/// The attachments of a draft: local files, attachments kept in memory
/// (`held`, see [`HELD_SCHEME`]) and the forwarded message.
pub(crate) fn attachments(draft: &Draft, held: &Held, forwarded: Option<Vec<u8>>) -> Result<Vec<Attachment>, String> {
    let mut attachments = Vec::new();
    for path in &draft.attachments {
        if let Some(rest) = path.strip_prefix(HELD_SCHEME) {
            let (hash, name) = rest.split_once('/').unwrap_or((rest, "attachment"));
            let a = held.get(hash).ok_or_else(|| format!("attachment {name} is no longer available"))?;
            attachments.push(Attachment { filename: name.to_owned(), ..a.clone() });
            continue;
        }
        let data = std::fs::read(path).map_err(|e| format!("cannot read attachment {path}: {e}"))?;
        let filename =
            std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        attachments.push(Attachment { content_type: content_type_for(&filename).into(), filename, data });
    }
    if let Some(raw) = forwarded {
        attachments.push(Attachment {
            filename: format!("{}.eml", sanitize_filename(&draft.subject)),
            content_type: "message/rfc822".into(),
            data: raw,
        });
    }
    Ok(attachments)
}

/// Header fields common to sent messages and drafts.
pub(crate) fn headers(draft: &Draft, from: &Address, to: Vec<Address>, cc: Vec<Address>) -> Headers {
    let domain = from.email.rsplit_once('@').map(|(_, d)| d).unwrap_or("localhost");
    Headers {
        from: from.clone(),
        to,
        cc,
        subject: draft.subject.clone(),
        message_id: format!("{}@{domain}", mime::random_token()),
        in_reply_to: Some(clean_msgid(&draft.in_reply_to)).filter(|s| !s.is_empty()),
        references: draft.references.split_whitespace().map(clean_msgid).filter(|s| !s.is_empty()).collect(),
        date: crate::time::rfc2822_now(),
        extra: Vec::new(),
    }
}

fn signing_key<'a>(draft: &Draft, sender: &Sender<'a>) -> Result<&'a str, String> {
    sender.key.ok_or_else(|| match draft.method {
        CryptoMethod::OpenPgp => "no PGP key configured for signing".into(),
        CryptoMethod::Smime => "no S/MIME certificate configured for signing".into(),
    })
}

/// The key for each of `addresses`: from the user's keyring or WKD, else one
/// learnt through Autocrypt.
async fn recipient_keys(
    addresses: &[String],
    sender: &Sender<'_>,
    gpg: &tern_pgp::Gpg,
) -> Result<Vec<Recipient>, String> {
    let (mut found, mut missing) = (Vec::new(), Vec::new());
    for a in addresses {
        let learnt = || sender.autocrypt.as_ref()?.keys.get(&canonical(a)).cloned();
        match gpg.find_recipient(a).await.map_err(|e| e.to_string())?.map(Recipient::Keyring) {
            Some(r) => found.push(r),
            None => match learnt() {
                Some(key) => found.push(Recipient::Key(key)),
                None => missing.push(a.clone()),
            },
        }
    }
    if missing.is_empty() { Ok(found) } else { Err(tern_pgp::PgpError::MissingKeys(missing.join(", ")).to_string()) }
}

/// `Autocrypt-Gossip` fields for the encrypted part, so that recipients can
/// answer all others encrypted. `addresses` never includes Bcc.
async fn gossip(addresses: &[String], keys: &[Recipient], own: &str, gpg: &tern_pgp::Gpg) -> Vec<u8> {
    let mut lines = String::new();
    let mut seen = vec![canonical(own)];
    for (address, key) in addresses.iter().zip(keys) {
        let addr = canonical(address);
        if seen.contains(&addr) {
            continue;
        }
        let key = match key {
            Recipient::Key(key) => key.clone(),
            Recipient::Keyring(fingerprint) => match gpg.export_minimal(fingerprint, address, false).await {
                Ok(key) => key,
                // They then have to ask for the key, as without Autocrypt.
                Err(e) => {
                    tracing::warn!("no gossip about a recipient: {e}");
                    continue;
                }
            },
        };
        if let Some(value) = (tern_autocrypt::Header { addr: addr.clone(), mutual: false, key }).format() {
            lines.push_str(&format!("Autocrypt-Gossip: {value}\r\n"));
        }
        seen.push(addr);
    }
    // Alone, a recipient learns nothing from it.
    if seen.len() > 2 { lines.into_bytes() } else { Vec::new() }
}

/// Sign a content entity, without encryption.
async fn sign(draft: &Draft, sender: &Sender<'_>, crypto: &Crypto, content: &[u8]) -> Result<Vec<u8>, String> {
    let key = signing_key(draft, sender)?;
    let signed = match draft.method {
        CryptoMethod::OpenPgp => {
            crypto.gpg.sign_detached(content, key).await.map(|sig| mime::signed_entity(content, &sig))
        }
        CryptoMethod::Smime => crypto.smime_sign(content, key).await,
    };
    signed.map_err(|e| e.to_string())
}

pub async fn build(
    draft: &Draft,
    sender: &Sender<'_>,
    crypto: &Crypto,
    held: &Held,
    forwarded: Option<Vec<u8>>,
) -> Result<Built, String> {
    let to = parse_addresses(&draft.to)?;
    let cc = parse_addresses(&draft.cc)?;
    let bcc = parse_addresses(&draft.bcc)?;
    let visible: Vec<String> = to.iter().chain(&cc).map(|a| a.email.clone()).collect();
    let hidden: Vec<String> = bcc.iter().map(|a| a.email.clone()).collect();
    let recipients: Vec<String> = visible.iter().chain(&hidden).cloned().collect();
    if recipients.is_empty() {
        return Err("no recipients".into());
    }
    if draft.encrypt && draft.method == CryptoMethod::Smime && !hidden.is_empty() {
        return Err("S/MIME shows every recipient's certificate to all others, so Bcc recipients would be visible. \
                    Send them a separate message, or use OpenPGP."
            .into());
    }

    let attachments = attachments(draft, held, forwarded)?;
    let content = match draft.format {
        BodyFormat::Plain => mime::body_entity(&draft.body, &attachments),
        // The Markdown source is the text version: it's meant to be readable.
        BodyFormat::Markdown => mime::alternative_body_entity(
            &draft.body,
            &format::outgoing_html_document(&format::markdown_to_html(&draft.body)),
            &attachments,
        ),
        BodyFormat::Html => {
            let fragment = format::clean_html(&draft.body);
            mime::alternative_body_entity(
                &format::html_to_text(&fragment),
                &format::outgoing_html_document(&fragment),
                &attachments,
            )
        }
    };

    let mut headers = headers(draft, &sender.from, to, cc);
    // A reply to an encrypted message repeats its subject, which may have been
    // hidden: never give that away.
    let subject_hidden = draft.encrypt && (sender.encrypt_subject || draft.encryption_required);
    let content = if draft.encrypt {
        let content = if subject_hidden {
            let (outer, inner) = mime::protect_headers(&headers, &content);
            headers = outer;
            inner
        } else {
            content
        };
        if draft.method == CryptoMethod::Smime {
            let signed = if draft.sign { sign(draft, sender, crypto, &content).await? } else { content };
            crypto.smime_encrypt(&signed, &visible, sender.key).await.map_err(|e| e.to_string())?
        } else {
            let gpg = &crypto.gpg;
            let keys = recipient_keys(&visible, sender, gpg).await?;
            let hidden_keys = recipient_keys(&hidden, sender, gpg).await?;
            let content = if sender.autocrypt.is_some() {
                [gossip(&visible, &keys, &sender.from.email, gpg).await, content].concat()
            } else {
                content
            };
            let sign_key = if draft.sign { Some(signing_key(draft, sender)?) } else { None };
            let armored =
                gpg.encrypt(&content, &keys, &hidden_keys, sign_key, sender.key).await.map_err(|e| e.to_string())?;
            mime::encrypted_entity(&armored)
        }
    } else if draft.sign {
        sign(draft, sender, crypto, &content).await?
    } else {
        content
    };

    if let Some(value) = sender.autocrypt.as_ref().and_then(|a| a.header.clone()) {
        headers.extra.push(("Autocrypt".into(), value));
    }
    Ok(Built { raw: mime::message(&headers, &content), from: sender.from.email.clone(), recipients, subject_hidden })
}

/// A Message-ID without brackets, whitespace or line breaks (these end up
/// in headers).
pub(crate) fn clean_msgid(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace() && !c.is_control() && !matches!(c, '<' | '>')).collect()
}

fn sanitize_filename(s: &str) -> String {
    let s: String = s.chars().map(|c| if c.is_alphanumeric() || " -_.".contains(c) { c } else { '_' }).collect();
    let s = s.trim();
    if s.is_empty() { "message".into() } else { s.chars().take(60).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encoded twice, a name could once add header fields to a reply.
    #[test]
    fn names_cannot_inject_headers() {
        let nested = "=3D=3Futf-8=3Fq=3FA=3D0D=3D0ABcc=3A=3D20evil=3D40e=2Eorg=3F=3D";
        let raw = format!("From: =?utf-8?q?{nested}?= <a@b.org>\r\n\r\nhi");
        let msg = tern_core::headers::parse_message(raw.as_bytes()).unwrap();
        let reply_to = crate::render::addr_list(msg.from()).1.join(", ");
        let mut link = Draft::default();
        let encoded = "%3D%3Futf-8%3Fq%3FA%3D0D%3D0ABcc%3A%3D20evil%3D40e.org%3F%3D";
        apply_mailto(&mut link, &format!("mailto:?to={encoded}%20%3Ca%40b.org%3E"));
        for to in [reply_to, link.to] {
            let list = parse_addresses(&to).unwrap();
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].email, "a@b.org");
            let name = list[0].name.as_deref().unwrap();
            // Decoded once, not twice.
            assert!(name.contains("=20evil=40e.org?="), "{name:?} from {to:?}");
            // The recipient sees the same.
            let header = format!("To: {}\r\n\r\n", mime::format_address(&list[0]));
            let got = tern_core::headers::parse_envelope(header.as_bytes(), None);
            assert_eq!(got.to[0].name.as_deref(), Some(name));
        }
        let evil = Address { name: Some("A\r\nBcc: x@y.z".into()), email: "a@b.org\r\nCc: q".into() };
        assert!(!mime::format_address(&evil).contains(['\r', '\n']));
    }

    #[test]
    fn backslash_in_a_name() {
        let msg = tern_core::headers::parse_message(b"From: \"Bob\\\\\" <b@e.org>\r\n\r\nx").unwrap();
        let full = crate::render::addr_list(msg.from()).1.join(", ");
        let list = parse_addresses(&full).unwrap();
        assert_eq!((list[0].name.as_deref(), list[0].email.as_str()), (Some("Bob\\"), "b@e.org"));
    }

    #[test]
    fn addresses() {
        let a = parse_addresses("Ann <ann@example.org>, \"Doe, J\" <j@example.com>, bob@example.net").unwrap();
        assert_eq!(a.len(), 3);
        assert_eq!(a[1].name.as_deref(), Some("Doe, J"));
        assert!(parse_addresses("not an address").is_err());
        assert!(parse_addresses("  ").unwrap().is_empty());
        assert!(parse_addresses("@localhost").is_err());
        assert_eq!(clean_msgid("<a@b>\r\nBcc: x"), "a@bBcc:x");
    }

    #[test]
    fn reply_all_excludes_self() {
        let r = Rendered {
            subject: "Re: Plans".into(),
            from: "Ann <ann@x.org>".into(),
            reply_to: "Ann <ann@x.org>".into(),
            to_list: vec!["\"Me\" <me@x.org>".into(), "\"Bob\" <bob@x.org>".into()],
            cc_list: vec!["carl@x.org".into(), "me@x.org".into()],
            text: "hello\n> older".into(),
            message_id: Some("m1@x".into()),
            references: vec!["m0@x".into()],
            ..Default::default()
        };
        let key = MessageKey { account: "a".into(), id: 1 };
        let d = reply_template(&key, &r, ReplyMode::ReplyAll, "me@x.org", BodyFormat::Plain, None);
        assert_eq!(d.subject, "Re: Plans");
        assert_eq!(d.to, "Ann <ann@x.org>, \"Bob\" <bob@x.org>");
        assert_eq!(d.cc, "carl@x.org");
        assert!(d.body.contains("> hello\n>> older"));
        assert_eq!(d.references, "m0@x m1@x");
        assert_eq!(d.in_reply_to, "m1@x");
    }

    #[test]
    fn reply_in_each_format_with_signature() {
        let r = Rendered {
            subject: "Plans".into(),
            from: "Ann <ann@x.org>".into(),
            reply_to: "Ann <ann@x.org>".into(),
            text: "line *one*\nline two".into(),
            ..Default::default()
        };
        let key = MessageKey { account: "a".into(), id: 1 };
        let sig = Signature { format: BodyFormat::Plain, content: "Seb".into() };
        let p = reply_template(&key, &r, ReplyMode::Reply, "me@x.org", BodyFormat::Plain, Some(&sig));
        assert!(p.body.starts_with("\n\n-- \nSeb\n\nOn "), "{:?}", p.body);
        assert!(p.body.contains("> line *one*\n> line two"));
        let m = reply_template(&key, &r, ReplyMode::Reply, "me@x.org", BodyFormat::Markdown, Some(&sig));
        assert!(m.body.contains("> line \\*one\\*\\\n> line two"), "{:?}", m.body);
        let h = reply_template(&key, &r, ReplyMode::Reply, "me@x.org", BodyFormat::Html, Some(&sig));
        assert!(h.body.contains("tern-signature") && h.body.contains("<blockquote>line *one*<br>"), "{}", h.body);
        assert_eq!(h.format, BodyFormat::Html);
    }

    #[tokio::test]
    async fn builds_markdown_and_html_messages() {
        let gpg = Crypto::from(tern_pgp::Gpg::new("gpg"));
        let sender = Sender {
            from: Address { name: None, email: "me@x.org".into() },
            key: None,
            encrypt_subject: true,
            autocrypt: None,
        };
        let d = Draft {
            to: "a@x.org".into(),
            subject: "Hi".into(),
            body: "**bold** text\n\n-- \nSeb".into(),
            format: BodyFormat::Markdown,
            ..Default::default()
        };
        let b = build(&d, &sender, &gpg, &Held::new(), None).await.unwrap();
        let m = mail_parser::MessageParser::default().parse(&b.raw).unwrap();
        assert!(m.body_text(0).unwrap().contains("**bold** text"));
        assert!(m.body_html(0).unwrap().contains("<strong>bold</strong>"));
        let d = Draft { body: "<p>Hello <b>there</b><script>x()</script></p>".into(), format: BodyFormat::Html, ..d };
        let b = build(&d, &sender, &gpg, &Held::new(), None).await.unwrap();
        let m = mail_parser::MessageParser::default().parse(&b.raw).unwrap();
        let html = m.body_html(0).unwrap();
        assert!(html.contains("<b>there</b>") && !html.contains("script"), "{html}");
        assert!(m.body_text(0).unwrap().contains("Hello"));
    }

    #[tokio::test]
    async fn builds_plain_message() {
        let gpg = Crypto::from(tern_pgp::Gpg::new("gpg"));
        let sender = Sender {
            from: Address { name: Some("Me".into()), email: "me@x.org".into() },
            key: None,
            encrypt_subject: true,
            autocrypt: None,
        };
        let d = Draft {
            to: "a@x.org".into(),
            bcc: "secret@x.org".into(),
            subject: "Hi".into(),
            body: "Body".into(),
            ..Default::default()
        };
        let b = build(&d, &sender, &gpg, &Held::new(), None).await.unwrap();
        assert_eq!(b.recipients, vec!["a@x.org", "secret@x.org"]);
        let s = String::from_utf8(b.raw).unwrap();
        assert!(s.contains("Message-ID: <") && s.contains("@x.org>"));
        assert!(!s.contains("secret"));
    }

    #[test]
    fn mailto_links() {
        let draft = |url: &str| {
            let mut d = Draft { body: "\n\n-- \nMe\n".into(), ..Default::default() };
            apply_mailto(&mut d, url);
            d
        };
        let d = draft(
            "MAILTO:a+b@example.org,c@example.org?to=d@example.org&Subject=50%25%20off%0D%0ABcc:%20x&cc=e@example.org\
             &body=Hi,%0D%0Ayou+me%3D2&attach=/etc/passwd#top",
        );
        assert_eq!(d.to, "a+b@example.org,c@example.org, d@example.org");
        assert_eq!(d.cc, "e@example.org");
        assert_eq!(d.subject, "50% off  Bcc: x");
        assert_eq!(d.body, "Hi,\nyou+me=2\n\n-- \nMe\n");
        assert!(d.bcc.is_empty() && d.attachments.is_empty());
        assert_eq!(draft("mailto:?subject=x").to, "");
        assert_eq!(draft("https://example.org/?to=x"), draft(""));
    }
}
