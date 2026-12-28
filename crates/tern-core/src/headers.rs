//! Extract the indexed [`Envelope`] from raw RFC 5322 header bytes.

use mail_parser::{AddressList, ContentType, Message, MessageParser, TextList};

use crate::model::{Address, Envelope};

/// S/MIME encrypted, as far as the header tells: `smime-type` is optional, but
/// signed messages in this format nearly always have it.
pub fn is_smime_encrypted(ct: ContentType<'_>) -> bool {
    ct.ctype().eq_ignore_ascii_case("application")
        && ct.subtype().is_some_and(|s| s.eq_ignore_ascii_case("pkcs7-mime") || s.eq_ignore_ascii_case("x-pkcs7-mime"))
        && !ct
            .attribute("smime-type")
            .is_some_and(|t| t.eq_ignore_ascii_case("signed-data") || t.eq_ignore_ascii_case("certs-only"))
}

/// Parse a whole message. `None` if there is no header, or nothing at all.
/// Hostile structure is bounded by the parser: 63 levels of parts and
/// messages, 10,000 parts, 65,536 header fields. What is beyond stays unparsed
/// in the last part.
pub fn parse_message(raw: &[u8]) -> Option<Message<'_>> {
    MessageParser::new().parse(raw)
}

/// The value of the last field called `name`, as written.
pub fn raw_header<'a>(msg: &'a Message<'_>, name: &str) -> Option<&'a str> {
    std::str::from_utf8(msg.headers().get(name)?.raw_value()).ok()
}

/// Text from a message, for a single line on the screen: without line breaks
/// and other control characters, and without those that reorder text
/// ("invoice\u{202e}fdp.exe" would look like "invoiceexe.pdf").
pub fn visible(text: &str) -> String {
    let reorders = |c: char| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    text.chars()
        .filter(|c| !reorders(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .into()
}

/// Parse the header block of a message (also accepts a full message).
/// `fallback_date` (INTERNALDATE) is used when `Date:` is missing or bogus.
pub fn parse_envelope(raw: &[u8], fallback_date: Option<i64>) -> Envelope {
    let Some(msg) = MessageParser::new().parse_headers(raw) else {
        return Envelope { date: fallback_date.unwrap_or(0), ..Default::default() };
    };
    let date = msg.date().map(|d| d.to_timestamp()).filter(|&t| t > 0).or(fallback_date).unwrap_or(0);
    let (has_attachments, encrypted) = match msg.content_type() {
        Some(ct) => {
            let t = ct.ctype().to_ascii_lowercase();
            let s = ct.subtype().unwrap_or("").to_ascii_lowercase();
            (
                t == "multipart" && matches!(s.as_str(), "mixed" | "encrypted" | "signed"),
                (t == "multipart" && s == "encrypted") || is_smime_encrypted(ct),
            )
        }
        None => (false, false),
    };
    Envelope {
        date,
        from: addresses_of(msg.from()),
        to: addresses_of(msg.to()),
        cc: addresses_of(msg.cc()),
        subject: visible(msg.subject().unwrap_or("")),
        message_id: msg.message_id().map(clean_id),
        in_reply_to: text_list(msg.in_reply_to()).into_iter().next(),
        references: text_list(msg.references()),
        has_attachments,
        encrypted,
    }
}

fn clean_id(s: &str) -> String {
    s.trim().trim_start_matches('<').trim_end_matches('>').to_owned()
}

fn text_list(v: Option<TextList<'_>>) -> Vec<String> {
    v.into_iter().flat_map(|l| l.iter()).map(clean_id).filter(|s| !s.is_empty()).collect()
}

pub fn addresses_of(a: Option<AddressList<'_>>) -> Vec<Address> {
    let Some(a) = a else { return Vec::new() };
    a.mailboxes()
        .filter_map(|addr| {
            Some(Address { name: addr.name().map(visible).filter(|n| !n.is_empty()), email: visible(addr.address()?) })
        })
        .collect()
}

/// Subject without reply/forward prefixes, for display and thread grouping.
pub fn base_subject(subject: &str) -> &str {
    let mut s = subject.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        let stripped = ["re:", "fwd:", "fw:", "aw:", "sv:", "vs:", "tr:", "wg:"]
            .iter()
            .find(|p| lower.starts_with(*p))
            .map(|p| s[p.len()..].trim_start());
        match stripped {
            Some(rest) => s = rest,
            None => return s,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HDR: &[u8] = b"From: =?utf-8?q?S=C3=A9bastien?= <seb@example.org>\r\n\
To: a@example.org, \"B B\" <b@example.org>\r\n\
Subject: Re: Hello\r\n\
Date: Sat, 04 Oct 2026 10:00:00 +0200\r\n\
Message-ID: <abc@x>\r\n\
In-Reply-To: <parent@x>\r\n\
References: <root@x> <parent@x>\r\n\
Content-Type: multipart/mixed; boundary=xx\r\n\r\n";

    #[test]
    fn deeply_nested_messages() {
        // Read, but not to any depth.
        for level in ["Content-Type:message/rfc822\n\n", "Content-Type: message / Global\n\n"] {
            for levels in [20, 38_000] {
                let raw = level.repeat(levels);
                let msg = parse_message(raw.as_bytes()).unwrap();
                assert_eq!(msg.messages().len(), levels.min(64), "{level:?}");
            }
        }
        let digest: String =
            (0..30_000).map(|n| format!("Content-Type:multipart/digest;boundary={n}\n\n--{n}\n\n")).collect();
        assert!(parse_message(digest.as_bytes()).unwrap().parts().len() < 1000);
        // Many side by side are fine.
        let part = "--x\nContent-Type: message/rfc822\n\nSubject: a\n\nb\n";
        let flat = format!("Content-Type: multipart/mixed; boundary=x\n\n{}--x--\n", part.repeat(1000));
        let msg = parse_message(flat.as_bytes()).unwrap();
        assert_eq!((msg.root().parts().count(), msg.messages().len()), (1001, 1001));
    }

    #[test]
    fn misleading_characters() {
        assert_eq!(visible(" invoice\u{202e}fdp.exe\r\nBcc: x\u{7}"), "invoicefdp.exe  Bcc: x");
        let e =
            parse_envelope(b"From: =?utf-8?q?A=0D=0AB?= <a@b.org>\r\nSubject: =?utf-8?q?=E2=80=AEabc?=\r\n\r\n", None);
        assert_eq!((e.from[0].name.as_deref(), e.subject.as_str()), (Some("A  B"), "abc"));
    }

    #[test]
    fn parses_envelope() {
        let e = parse_envelope(HDR, None);
        assert_eq!(e.from[0].name.as_deref(), Some("Sébastien"));
        assert_eq!(e.from[0].email, "seb@example.org");
        assert_eq!(e.to.len(), 2);
        assert_eq!(e.subject, "Re: Hello");
        assert_eq!(e.message_id.as_deref(), Some("abc@x"));
        assert_eq!(e.in_reply_to.as_deref(), Some("parent@x"));
        assert_eq!(e.references, vec!["root@x", "parent@x"]);
        assert_eq!(e.date, 1_791_100_800);
        assert!(e.has_attachments);
    }

    #[test]
    fn fallback_date_and_garbage() {
        let e = parse_envelope(b"Subject: x\r\n\r\n", Some(42));
        assert_eq!(e.date, 42);
        let e = parse_envelope(b"\xff\xfe garbage", Some(7));
        assert_eq!(e.date, 7);
    }

    #[test]
    fn strips_prefixes() {
        assert_eq!(base_subject("Re: AW: Fwd:  Hello"), "Hello");
        assert_eq!(base_subject("Recipe"), "Recipe");
    }
}
