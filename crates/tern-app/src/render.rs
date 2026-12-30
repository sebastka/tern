//! The shared rendering policy (ARCHITECTURE.md §4, §10): what a frontend
//! shows for a message. Frontends display the documents produced here through
//! the `tern-msg:` scheme and only *enforce* the policy (no JS, remote content
//! blocked unless allowed, links opened externally).
//!
//! Decrypted content only lives in memory (§11).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use mail_parser::{AddressList, ContentType, HeaderValue, Message, MessagePart, PartKind, PartRole};
use regex::Regex;
use tern_core::headers::{parse_message, visible};
use tern_pgp::smime::{CertSignature, CmsKind, cms_kind};
use tern_pgp::{Gpg, PgpError, Signature, Trust};

use crate::crypto::Crypto;
use crate::types::{AttachmentInfo, CryptoMethod, Person, SignatureState};

/// Everything produced from one message, cached by the app for the scheme
/// handler, attachment saving and reply quoting.
#[derive(Debug, Clone, Default)]
pub struct Rendered {
    pub subject: String,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub date: i64,
    pub from_address: String,
    /// First sender, and the recipients, as name + address.
    pub sender: Person,
    pub to_people: Vec<Person>,
    pub cc_people: Vec<Person>,
    /// Drafts, and copies that some programs keep of what they sent.
    pub bcc_people: Vec<Person>,
    /// Sanitized HTML document, if the message has an HTML part.
    pub html_doc: Option<String>,
    /// Plain text rendered as an HTML document.
    pub text_doc: String,
    pub text: String,
    pub has_remote_content: bool,
    /// Remote content was allowed when rendering (it's in the CSP).
    pub remote_allowed: bool,
    pub attachments: Vec<(AttachmentInfo, Vec<u8>)>,
    /// Content-ID (without brackets) → (content type, bytes).
    pub cids: HashMap<String, (String, Vec<u8>)>,
    pub encrypted: bool,
    /// How it is encrypted, else how it is signed.
    pub method: Option<CryptoMethod>,
    /// Encrypted in a way that doesn't reveal changes (S/MIME with CBC).
    pub malleable: bool,
    pub decryption_failed: bool,
    /// It failed because the secret key couldn't be used; it may work later.
    pub key_refused: bool,
    /// `subject` comes from the encrypted part.
    pub subject_decrypted: bool,
    pub signature: SignatureState,
    pub signature_text: String,
    /// All header fields of the outer message, in order: (name, value).
    pub headers: Vec<(String, String)>,
    // Reply support.
    pub message_id: Option<String>,
    pub references: Vec<String>,
    pub reply_to: String,
    pub to_list: Vec<String>,
    pub cc_list: Vec<String>,
    /// Keys of other recipients from the encrypted part (Autocrypt).
    pub gossip: Vec<tern_autocrypt::Header>,
    /// See `MessageView::setup`; only the app knows the account.
    pub setup: Option<crate::types::SetupInfo>,
}

pub struct RenderOptions<'a> {
    pub crypto: &'a Crypto,
    pub allow_remote: bool,
    /// `tern-msg:/<account>/<id>` — prefix for cid: rewriting.
    pub url_base: String,
}

fn ct_param<'a>(part: MessagePart<'a>, name: &str) -> Option<&'a str> {
    part.content_type()?.attribute(name)
}

/// `type/subtype`, in lowercase.
pub(crate) fn mime_type(c: ContentType<'_>) -> String {
    format!("{}/{}", c.ctype(), c.subtype().unwrap_or("octet-stream")).to_ascii_lowercase()
}

/// Split the raw body of a multipart entity into its raw parts (RFC 2046):
/// each part excludes the CRLF that precedes the next delimiter.
pub fn split_multipart(body: &[u8], boundary: &str) -> Vec<Vec<u8>> {
    let delim = format!("--{boundary}");
    let d = delim.as_bytes();
    let mut starts = Vec::new(); // (line start, line end incl. CRLF)
    let mut pos = 0;
    while pos < body.len() {
        let line_end = body[pos..].iter().position(|&b| b == b'\n').map(|i| pos + i + 1).unwrap_or(body.len());
        let line = &body[pos..line_end];
        if line.starts_with(d) {
            let rest = &line[d.len()..];
            let rest = rest.strip_suffix(b"\n").unwrap_or(rest);
            let rest = rest.strip_suffix(b"\r").unwrap_or(rest);
            let closing = rest.starts_with(b"--");
            if rest.iter().all(|b| *b == b' ' || *b == b'\t') || closing {
                starts.push((pos, line_end, closing));
                if closing {
                    break;
                }
            }
        }
        pos = line_end;
    }
    let mut parts = Vec::new();
    for w in starts.windows(2) {
        let (_, content_start, closing) = w[0];
        if closing {
            break;
        }
        let mut end = w[1].0;
        // Strip the line break belonging to the next delimiter.
        if end > content_start && body[end - 1] == b'\n' {
            end -= 1;
            if end > content_start && body[end - 1] == b'\r' {
                end -= 1;
            }
        }
        parts.push(body[content_start..end.max(content_start)].to_vec());
    }
    parts
}

/// Bare LF → CRLF (signatures are over canonical text).
fn canonical_crlf(data: &[u8]) -> Cow<'_, [u8]> {
    if !data.iter().enumerate().any(|(i, &b)| b == b'\n' && (i == 0 || data[i - 1] != b'\r')) {
        return Cow::Borrowed(data);
    }
    let mut out = Vec::with_capacity(data.len() + data.len() / 40);
    let mut prev = 0u8;
    for &b in data {
        if b == b'\n' && prev != b'\r' {
            out.push(b'\r');
        }
        out.push(b);
        prev = b;
    }
    Cow::Owned(out)
}

fn signature_state(sig: &Signature) -> (SignatureState, String) {
    match sig {
        Signature::Good { user_id, trust, fingerprint } => match trust {
            Trust::Full | Trust::Ultimate => (SignatureState::Good, format!("Good signature from {user_id}")),
            _ => (
                SignatureState::Warning,
                format!("Good signature from {user_id}, but the key {fingerprint} is not certified as trusted"),
            ),
        },
        Signature::Problem { user_id, reason, .. } => {
            (SignatureState::Warning, format!("Signature from {user_id}: {reason}"))
        }
        Signature::Peer { fingerprint } => (
            SignatureState::Warning,
            format!(
                "Signed with the key that this address sends along with its mail (Autocrypt). \
                 Nobody has checked whose key it is: {fingerprint}"
            ),
        ),
        Signature::Bad { user_id, .. } => (SignatureState::Bad, format!("BAD signature claiming to be from {user_id}")),
        Signature::UnknownKey { key_id } => (SignatureState::Unknown, format!("Signed with unknown key {key_id}")),
        Signature::Error(e) => (SignatureState::Unknown, format!("Cannot check signature: {e}")),
    }
}

/// Like [`signature_state`]: somebody the user trusts may still write under
/// another address, so a good signature must be by a key of `sender`.
async fn pgp_signature_state(sig: &Signature, sender: &str, gpg: &Gpg) -> (SignatureState, String) {
    let (state, text) = signature_state(sig);
    if let Signature::Good { user_id, fingerprint, .. } = sig
        && state == SignatureState::Good
        && !tern_pgp::user_id_is(user_id, sender)
        && !gpg.key_is_for(fingerprint, sender).await.unwrap_or(false)
    {
        return (SignatureState::Warning, format!("{text}, but this key is not for the sender {sender}"));
    }
    (state, text)
}

/// Like [`signature_state`]. A certificate is trusted because of who issued
/// it, not because the user knows its owner: so it must be for `sender`.
fn cert_signature_state(sig: &CertSignature, sender: &str) -> (SignatureState, String) {
    let Signature::Good { user_id, .. } = &sig.signature else { return signature_state(&sig.signature) };
    let text = format!("Good signature from {user_id}");
    if let Some(reason) = &sig.untrusted {
        (SignatureState::Warning, format!("{text}, but {reason}"))
    } else if sig.emails.iter().any(|e| e.eq_ignore_ascii_case(sender)) {
        (SignatureState::Good, format!("{text} <{}>", sender.to_ascii_lowercase()))
    } else {
        let whose = if sig.emails.is_empty() { "no email address".into() } else { sig.emails.join(", ") };
        (SignatureState::Warning, format!("{text}, but the certificate is for {whose}, not for the sender {sender}"))
    }
}

/// The CMS object if `part` is an S/MIME message (RFC 8551 §3.2). Some
/// programs send it as octet-stream, with only the file name to tell.
fn cms_part(part: MessagePart<'_>) -> Option<(Cow<'_, [u8]>, CmsKind)> {
    let named = || part.attachment_name().is_some_and(|n| n.to_ascii_lowercase().ends_with(".p7m"));
    let smime = part.is_content_type("application", "pkcs7-mime")
        || part.is_content_type("application", "x-pkcs7-mime")
        || (part.is_content_type("application", "octet-stream") && named());
    let certs_only = ct_param(part, "smime-type").is_some_and(|t| t.eq_ignore_ascii_case("certs-only"));
    if !smime || certs_only {
        return None;
    }
    let data = part.decoded();
    cms_kind(&data).map(|kind| (data, kind))
}

/// Addresses as name + address (entries without an address are skipped).
fn people(a: Option<AddressList<'_>>) -> Vec<Person> {
    a.map(|a| {
        a.mailboxes()
            .filter_map(|x| Some(Person { name: visible(x.name().unwrap_or_default()), email: visible(x.address()?) }))
            .collect()
    })
    .unwrap_or_default()
}

pub(crate) fn addr_list(a: Option<AddressList<'_>>) -> (String, Vec<String>) {
    let Some(a) = a else { return (String::new(), Vec::new()) };
    let items: Vec<(String, String)> = a
        .mailboxes()
        .filter_map(|x| {
            let email = visible(x.address()?);
            let name = x.name().map(visible).unwrap_or_default();
            Some((name, email))
        })
        .collect();
    let display = items
        .iter()
        .map(|(n, e)| if n.is_empty() { e.clone() } else { format!("{n} <{e}>") })
        .collect::<Vec<_>>()
        .join(", ");
    let full =
        items
            .iter()
            .map(|(n, e)| {
                if n.is_empty() { e.clone() } else { format!("\"{}\" <{e}>", n.replace('"', "").replace('\\', "\\\\")) }
            })
            .collect();
    (display, full)
}

/// The HTML version of a text, if it has a file name: by RFC 8621 that makes it
/// an attachment, but it is what the sender wants to be seen.
fn named_html<'a>(msg: &'a Message<'_>) -> Option<MessagePart<'a>> {
    let html = |p: &MessagePart<'_>| matches!(p.kind(), PartKind::Html);
    if msg.html_body().any(|p| html(&p)) {
        return None;
    }
    msg.attachments().find(|p| {
        html(p)
            && !p.content_disposition().is_some_and(|d| d.is_attachment())
            && p.parent().is_some_and(|m| m.is_content_type("multipart", "alternative"))
    })
}

/// The parts of the HTML body, in order. Some may be plain text.
pub(crate) fn html_parts<'a>(msg: &'a Message<'_>) -> impl Iterator<Item = MessagePart<'a>> {
    let named = named_html(msg);
    let parent = |p: MessagePart<'_>| p.parent().map(|m| m.id());
    // In place of the plain version.
    msg.html_body().map(move |p| named.filter(|n| parent(*n) == parent(p)).unwrap_or(p))
}

/// Everything in a message that isn't shown as its text: attachments, and also
/// pictures between the texts, which only some programs show in place. Parts
/// that no rule covers are included, so nothing in a message goes unnoticed.
pub(crate) fn attachments<'a>(msg: &'a Message<'_>) -> impl Iterator<Item = MessagePart<'a>> {
    let named = named_html(msg).map(|p| p.id());
    let role = |p: &MessagePart<'_>| matches!(p.role(), PartRole::Attachment | PartRole::MediaBody | PartRole::Dropped);
    msg.root().parts().filter(role).filter(move |p| Some(p.id()) != named)
}

/// Header fields shown at most; hostile mail can have any number.
const MAX_HEADERS: usize = 500;
/// Longer header values are cut (DKIM signatures are about 1 KiB).
const MAX_HEADER_CHARS: usize = 8192;

/// The header fields of `msg` for the extended header view. Values are
/// shown as written (unfolded), so Message-IDs, Received and dates stay
/// exact; only values with RFC 2047 encoded words use the decoded form.
pub fn header_fields(msg: &Message<'_>) -> Vec<(String, String)> {
    msg.headers()
        .iter()
        .take(MAX_HEADERS)
        .map(|h| {
            let written = String::from_utf8_lossy(h.raw_value()).replace(['\r', '\n'], "");
            let decoded = match h.value() {
                _ if !written.contains("=?") => None,
                HeaderValue::Text(t) => Some(t.to_owned()),
                HeaderValue::TextList(l) => Some(l.iter().collect::<Vec<_>>().join(", ")),
                HeaderValue::Address(a) => Some(addr_list(Some(a)).0),
                _ => None,
            };
            let mut value = decoded.unwrap_or(written).trim().to_owned();
            if let Some((cut, _)) = value.char_indices().nth(MAX_HEADER_CHARS) {
                value.truncate(cut);
                value.push('…');
            }
            (h.name().as_str().to_owned(), value)
        })
        .collect()
}

/// The MIME content inside a message's PGP/MIME or S/MIME layers (encrypted,
/// signed, signed-inside-encrypted); the message itself if there are none.
/// What was found goes into `r`, whose `from_address` S/MIME signatures are
/// compared with. `None` if decryption failed: `r.text` says why.
pub(crate) async fn unwrap_crypto(raw: &[u8], crypto: &Crypto, r: &mut Rendered) -> Option<Vec<u8>> {
    let mut content: Vec<u8> = raw.to_vec();
    for _ in 0..4 {
        let Some(msg) = parse_message(&content) else { break };
        let root = msg.root_part();
        if let Some((cms, kind)) = cms_part(root) {
            if kind == CmsKind::Signed {
                r.method.get_or_insert(CryptoMethod::Smime);
                match crypto.gpgsm.verify_opaque(&cms).await {
                    Ok((inner, sig)) => {
                        (r.signature, r.signature_text) = cert_signature_state(&sig, &r.from_address);
                        if inner.is_empty() {
                            break;
                        }
                        content = inner;
                        continue;
                    }
                    Err(e) => (r.signature, r.signature_text) = (SignatureState::Unknown, e.to_string()),
                }
                break;
            }
            (r.encrypted, r.method) = (true, Some(CryptoMethod::Smime));
            r.malleable |= kind == CmsKind::Enveloped;
            match crypto.gpgsm.decrypt(&cms).await {
                Ok(plain) => {
                    // A signature around the encrypted part may be from
                    // somebody who changed it. Only one inside counts.
                    (r.signature, r.signature_text) = Default::default();
                    content = plain;
                    continue;
                }
                Err(e) => {
                    r.decryption_failed = true;
                    // gpgsm doesn't say why.
                    r.key_refused = true;
                    r.text = format!("This message is encrypted and could not be decrypted.\n\n{e}");
                    return None;
                }
            }
        }
        if !root.is_multipart() {
            break;
        }
        let second = || root.children().nth(1).map(|p| p.decoded().into_owned());
        if root.is_content_type("multipart", "encrypted") {
            (r.encrypted, r.method) = (true, Some(CryptoMethod::OpenPgp));
            match second() {
                Some(ct) => match crypto.gpg.decrypt(&ct).await {
                    Ok(d) => {
                        // As above: only a signature inside counts.
                        (r.signature, r.signature_text) = match &d.signature {
                            Some(sig) => pgp_signature_state(sig, &r.from_address, &crypto.gpg).await,
                            None => Default::default(),
                        };
                        content = d.plaintext;
                        continue;
                    }
                    Err(e) => {
                        r.decryption_failed = true;
                        r.key_refused = matches!(e, PgpError::KeyRefused(_) | PgpError::Spawn(..));
                        r.text = format!("This message is encrypted and could not be decrypted.\n\n{e}");
                        return None;
                    }
                },
                None => break,
            }
        } else if root.is_content_type("multipart", "signed")
            && let Some(method) = ct_param(root, "protocol").and_then(|p| match p.to_ascii_lowercase().as_str() {
                "application/pgp-signature" => Some(CryptoMethod::OpenPgp),
                "application/pkcs7-signature" | "application/x-pkcs7-signature" => Some(CryptoMethod::Smime),
                _ => None,
            })
        {
            let Some(boundary) = ct_param(root, "boundary") else { break };
            let raw_parts = split_multipart(root.raw_body(), boundary);
            match (raw_parts.first(), second()) {
                (Some(signed), Some(sig)) => {
                    let signed = canonical_crlf(signed).into_owned();
                    r.method.get_or_insert(method);
                    let state = match method {
                        CryptoMethod::OpenPgp => match crypto.gpg.verify_detached(&signed, &sig).await {
                            Ok(s) => Ok(pgp_signature_state(&s, &r.from_address, &crypto.gpg).await),
                            Err(e) => Err(e),
                        },
                        CryptoMethod::Smime => crypto
                            .gpgsm
                            .verify_detached(&signed, &sig)
                            .await
                            .map(|s| cert_signature_state(&s, &r.from_address)),
                    };
                    (r.signature, r.signature_text) =
                        state.unwrap_or_else(|e| (SignatureState::Unknown, e.to_string()));
                    content = signed;
                    continue;
                }
                _ => break,
            }
        }
        break;
    }
    Some(content)
}

/// The subject from the encrypted part of a message, if the sender protected
/// it (RFC 9788, or the older `protected-headers`). `content` is the result of
/// [`unwrap_crypto`] and `r` what it found. Other fields inside are ignored:
/// addresses always are what the servers saw.
pub(crate) fn protected_subject<'a>(content: &'a Message<'_>, r: &Rendered) -> Option<&'a str> {
    let root = content.root_part();
    let protected = ct_param(root, "hp").is_some() || ct_param(root, "protected-headers").is_some();
    content.subject().filter(|_| protected && r.encrypted && !r.decryption_failed)
}

/// How a message is encrypted, by its outermost part.
pub(crate) fn encryption(raw: &[u8]) -> Option<CryptoMethod> {
    let msg = parse_message(raw)?;
    let root = msg.root_part();
    if root.is_content_type("multipart", "encrypted") {
        return Some(CryptoMethod::OpenPgp);
    }
    cms_part(root).filter(|(_, kind)| *kind != CmsKind::Signed).map(|_| CryptoMethod::Smime)
}

/// The secret key can't be used now.
pub(crate) struct KeyRefused;

/// Only the protected subject of an encrypted message, if it has one.
pub(crate) async fn hidden_subject(raw: &[u8], crypto: &Crypto) -> Result<Option<String>, KeyRefused> {
    let mut r = Rendered::default();
    let Some(content) = unwrap_crypto(raw, crypto, &mut r).await else {
        return if r.key_refused { Err(KeyRefused) } else { Ok(None) };
    };
    Ok(parse_message(&content).and_then(|body| protected_subject(&body, &r).map(visible)))
}

/// Render a raw message. Never fails: problems are shown in the document.
pub async fn render(raw: &[u8], opts: &RenderOptions<'_>) -> Rendered {
    let Some(outer) = parse_message(raw) else {
        let text = String::from_utf8_lossy(raw).into_owned();
        return Rendered { text_doc: text_document(&text), text, ..Default::default() };
    };

    let mut r = Rendered {
        subject: visible(outer.subject().unwrap_or("")),
        date: outer.date().map(|d| d.to_timestamp()).unwrap_or(0),
        remote_allowed: opts.allow_remote,
        message_id: outer.message_id().map(str::to_owned),
        headers: header_fields(&outer),
        ..Default::default()
    };
    (r.from, _) = addr_list(outer.from());
    r.from_address = visible(outer.from().and_then(|a| a.first()).and_then(|a| a.address()).unwrap_or(""));
    (r.to, r.to_list) = addr_list(outer.to());
    (r.cc, r.cc_list) = addr_list(outer.cc());
    r.sender = people(outer.from()).into_iter().next().unwrap_or_default();
    r.to_people = people(outer.to());
    r.cc_people = people(outer.cc());
    r.bcc_people = people(outer.bcc());
    // Quoted form: display names may contain commas.
    r.reply_to = addr_list(outer.reply_to().or(outer.from())).1.join(", ");
    r.references = outer.references().into_iter().flat_map(|l| l.iter()).map(str::to_owned).collect();

    let Some(content) = unwrap_crypto(raw, opts.crypto, &mut r).await else {
        r.text_doc = text_document(&r.text);
        return r;
    };
    // Somebody on the way could have wrapped the secret text in the address of
    // an image ("EFAIL"): such a message never loads anything, not even if
    // the user or the configuration allows it.
    let sealed = r.malleable && r.signature != SignatureState::Good;
    let allow_remote = opts.allow_remote && !sealed;
    r.remote_allowed = allow_remote;

    let Some(body) = parse_message(&content) else {
        r.text = String::from_utf8_lossy(&content).into_owned();
        r.text_doc = text_document(&r.text);
        return r;
    };

    if let Some(s) = protected_subject(&body, &r).map(visible) {
        r.subject = s;
        r.subject_decrypted = true;
    }

    if r.encrypted {
        let to = [outer.to(), outer.cc(), outer.reply_to()].into_iter().flat_map(people);
        let to: Vec<String> = to.map(|p| p.email).collect();
        r.gossip = tern_autocrypt::gossip(&body, &to);
    }

    let mut text = body_text(&body);
    // Legacy inline PGP (read only). The PGP data lives in the text part, so
    // an HTML alternative is not covered by it: show only the text then.
    let inline_pgp =
        armored_block(&text, "PGP MESSAGE").is_some() || armored_block(&text, "PGP SIGNED MESSAGE").is_some();
    if let Some(armored) = armored_block(&text, "PGP MESSAGE") {
        (r.encrypted, r.method) = (true, Some(CryptoMethod::OpenPgp));
        match opts.crypto.gpg.decrypt(armored.as_bytes()).await {
            Ok(d) => {
                (r.signature, r.signature_text) = match &d.signature {
                    Some(sig) => pgp_signature_state(sig, &r.from_address, &opts.crypto.gpg).await,
                    None => Default::default(),
                };
                text = String::from_utf8_lossy(&d.plaintext).into_owned();
            }
            Err(e) => {
                r.decryption_failed = true;
                text = format!("This message is encrypted and could not be decrypted.\n\n{e}");
            }
        }
    } else if let Some(signed) = armored_block(&text, "PGP SIGNED MESSAGE")
        && let Ok((plain, sig)) = opts.crypto.gpg.verify_inline(signed.as_bytes()).await
    {
        (r.signature, r.signature_text) = pgp_signature_state(&sig, &r.from_address, &opts.crypto.gpg).await;
        text = String::from_utf8_lossy(&plain).into_owned();
    }

    // Attachments and inline parts. Parts the HTML shows through `cid:` are
    // part of the body, not attachments.
    let html = body_html(&body);
    let shown: HashSet<String> =
        html.iter().flat_map(|h| CID.captures_iter(h)).map(|c| percent_decode(&c[1])).collect();
    // Only pictures: other files must not disappear by being mentioned.
    let shown_inline = |p: &MessagePart<'_>| {
        p.content_type().is_some_and(|c| c.ctype().eq_ignore_ascii_case("image"))
            && p.content_id().is_some_and(|cid| shown.contains(cid.trim_matches(['<', '>'])))
    };
    for (n, a) in attachments(&body).filter(|a| !shown_inline(a)).take(MAX_ATTACHMENTS).enumerate() {
        let filename = a
            .attachment_name()
            .map(visible)
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| format!("attachment-{}", n + 1));
        let content_type = a.content_type().map(mime_type).unwrap_or_else(|| "application/octet-stream".into());
        let data = a.decoded().into_owned();
        r.attachments.push((AttachmentInfo { index: n as u32, filename, content_type, size: data.len() as u64 }, data));
    }
    for p in body.root().parts().filter(|p| !p.is_multipart()) {
        if let Some(cid) = p.content_id() {
            let ct = p.content_type().map(mime_type).unwrap_or_default();
            r.cids.insert(cid.trim_matches(['<', '>']).to_owned(), (ct, p.decoded().into_owned()));
        }
    }

    let html = html.filter(|_| !r.decryption_failed && !inline_pgp);
    if let Some(html) = html {
        let (clean, blocked_images) = sanitize(&html, &opts.url_base, !allow_remote);
        r.has_remote_content = blocked_images || REMOTE.is_match(&clean);
        r.html_doc = Some(html_document(&clean, allow_remote));
        if sealed && r.has_remote_content {
            // Not offered: it can't be loaded.
            r.has_remote_content = false;
            let why = "Remote content stays blocked: this encryption doesn't show whether the message was changed";
            r.signature_text =
                [r.signature_text.as_str(), why].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(". ");
        }
    }
    r.text = text;
    r.text_doc = text_document(&r.text);
    r
}

/// Hostile mail can have any number.
const MAX_ATTACHMENTS: usize = 1000;

static CID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)\bcid:([^\s"'<>()]+)"#).expect("valid regex"));

/// The HTML body, if there is one. There may be several parts, with
/// attachments between them or a mailing list's footer at the end.
fn body_html(m: &Message<'_>) -> Option<String> {
    let mut found = false;
    let mut out = String::new();
    for p in html_parts(m) {
        match p.kind() {
            PartKind::Html => {
                found = true;
                p.text_into(&mut out);
            }
            PartKind::Text => {
                out.push_str(&format!("<div style=\"white-space: pre-wrap\">{}</div>", escape(&part_text(p))));
            }
            _ => {}
        }
    }
    found.then_some(out)
}

/// The text of a text or HTML part.
fn part_text(p: MessagePart<'_>) -> String {
    let Some(text) = p.text() else { return String::new() };
    if matches!(p.kind(), PartKind::Html) {
        return html2text::from_read(crate::format::limit_depth(&text).as_bytes(), 80).unwrap_or_default();
    }
    let is = |name, value: &str| ct_param(p, name).is_some_and(|v| v.eq_ignore_ascii_case(value));
    if is("format", "flowed") { unflow(&text, is("delsp", "yes")) } else { text.into_owned() }
}

/// The text body; HTML-only messages are converted to text. format=flowed is
/// decoded.
pub(crate) fn body_text(m: &Message<'_>) -> String {
    let mut out = String::new();
    for text in m.text_body().map(part_text).filter(|t| !t.is_empty()) {
        if !out.is_empty() {
            out.push_str(if out.ends_with('\n') { "\n" } else { "\n\n" });
        }
        out.push_str(&text);
    }
    out
}

/// Decode format=flowed (RFC 3676) into logical lines.
pub fn unflow(text: &str, delsp: bool) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut current: Option<(usize, String)> = None; // (quote depth, text)
    for raw in text.replace("\r\n", "\n").split('\n') {
        let depth = raw.chars().take_while(|&c| c == '>').count();
        let mut line = &raw[depth..];
        if line.starts_with(' ') {
            line = &line[1..]; // space-stuffing
        }
        let soft = line.ends_with(' ') && line != "-- ";
        let content = if soft && delsp { &line[..line.len() - 1] } else { line };
        match &mut current {
            Some((d, buf)) if *d == depth => buf.push_str(content),
            _ => {
                if let Some((d, buf)) = current.take() {
                    out.push(quoted(d, &buf));
                }
                current = Some((depth, content.to_owned()));
            }
        }
        if !soft {
            let (d, buf) = current.take().expect("set above");
            out.push(quoted(d, &buf));
        }
    }
    if let Some((d, buf)) = current {
        out.push(quoted(d, &buf));
    }
    out.join("\n")
}

fn quoted(depth: usize, text: &str) -> String {
    if depth == 0 { text.to_owned() } else { format!("{} {text}", ">".repeat(depth)) }
}

fn armored_block<'a>(text: &'a str, kind: &str) -> Option<&'a str> {
    let begin = format!("-----BEGIN {kind}-----");
    let start = text.find(&begin)?;
    let end_marker =
        if kind == "PGP SIGNED MESSAGE" { "-----END PGP SIGNATURE-----" } else { "-----END PGP MESSAGE-----" };
    let end = text[start..].find(end_marker)? + start + end_marker.len();
    Some(&text[start..end])
}

static REMOTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:src|background|srcset|poster)\s*=\s*"\s*https?:|url\(\s*['"]?\s*https?:|@import"#)
        .expect("valid regex")
});

/// Sanitize HTML with ammonia. Inline styles and `<style>` are kept (no JS can
/// run and remote loads are blocked separately); `cid:` references are
/// rewritten to the message's `tern-msg:` URL.
/// Stands in for a remote image while remote content is blocked: empty, so
/// no broken-image icon or alt text upsets the layout; the document's style
/// draws a light box at the image's own `width`/`height`. The SVG has no size
/// of its own, so those attributes (not a 1:1 ratio) decide its shape.
const BLOCKED_IMAGE: &str =
    "data:image/svg+xml,%3Csvg%20xmlns%3D%22http%3A%2F%2Fwww.w3.org%2F2000%2Fsvg%22%20id%3D%22tern-blocked%22%2F%3E";

/// Sanitize HTML mail. With `block_images`, remote `<img>` sources are
/// replaced by [`BLOCKED_IMAGE`]; the second value tells whether that
/// happened (remote content to offer loading).
pub fn sanitize(html: &str, url_base: &str, block_images: bool) -> (String, bool) {
    let base = url_base.to_owned();
    let blocked = Arc::new(AtomicBool::new(false));
    let saw_remote = blocked.clone();
    let mut b = ammonia::Builder::default();
    b.add_tags(["style", "center", "font"])
        .rm_clean_content_tags(["style"])
        .add_generic_attributes([
            "style",
            "class",
            "align",
            "valign",
            "width",
            "height",
            "bgcolor",
            "color",
            "border",
            "cellpadding",
            "cellspacing",
            "dir",
            "background",
        ])
        .add_tag_attributes("font", ["face", "size"])
        .url_schemes(["http", "https", "mailto", "cid", "data"].into_iter().collect())
        .link_rel(Some("noopener noreferrer"))
        .strip_comments(true)
        .attribute_filter(move |el, attr, value| {
            if matches!(attr, "src" | "background")
                && let Some(cid) = value.trim().strip_prefix("cid:")
            {
                return Some(format!("{base}/cid/{}", percent(cid)).into());
            }
            let remote = value.trim_start().get(..4).is_some_and(|s| s.eq_ignore_ascii_case("http"));
            if block_images && el == "img" && attr == "src" && remote {
                saw_remote.store(true, Ordering::Relaxed);
                return Some(BLOCKED_IMAGE.into());
            }
            Some(value.into())
        });
    let clean = b.clean(&crate::format::limit_depth(html)).to_string();
    (clean, blocked.load(Ordering::Relaxed))
}

fn percent(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'@' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn html_document(body: &str, allow_remote: bool) -> String {
    let remote = if allow_remote { " http: https:" } else { "" };
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\">\
<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
style-src 'unsafe-inline' tern-msg: data:{remote}; img-src tern-msg: data:{remote}; \
font-src tern-msg: data:{remote}\">\
<style>html{{color-scheme:light;background:#fff;color:#000}}\
body{{margin:12px 16px;font-family:sans-serif;overflow-wrap:break-word}}\
img{{max-width:100%;height:auto}}\
img[src*=\"tern-blocked\"]{{background:#eef0f2;border-radius:2px}}\
img[src*=\"tern-blocked\"]:not([height]){{aspect-ratio:1;max-height:4em}}\
img[src*=\"tern-blocked\"]:not([width]):not([height]):not([style*=width]):not([style*=height]){{display:none}}</style>\
</head><body>{body}</body></html>"
    )
}

static LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\b(?:https?://|mailto:)[^\s<>"']+[^\s<>"'.,;:!?)\]]"#).expect("valid regex"));

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Plain text as an HTML document: escaped, links clickable, quote levels
/// styled. Follows the light/dark preference.
pub fn text_document(text: &str) -> String {
    let mut body = String::new();
    for line in text.lines() {
        let depth = line.chars().take_while(|c| *c == '>' || *c == ' ').filter(|c| *c == '>').count().min(3);
        let mut out = String::new();
        let mut last = 0;
        for m in LINK.find_iter(line) {
            out.push_str(&escape(&line[last..m.start()]));
            let url = escape(m.as_str());
            out.push_str(&format!("<a href=\"{url}\">{url}</a>"));
            last = m.end();
        }
        out.push_str(&escape(&line[last..]));
        if depth > 0 {
            body.push_str(&format!("<span class=\"q{depth}\">{out}</span>\n"));
        } else {
            body.push_str(&out);
            body.push('\n');
        }
    }
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\">\
<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'\">\
<style>:root{{color-scheme:light dark}}body{{margin:12px 16px;max-width:82ch}}\
pre{{white-space:pre-wrap;overflow-wrap:anywhere;font-family:monospace;font-size:10pt;line-height:1.45;margin:0}}\
a{{color:light-dark(#1f6fb5,#6cb2f0)}}\
.q1{{color:light-dark(#2a6fb0,#7ab4ea)}}.q2{{color:light-dark(#35803a,#86c98a)}}\
.q3{{color:light-dark(#8f6218,#d9b06a)}}</style>\
</head><body><pre>{body}</pre></body></html>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_split_is_exact() {
        let body = b"preamble\r\n--b\r\nContent-Type: text/plain\r\n\r\nhello\r\n--b\r\nsig\r\n--b--\r\n";
        let parts = split_multipart(body, "b");
        assert_eq!(parts, vec![b"Content-Type: text/plain\r\n\r\nhello".to_vec(), b"sig".to_vec()]);
    }

    #[test]
    fn sanitizing() {
        let html = r#"<p onclick="x()">Hi<script>alert(1)</script><img src="cid:logo@x"><img src="https://t.example/p.gif"><style>p{color:red}</style><a href="javascript:x">j</a></p>"#;
        let (clean, blocked) = sanitize(html, "tern-msg:/acc/5", false);
        assert!(!clean.contains("script") && !clean.contains("onclick") && !clean.contains("javascript"));
        assert!(clean.contains(r#"src="tern-msg:/acc/5/cid/logo@x""#), "{clean}");
        assert!(clean.contains("p{color:red}"));
        assert!(REMOTE.is_match(&clean) && !blocked);
        assert!(!REMOTE.is_match(&sanitize("<p style=\"color:red\">x</p>", "b", true).0));
    }

    #[test]
    fn blocked_images_keep_their_size() {
        let html = r#"<img src="https://x.example/a.png" alt="Advisories" width="24" height="24"><img src="cid:logo">"#;
        let (clean, blocked) = sanitize(html, "tern-msg:/acc/5", true);
        assert!(blocked);
        assert!(!clean.contains("x.example"), "{clean}");
        assert!(
            clean.contains(BLOCKED_IMAGE) && clean.contains(r#"width="24""#) && clean.contains("alt=\"Advisories\"")
        );
        // Local images are untouched.
        assert!(clean.contains("tern-msg:/acc/5/cid/logo"));
        // Nothing to block: no "load remote content" offer.
        assert!(!sanitize(r#"<img src="cid:logo">"#, "b", true).1);
    }

    #[test]
    fn document_style_keeps_table_columns() {
        // `overflow-wrap: anywhere` shrank table columns to one letter.
        let doc = html_document("<p>x</p>", false);
        assert!(doc.contains("overflow-wrap:break-word") && !doc.contains("anywhere"));
    }

    #[tokio::test]
    async fn recipients_with_names_and_addresses() {
        let raw = b"From: a@x.org\r\nTo: Ann <ann@x.org>, bob@x.org\r\nCc: Carl <carl@x.org>\r\n\
            Bcc: =?utf-8?q?S=C3=A9b?= <seb@x.org>\r\n\r\nHi\r\n";
        let crypto = Crypto::from(tern_pgp::Gpg::new("gpg"));
        let opts = RenderOptions { crypto: &crypto, allow_remote: false, url_base: "tern-msg:/a/1".into() };
        let r = render(raw, &opts).await;
        let person = |name: &str, email: &str| Person { name: name.into(), email: email.into() };
        assert_eq!(r.to_people, [person("Ann", "ann@x.org"), person("", "bob@x.org")]);
        assert_eq!(r.cc_people, [person("Carl", "carl@x.org")]);
        assert_eq!(r.bcc_people, [person("S\u{e9}b", "seb@x.org")]);
    }

    #[test]
    fn extended_headers() {
        let raw = b"Received: from a\r\n\tby b; Mon, 5 Oct 2026 10:00:00 +0200\r\n\
            From: =?utf-8?q?S=C3=A9b?= <seb@example.org>\r\n\
            Subject: =?utf-8?b?SMOpbGxv?=\r\n\
            Message-ID: <abc@example.org>\r\n\
            X-Custom: kept   as is\r\n\r\nbody\r\n";
        let msg = parse_message(&raw[..]).unwrap();
        let h = header_fields(&msg);
        let get = |n: &str| h.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str());
        assert_eq!(h.len(), 5);
        assert_eq!(h[0].0, "Received");
        assert_eq!(get("Received"), Some("from a\tby b; Mon, 5 Oct 2026 10:00:00 +0200"));
        assert_eq!(get("From"), Some("Séb <seb@example.org>"));
        assert_eq!(get("Subject"), Some("Héllo"));
        assert_eq!(get("Message-ID"), Some("<abc@example.org>"));
        assert_eq!(get("X-Custom"), Some("kept   as is"));
    }

    #[test]
    fn flowed_decoding() {
        assert_eq!(unflow("Hello \r\nworld\r\n> quo \r\n> ted\r\n From x", false), "Hello world\n> quo ted\nFrom x");
        assert_eq!(unflow("ab \r\ncd", true), "abcd");
        assert_eq!(unflow("-- \r\nsig", false), "-- \nsig");
    }

    #[test]
    fn text_doc_links_and_escaping() {
        let d = text_document("see https://example.org/x?a=1&b=2.\n> <b>quote</b>");
        assert!(d.contains(r#"<a href="https://example.org/x?a=1&amp;b=2">"#), "{d}");
        assert!(d.contains("&lt;b&gt;"));
        assert!(d.contains("class=\"q1\""));
    }

    #[tokio::test]
    async fn inline_cid_parts_are_not_attachments() {
        let crypto = Crypto::from(tern_pgp::Gpg::new("gpg"));
        let opts = RenderOptions { crypto: &crypto, allow_remote: false, url_base: "tern-msg:/a/1".into() };
        let raw = b"From: a@x.org\r\nSubject: s\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=m\r\n\r\n--m\r\n\
Content-Type: multipart/related; boundary=r\r\n\r\n--r\r\nContent-Type: text/html\r\n\r\n\
<img src=\"cid:logo@x\">\r\n--r\r\nContent-Type: image/png\r\nContent-ID: <logo@x>\r\n\
Content-Transfer-Encoding: base64\r\n\r\naGVsbG8=\r\n--r--\r\n--m\r\n\
Content-Type: application/pdf; name=doc.pdf\r\nContent-Disposition: attachment; filename=doc.pdf\r\n\r\n\
PDF\r\n--m--\r\n";
        let r = render(raw, &opts).await;
        assert_eq!(r.attachments.len(), 1);
        assert_eq!(r.attachments[0].0.filename, "doc.pdf");
        assert_eq!(r.cids["logo@x"].1, b"hello");
    }

    #[tokio::test]
    async fn pictures_nobody_shows_are_attachments() {
        let crypto = Crypto::from(tern_pgp::Gpg::new("gpg"));
        let opts = RenderOptions { crypto: &crypto, allow_remote: false, url_base: "tern-msg:/a/1".into() };
        let raw = b"From: a@x.org\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n\
--m\r\nContent-Type: text/plain\r\n\r\nbefore\r\n\
--m\r\nContent-Type: image/png; name=photo.png\r\nContent-Disposition: inline\r\n\r\nPNG\r\n\
--m\r\nContent-Type: text/plain\r\n\r\nafter\r\n--m--\r\n";
        let r = render(raw, &opts).await;
        assert_eq!(r.text, "before\n\nafter");
        let names: Vec<_> = r.attachments.iter().map(|(a, d)| (a.filename.as_str(), d.as_slice())).collect();
        assert_eq!(names, [("photo.png", &b"PNG"[..])]);
        // The only part of the message.
        let r = render(b"From: a@x.org\r\nContent-Type: image/png\r\n\r\nPNG", &opts).await;
        assert_eq!(r.attachments.len(), 1);
    }

    #[tokio::test]
    async fn html_with_a_file_name_is_shown() {
        let crypto = Crypto::from(tern_pgp::Gpg::new("gpg"));
        let opts = RenderOptions { crypto: &crypto, allow_remote: false, url_base: "tern-msg:/a/1".into() };
        let mail = |disposition: &str| {
            format!(
                "From: a@x.org\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=m\r\n\r\n\
                 --m\r\nContent-Type: text/plain\r\n\r\nplain\r\n\
                 --m\r\nContent-Type: text/html; name=mail.html\r\n{disposition}\r\n<b>rich</b>\r\n--m--\r\n"
            )
        };
        let r = render(mail("").as_bytes(), &opts).await;
        assert!(r.html_doc.is_some_and(|h| h.contains("<b>rich</b>") && !h.contains("plain")));
        assert_eq!((r.text.as_str(), r.attachments.len()), ("plain", 0));
        let r = render(mail("Content-Disposition: attachment\r\n").as_bytes(), &opts).await;
        assert_eq!((r.html_doc, r.attachments.len()), (None, 1));
    }

    #[tokio::test]
    async fn everything_is_shown() {
        let crypto = Crypto::from(tern_pgp::Gpg::new("gpg"));
        let opts = RenderOptions { crypto: &crypto, allow_remote: false, url_base: "tern-msg:/a/1".into() };
        let mail = |parts: &[(&str, &str)]| {
            let parts: String = parts.iter().map(|(h, b)| format!("--m\r\nContent-Type: {h}\r\n\r\n{b}\r\n")).collect();
            format!("Content-Type: multipart/mixed; boundary=m\r\n\r\n{parts}--m--\r\n")
        };
        let pdf = "application/pdf; name=a.pdf\r\nContent-Disposition: attachment\r\nContent-ID: <image1>";
        let note = "text/plain; name=note.txt\r\nContent-Disposition: attachment; filename=note.txt";

        let r =
            render(mail(&[("text/plain", "ONE"), (pdf, "x"), ("text/plain", "TWO"), (note, "NOTE")]).as_bytes(), &opts)
                .await;
        assert_eq!(r.text.split_whitespace().collect::<Vec<_>>(), ["ONE", "TWO"]);
        let names = |r: &Rendered| r.attachments.iter().map(|a| a.0.filename.clone()).collect::<Vec<_>>();
        assert_eq!(names(&r), ["a.pdf", "note.txt"]);

        let html = "<p>ONE <img src=\"cid:image10\"> <a href=\"cid:image1\">x</a>";
        let png = "image/png\r\nContent-ID: <image10>";
        let raw = mail(&[("text/html", html), (pdf, "x"), (png, "x"), ("text/plain", "<TWO>"), ("text/html", "THREE")]);
        let r = render(raw.as_bytes(), &opts).await;
        let doc = r.html_doc.as_deref().unwrap();
        assert!(doc.contains("ONE") && doc.contains("&lt;TWO&gt;") && doc.contains("THREE"), "{doc}");
        assert_eq!(names(&r), ["a.pdf"]);
    }

    /// These took from seconds to minutes, or ended the process.
    #[tokio::test]
    async fn deeply_nested_mail() {
        let crypto = Crypto::from(tern_pgp::Gpg::new("gpg"));
        let opts = RenderOptions { crypto: &crypto, allow_remote: false, url_base: "tern-msg:/a/1".into() };
        let start = std::time::Instant::now();
        for tags in ["<ul><li>", "<div>", "<blockquote>"] {
            let raw = format!("Content-Type: text/html\r\n\r\n{}Hello", tags.repeat(30_000));
            let r = render(raw.as_bytes(), &opts).await;
            assert!(r.text.contains("Hello") && r.html_doc.unwrap().contains("Hello"), "{tags}");
        }
        let r = render("Content-Type:message/rfc822\n\n".repeat(38_000).as_bytes(), &opts).await;
        assert!(r.attachments.len() == 1 && r.attachments[0].1.starts_with(b"Content-Type:message/rfc822"));
        assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
    }

    #[tokio::test]
    async fn renders_plain_and_html() {
        let crypto = Crypto::from(tern_pgp::Gpg::new("gpg"));
        let opts = RenderOptions { crypto: &crypto, allow_remote: false, url_base: "tern-msg:/a/1".into() };
        let raw = b"From: Ann <ann@example.org>\r\nTo: b@example.org\r\nSubject: Hi\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/alternative; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nplain body\r\n\
--x\r\nContent-Type: text/html\r\n\r\n<p>html <img src=\"http://track.example/a.png\"></p>\r\n--x--\r\n";
        let r = render(raw, &opts).await;
        assert_eq!(r.subject, "Hi");
        assert_eq!(r.from, "Ann <ann@example.org>");
        assert!(r.text.contains("plain body"));
        assert!(r.html_doc.as_ref().unwrap().contains("html"));
        assert!(r.has_remote_content);
        assert!(!r.html_doc.unwrap().contains("img-src tern-msg: data: http:"));
    }
}
