//! Autocrypt Level 1 (<https://docs.autocrypt.org/level1.html>): mail programs
//! send their user's public key along in a header field, and remember the keys
//! of others.
//!
//! This crate has the rules, without running gpg: header fields, what is
//! remembered about each correspondent ([`Peers`]), when to encrypt
//! ([`advise`]), and the message that carries the user's own key to another
//! program ([`setup`]).

mod peers;
pub mod setup;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use mail_parser::{Message, MessageParser};
use tern_pgp::packet;

pub use peers::{Error, Peer, Peers, Result};

/// Larger header fields are neither sent nor read.
pub const MAX_HEADER_BYTES: usize = 10 * 1024;
/// More gossip in one message is ignored.
const MAX_GOSSIP: usize = 100;
/// A correspondent who hasn't sent a key for this long, but wrote mail, may
/// have stopped using Autocrypt.
const STALE_SECS: i64 = 35 * 24 * 3600;

/// The form in which addresses are compared: domain in ASCII, all lowercase.
pub fn canonical(addr: &str) -> String {
    let addr = addr.trim();
    match addr.rsplit_once('@') {
        Some((local, domain)) => {
            let domain = idna::domain_to_ascii(domain).unwrap_or_else(|_| domain.to_ascii_lowercase());
            format!("{}@{domain}", local.to_lowercase())
        }
        None => addr.to_lowercase(),
    }
}

/// An `Autocrypt` or `Autocrypt-Gossip` header field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// Canonical.
    pub addr: String,
    /// `prefer-encrypt=mutual`
    pub mutual: bool,
    /// An OpenPGP public key, binary.
    pub key: Vec<u8>,
}

impl Header {
    /// `None` if it isn't valid, or needs something this version doesn't know.
    pub fn parse(value: &str) -> Option<Self> {
        if value.len() > MAX_HEADER_BYTES {
            return None;
        }
        let (mut addr, mut mutual, mut key) = (None, false, None);
        for attribute in value.split(';').map(str::trim).filter(|a| !a.is_empty()) {
            let (name, value) = attribute.split_once('=')?;
            match name.trim() {
                // The key must come last.
                _ if key.is_some() => return None,
                "addr" if addr.is_none() => addr = Some(canonical(value)),
                "prefer-encrypt" => mutual = value.trim() == "mutual",
                "keydata" => {
                    let text: String = value.chars().filter(|c| !c.is_ascii_whitespace()).collect();
                    key = Some(B64.decode(text).ok()?);
                }
                // Meant to be ignored by those who don't know it.
                n if n.starts_with('_') => {}
                _ => return None,
            }
        }
        let header = Self { addr: addr.filter(|a| a.contains('@'))?, mutual, key: key? };
        packet::is_public_key(&header.key).then_some(header)
    }

    /// The field's value, folded. `None` if it would be too long, or the
    /// address can't be written in it.
    pub fn format(&self) -> Option<String> {
        if self.addr.contains(|c: char| c == ';' || c.is_whitespace() || c.is_control()) {
            return None;
        }
        let mut out = format!("addr={};", self.addr);
        if self.mutual {
            out.push_str(" prefer-encrypt=mutual;");
        }
        out.push_str(" keydata=");
        let data = B64.encode(&self.key);
        for line in data.as_bytes().chunks(76) {
            out.push_str("\r\n ");
            out.push_str(std::str::from_utf8(line).expect("base64 is ascii"));
        }
        // Including the name of the longer one of the two.
        (out.len() + "Autocrypt-Gossip: ".len() < MAX_HEADER_BYTES).then_some(out)
    }
}

/// The values of all fields called `name` in `part` of a message.
fn fields<'a>(msg: &'a Message<'_>, name: &str) -> impl Iterator<Item = String> + use<'a> {
    let name = name.to_ascii_lowercase();
    let raw = msg.raw_message.as_ref();
    msg.headers().iter().filter(move |h| h.name.as_str().eq_ignore_ascii_case(&name)).filter_map(move |h| {
        let value = raw.get(h.offset_start as usize..h.offset_end as usize)?;
        // Longer ones are invalid; don't copy them around.
        (value.len() <= MAX_HEADER_BYTES).then(|| String::from_utf8_lossy(value).into_owned())
    })
}

/// What a received message says about its sender.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sighting {
    /// Canonical.
    pub from: String,
    /// When it was sent, or `now` if that is unknown or in the future.
    pub date: i64,
    pub header: Option<Header>,
}

impl Sighting {
    /// From a received message, or just its header. `None` if it is to be
    /// ignored: automatic reports, and mail from several people.
    pub fn read(raw: &[u8], now: i64) -> Option<Self> {
        let msg = MessageParser::default().parse_headers(raw)?;
        let report = msg.content_type_is("multipart", "report");
        let senders: Vec<&str> = msg.from()?.iter().filter_map(|a| a.address()).collect();
        let [from] = senders.as_slice() else { return None };
        if report || !from.contains('@') {
            return None;
        }
        let from = canonical(from);
        let mut valid = fields(&msg, "Autocrypt").filter_map(|v| Header::parse(&v)).filter(|h| h.addr == from);
        let header = valid.next();
        // Several valid ones: none of them counts.
        let header = if valid.next().is_some() { None } else { header };
        let date = msg.date().map(|d| d.to_timestamp()).filter(|d| *d > 0).unwrap_or(now).min(now);
        Some(Self { from, date, header })
    }
}

trait ContentTypeIs {
    fn content_type_is(&self, main: &str, sub: &str) -> bool;
}

impl ContentTypeIs for Message<'_> {
    fn content_type_is(&self, main: &str, sub: &str) -> bool {
        use mail_parser::MimeHeaders;
        self.content_type().is_some_and(|c| {
            c.ctype().eq_ignore_ascii_case(main) && c.subtype().is_some_and(|s| s.eq_ignore_ascii_case(sub))
        })
    }
}

/// Keys of the other recipients from the encrypted part of a message.
/// `recipients`: the addresses in its To, Cc and Reply-To; others are ignored.
pub fn gossip(decrypted: &Message<'_>, recipients: &[String]) -> Vec<Header> {
    let allowed: Vec<String> = recipients.iter().map(|r| canonical(r)).collect();
    fields(decrypted, "Autocrypt-Gossip")
        .take(MAX_GOSSIP)
        .filter_map(|v| Header::parse(&v))
        .filter(|h| allowed.contains(&h.addr))
        .collect()
}

/// How sensible it is to encrypt to somebody.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Advice {
    /// No key.
    Disable,
    /// They may be unable to read it.
    Discourage,
    /// It works, but the user should ask for it.
    Available,
    /// Both sides want it.
    Encrypt,
}

/// The advice for one recipient who isn't in the user's own keyring, and the
/// key to use. `usable` tells whether a key can (still) be encrypted to;
/// `mutual`: the sender prefers encryption. Replies to encrypted mail are
/// always encrypted; that is up to the caller.
pub fn advise(peer: Option<&Peer>, mutual: bool, usable: impl Fn(&[u8]) -> bool) -> (Advice, Option<Vec<u8>>) {
    let Some(peer) = peer else { return (Advice::Disable, None) };
    if let Some(key) = peer.key.as_deref().filter(|k| usable(k)) {
        let stale = peer.last_seen - peer.key_seen > STALE_SECS;
        let advice = match (stale, mutual && peer.mutual) {
            (true, _) => Advice::Discourage,
            (false, false) => Advice::Available,
            (false, true) => Advice::Encrypt,
        };
        return (advice, Some(key.to_vec()));
    }
    match peer.gossip_key.as_deref().filter(|k| usable(k)) {
        Some(key) => (Advice::Discourage, Some(key.to_vec())),
        None => (Advice::Disable, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shaped like a key: a public key packet and a user id.
    pub(crate) fn key(id: u8) -> Vec<u8> {
        let mut k = vec![0xc6, 3, 4, id, 0];
        k.extend([0xcd, 2, b'm', b'e']);
        k
    }

    fn header(addr: &str, extra: &str, id: u8) -> String {
        format!("addr={addr}; {extra}keydata={}", B64.encode(key(id)))
    }

    #[test]
    fn addresses() {
        assert_eq!(canonical(" Ann.Example@EXAMPLE.org "), "ann.example@example.org");
        assert_eq!(canonical("Zoë@BÜCHER.example"), "zoë@xn--bcher-kva.example");
    }

    #[test]
    fn header_round_trip() {
        for mutual in [false, true] {
            let h = Header {
                addr: "ann@example.org".into(),
                mutual,
                key: [key(1), [0xcd, 2, b'm', b'e'].repeat(99)].concat(),
            };
            let text = h.format().unwrap();
            assert!(text.lines().all(|l| l.len() <= 78), "{text}");
            assert_eq!(Header::parse(&text), Some(h));
        }
        let h = Header { addr: "ann@example.org".into(), mutual: false, key: vec![0; 9000] };
        assert_eq!(h.format(), None);
        let h = Header { addr: "a;b@example.org".into(), mutual: false, key: key(1) };
        assert_eq!(h.format(), None);
    }

    #[test]
    fn header_validity() {
        let parse = |s: &str| Header::parse(s);
        assert!(parse(&header("a@x.org", "", 1)).is_some_and(|h| !h.mutual));
        assert!(parse(&header("a@x.org", "prefer-encrypt=mutual; ", 1)).is_some_and(|h| h.mutual));
        assert!(parse(&header("a@x.org", "prefer-encrypt=always; ", 1)).is_some_and(|h| !h.mutual));
        assert!(parse(&header("a@x.org", "_note=hi; ", 1)).is_some());
        // Unknown and not marked as optional.
        assert!(parse(&header("a@x.org", "note=hi; ", 1)).is_none());
        assert!(parse("addr=a@x.org").is_none());
        assert!(parse(&format!("keydata={}", B64.encode(key(1)))).is_none());
        // The key must be last, and be a public key.
        assert!(parse(&format!("keydata={}; addr=a@x.org", B64.encode(key(1)))).is_none());
        assert!(parse("addr=a@x.org; keydata=!!").is_none());
        assert!(parse(&format!("addr=a@x.org; keydata={}", B64.encode([0xc5, 3, 4, 1, 0]))).is_none());
        assert!(parse(&header("a@x.org", &"_x=y; ".repeat(2000), 1)).is_none());
    }

    #[test]
    fn sightings() {
        let mail =
            |head: &str| format!("From: Ann <ANN@x.org>\r\nDate: Mon, 5 Oct 2026 10:00:00 +0000\r\n{head}\r\nhi");
        let now = 1_800_000_000;
        let good = format!("Autocrypt: {}\r\n", header("ann@x.org", "", 1));
        let s = Sighting::read(mail(&good).as_bytes(), now).unwrap();
        assert_eq!((s.from.as_str(), s.date), ("ann@x.org", 1_791_194_400));
        assert_eq!(s.header.unwrap().key, key(1));
        // Sent "tomorrow": counts as now.
        assert_eq!(Sighting::read(mail(&good).as_bytes(), 1_700_000_000).unwrap().date, 1_700_000_000);

        let none = |head: &str| Sighting::read(mail(head).as_bytes(), now).unwrap().header.is_none();
        assert!(none(""));
        assert!(none(&format!("Autocrypt: {}\r\n", header("bob@x.org", "", 1))));
        // Two valid ones; an invalid one next to a valid one does no harm.
        assert!(none(&format!("{good}{good}")));
        assert!(!none(&format!("Autocrypt: addr=ann@x.org; new=1; keydata=AAAA\r\n{good}")));

        assert!(Sighting::read(mail("Content-Type: multipart/report; boundary=x\r\n").as_bytes(), now).is_none());
        assert!(Sighting::read(b"From: a@x.org, b@x.org\r\n\r\n", now).is_none());
        assert!(Sighting::read(b"Subject: x\r\n\r\n", now).is_none());
    }

    #[test]
    fn gossip_is_only_about_recipients() {
        let raw = format!(
            "Autocrypt-Gossip: {}\r\nAutocrypt-Gossip: {}\r\nContent-Type: text/plain\r\n\r\nhi",
            header("bob@x.org", "", 1),
            header("mallory@x.org", "", 2)
        );
        let msg = MessageParser::default().parse(raw.as_bytes()).unwrap();
        let found = gossip(&msg, &["Bob@x.org".into(), "carol@x.org".into()]);
        assert_eq!(found.iter().map(|h| h.addr.as_str()).collect::<Vec<_>>(), ["bob@x.org"]);
    }

    #[test]
    fn advice() {
        const DAY: i64 = 24 * 3600;
        let peer = Peer { last_seen: 100 * DAY, key_seen: 90 * DAY, key: Some(key(1)), ..Default::default() };
        let get = |p: &Peer, mutual| advise(Some(p), mutual, |k| k != key(9));
        assert_eq!(advise(None, true, |_| true), (Advice::Disable, None));
        assert_eq!(get(&Peer::default(), true), (Advice::Disable, None));
        assert_eq!(get(&peer, true), (Advice::Available, Some(key(1))));
        let mutual = Peer { mutual: true, ..peer.clone() };
        assert_eq!(get(&mutual, true).0, Advice::Encrypt);
        assert_eq!(get(&mutual, false).0, Advice::Available);
        // Wrote without a key for more than 35 days.
        let quiet = Peer { key_seen: 64 * DAY, ..mutual.clone() };
        assert_eq!(get(&quiet, true).0, Advice::Discourage);
        // Second-hand keys, and as a replacement for an unusable one.
        let gossip = Peer { gossip_key: Some(key(2)), key: None, ..mutual.clone() };
        assert_eq!(get(&gossip, true), (Advice::Discourage, Some(key(2))));
        let expired = Peer { gossip_key: Some(key(2)), key: Some(key(9)), ..mutual };
        assert_eq!(get(&expired, true), (Advice::Discourage, Some(key(2))));
        assert_eq!(get(&Peer { key: Some(key(9)), ..Default::default() }, true), (Advice::Disable, None));
    }
}
