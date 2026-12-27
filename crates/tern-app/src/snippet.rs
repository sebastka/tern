//! The beginning of each message's text, for the card list. Kept in the
//! store, and only built when the list shows cards. Encrypted mail has none:
//! its text is never written to disk (ARCHITECTURE.md §11).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};

use mail_parser::{MessageParser, PartType};
use tern_core::blobs::BlobStore;
use tern_core::store::Store;
use tracing::warn;

const MAX_CHARS: usize = 200;
/// HTML read for a snippet at most; the beginning is all that is needed, but
/// style sheets come first.
const MAX_HTML: usize = 256 * 1024;
/// Messages between two updates of the list.
const BATCH: usize = 200;

/// Build missing snippets, newest messages first. `on_batch` is called after
/// some were added. Gives up early when `stop` is set.
pub fn update(store: &Store, blobs: &BlobStore, stop: &AtomicBool, on_batch: impl Fn()) -> tern_core::Result<()> {
    for hashes in store.missing_snippets()?.chunks(BATCH) {
        let mut found = Vec::with_capacity(hashes.len());
        for hash in hashes {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            let text = match blobs.get(hash) {
                Ok(raw) => catch_unwind(AssertUnwindSafe(|| snippet(&raw))).unwrap_or_else(|_| {
                    warn!(blob = hash, "no snippet: the message can't be read");
                    String::new()
                }),
                // Downloaded again, if the server has it, and read then.
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        && store.forget_blobs(std::slice::from_ref(hash))? > 0 =>
                {
                    continue;
                }
                Err(_) => String::new(),
            };
            found.push((hash.clone(), text));
        }
        store.set_snippets(&found)?;
        on_batch();
    }
    store.prune_snippets()?;
    Ok(())
}

fn snippet(raw: &[u8]) -> String {
    let Some(msg) = MessageParser::default().parse(raw) else { return String::new() };
    if crate::search::is_encrypted(&msg) {
        return String::new();
    }
    let part = msg.text_body.first().and_then(|&i| msg.parts.get(i as usize));
    let text = match part.map(|p| &p.body) {
        Some(PartType::Text(t)) => t.to_string(),
        Some(PartType::Html(h)) => {
            let end = (0..=h.len().min(MAX_HTML)).rev().find(|&i| h.is_char_boundary(i)).unwrap_or(0);
            crate::search::html_words(&h[..end])
        }
        _ => return String::new(),
    };
    if text.contains("-----BEGIN PGP MESSAGE-----") {
        return String::new();
    }
    shorten(&text)
}

/// The first words the sender wrote: no quotes, no signature, no padding.
fn shorten(text: &str) -> String {
    let mut out = String::new();
    let mut chars = 0;
    let mut lines = text.lines().peekable();
    // Inline-signed mail starts with an armor header.
    if lines.next_if(|l| l.trim_end() == "-----BEGIN PGP SIGNED MESSAGE-----").is_some() {
        while lines.next_if(|l| !l.trim().is_empty()).is_some() {}
    }
    while let Some(line) = lines.next() {
        if line == "-- " || line.starts_with("-----BEGIN PGP SIGNATURE") {
            break;
        }
        let quoted = |l: &str| l.trim_start().starts_with('>');
        // "On Monday, Ann wrote:" belongs to the quote.
        if quoted(line) || (line.trim_end().ends_with(':') && lines.peek().is_some_and(|n| quoted(n))) {
            continue;
        }
        for word in line.split(|c: char| c.is_whitespace() || is_padding(c)).filter(|w| !w.is_empty()) {
            if !out.is_empty() {
                out.push(' ');
                chars += 1;
            }
            for c in word.chars().filter(|c| !c.is_control()) {
                if chars >= MAX_CHARS {
                    return out.trim_end().to_owned();
                }
                out.push(c);
                chars += 1;
            }
        }
    }
    out
}

/// Invisible characters newsletters fill their preview text with.
fn is_padding(c: char) -> bool {
    matches!(
        c,
        '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{200b}' | '\u{200c}' | '\u{200e}' | '\u{200f}' | '\u{2060}' | '\u{feff}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mail(content_type: &str, body: &str) -> Vec<u8> {
        format!("From: a@example.org\r\nMIME-Version: 1.0\r\nContent-Type: {content_type}\r\n\r\n{body}\r\n")
            .into_bytes()
    }

    #[test]
    fn plain_text() {
        let s = |body: &str| snippet(&mail("text/plain; charset=utf-8", body));
        assert_eq!(s("Hi  Ann,\r\n\r\nsee you\tat 9.\r\n-- \r\nBob"), "Hi Ann, see you at 9.");
        assert_eq!(s("On Monday, Ann wrote:\r\n> Lunch?\r\n\r\nYes!"), "Yes!");
        assert_eq!(s("Agenda:\r\nLunch"), "Agenda: Lunch");
        assert_eq!(s(&"é".repeat(500)).chars().count(), MAX_CHARS);
        assert_eq!(
            s("-----BEGIN PGP SIGNED MESSAGE-----\r\nHash: SHA256\r\n\r\nSigned\r\n-----BEGIN PGP SIGNATURE-----\r\nx"),
            "Signed"
        );
    }

    #[test]
    fn html() {
        let body = "<html><head><style>.zebra{}</style></head><body><style>.lion{}</style><div>Sale\u{200c}&zwnj;&#847;</div>\
                    <p>50&nbsp;% off</p></body></html>";
        assert_eq!(snippet(&mail("text/html; charset=utf-8", body)), "Sale 50 % off");
    }

    #[test]
    fn nothing_of_encrypted_mail() {
        assert_eq!(
            snippet(&mail("text/plain", "-----BEGIN PGP MESSAGE-----\r\n\r\nx\r\n-----END PGP MESSAGE-----")),
            ""
        );
        let mime = "--b\r\nContent-Type: text/plain\r\n\r\nciphertext\r\n--b--";
        assert_eq!(snippet(&mail("multipart/encrypted; boundary=b", mime)), "");
    }
}
