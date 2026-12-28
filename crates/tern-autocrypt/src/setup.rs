//! Autocrypt Setup Messages: the user's secret key, encrypted with a code only
//! shown on screen, sent to oneself to use it in another mail program.

use mail_parser::{Message, MimeHeaders, PartType};
use tern_pgp::packet;

use crate::canonical;

pub const SUBJECT: &str = "Autocrypt Setup Message";
pub const HEADER: &str = "Autocrypt-Setup-Message";
pub const VERSION: &str = "v1";
pub const CONTENT_TYPE: &str = "application/autocrypt-setup";

/// The first part of the message, for people.
pub const EXPLANATION: &str = "\
This message contains the key for reading your encrypted mail, to use it in another mail program.

To do so, open this message in the other program and enter the setup code that was shown when the message was created.

Without the code, nobody can use the key. Keep the message as a backup if you want, but don't store the code in your mail.
";

const DIGITS: usize = 36;

/// A setup code: 36 digits in groups of four. `random` fills a buffer.
pub fn new_code(mut random: impl FnMut(&mut [u8])) -> String {
    let mut digits = String::new();
    while digits.len() < DIGITS {
        let mut bytes = [0; 64];
        random(&mut bytes);
        // 250 and more would make some digits likelier than others.
        digits.extend(bytes.iter().filter(|b| **b < 250).map(|b| char::from(b'0' + b % 10)));
    }
    group(&digits[..DIGITS])
}

fn group(digits: &str) -> String {
    let groups: Vec<&str> = (0..DIGITS).step_by(4).map(|i| &digits[i..i + 4]).collect();
    groups.join("-")
}

/// The code as the user typed it: with 36 digits, dashes and spaces don't
/// matter.
pub fn clean_code(input: &str) -> String {
    let digits: String = input.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
    if digits.len() == DIGITS && digits.bytes().all(|b| b.is_ascii_digit()) {
        group(&digits)
    } else {
        input.trim().to_owned()
    }
}

/// Add header lines to an ASCII-armored block.
fn with_armor_headers(armored: &str, headers: &[(&str, &str)]) -> String {
    let (begin, rest) = armored.split_once('\n').unwrap_or((armored, ""));
    let headers: String = headers.iter().map(|(name, value)| format!("{name}: {value}\n")).collect();
    format!("{}\n{headers}{rest}", begin.trim_end())
}

/// What gets encrypted: the armored secret key, saying what the user prefers.
pub fn payload(secret_key: &str, mutual: bool) -> String {
    with_armor_headers(secret_key, &[("Autocrypt-Prefer-Encrypt", if mutual { "mutual" } else { "nopreference" })])
}

/// The content of the message's second part, from the armored encrypted
/// [`payload`].
pub fn attachment(encrypted: &str, code: &str) -> String {
    let armored =
        with_armor_headers(encrypted, &[("Passphrase-Format", "numeric9x4"), ("Passphrase-Begin", &code[..2])]);
    let hint = "This is the Autocrypt Setup File used to transfer your key to another mail program. \
                You can decrypt it with the setup code.";
    format!("<html><body>\n<p>{hint}</p>\n<pre>\n{}\n</pre></body></html>\n", armored.trim_end())
}

/// A setup message found in the mailbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupMessage {
    /// The encrypted key, armored.
    pub encrypted: String,
    /// How the code begins, if the message says so.
    pub code_begins: String,
}

/// `armored`'s header fields and data. Only the first block counts, and what
/// is around it is ignored.
fn armor_block<'a>(text: &'a str, kind: &str) -> Option<(&'a str, Vec<(&'a str, &'a str)>)> {
    let (begin, end) = (format!("-----BEGIN {kind}-----"), format!("-----END {kind}-----"));
    let start = text.find(&begin)?;
    let len = text[start..].find(&end)? + end.len();
    let block = &text[start..start + len];
    let headers = block.lines().skip(1).map_while(|l| l.split_once(": ")).map(|(n, v)| (n, v.trim())).collect();
    Some((block, headers))
}

/// Is this a setup message for `account`? `None` if not, `Err` if it is one
/// that can't be used.
pub fn read(msg: &Message<'_>, account: &str) -> Option<Result<SetupMessage, &'static str>> {
    let version = msg.header_raw(HEADER)?;
    if version.trim() != VERSION {
        return None;
    }
    let is_own = |a: Option<&mail_parser::Address<'_>>| {
        let all: Vec<&str> = a.into_iter().flat_map(|a| a.iter()).filter_map(|a| a.address()).collect();
        matches!(all.as_slice(), [one] if canonical(one) == canonical(account))
    };
    // Somebody else's doesn't concern this account.
    if !is_own(msg.from()) || !is_own(msg.to()) {
        return None;
    }
    Some(parse(msg).ok_or("this setup message is damaged"))
}

fn parse(msg: &Message<'_>) -> Option<SetupMessage> {
    let part = msg.parts.iter().find(|p| {
        p.content_type().is_some_and(|c| {
            format!("{}/{}", c.ctype(), c.subtype().unwrap_or_default()).eq_ignore_ascii_case(CONTENT_TYPE)
        })
    })?;
    if matches!(part.body, PartType::Multipart(_)) {
        return None;
    }
    let text = String::from_utf8_lossy(part.contents()).replace("\r\n", "\n");
    let (block, headers) = armor_block(&text, "PGP MESSAGE")?;
    // gpg would also "decrypt" what was encrypted to the user's key, by
    // anybody. This must be opened by the code.
    if !packet::is_password_encrypted(&packet::dearmor(block)?) {
        return None;
    }
    let begins = headers.iter().find(|(n, _)| *n == "Passphrase-Begin").map(|(_, v)| *v).unwrap_or_default();
    Some(SetupMessage {
        encrypted: format!("{block}\n"),
        code_begins: begins.chars().filter(char::is_ascii_digit).take(4).collect(),
    })
}

/// The armored secret key from a decrypted [`payload`], and what the other
/// program preferred.
pub fn open_payload(decrypted: &[u8]) -> Option<(String, Option<bool>)> {
    let text = String::from_utf8_lossy(decrypted).replace("\r\n", "\n");
    let (block, headers) = armor_block(&text, "PGP PRIVATE KEY BLOCK")?;
    if !text.trim_start().starts_with(block) || !packet::is_secret_key(&packet::dearmor(block)?) {
        return None;
    }
    let prefer = headers.iter().find(|(n, _)| *n == "Autocrypt-Prefer-Encrypt").map(|(_, v)| *v == "mutual");
    Some((format!("{block}\n"), prefer))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(raw: &[u8], account: &str) -> Option<Result<SetupMessage, &'static str>> {
        super::read(&mail_parser::MessageParser::default().parse(raw).unwrap(), account)
    }

    #[test]
    fn codes() {
        let mut n = 0u8;
        let code = new_code(|b| {
            b.fill_with(|| {
                n = n.wrapping_add(7);
                n
            })
        });
        assert_eq!(code.len(), 44);
        assert!(code.split('-').count() == 9 && code.split('-').all(|g| g.len() == 4), "{code}");
        assert_eq!(clean_code(&code.replace('-', " ")), code);
        assert_eq!(clean_code(&format!(" {} \n", code.replace('-', ""))), code);
        assert_eq!(clean_code(" correct horse "), "correct horse");
        // Not a digit in the ASCII sense.
        assert_eq!(clean_code(&"٣".repeat(18)), "٣".repeat(18));
    }

    // Symmetric-key encrypted session key and encrypted data packets.
    const LOCKED: &str = "-----BEGIN PGP MESSAGE-----\n\nwwEE0gEB\n-----END PGP MESSAGE-----\n";

    fn message(attachment: &str) -> String {
        format!(
            "From: me@x.org\r\nTo: Me <ME@x.org>\r\nAutocrypt-Setup-Message: v1\r\nMIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nhello\r\n\
             --b\r\nContent-Type: application/autocrypt-setup\r\n\r\n{attachment}\r\n--b--\r\n"
        )
    }

    #[test]
    fn finding_setup_messages() {
        let text = message(&attachment(LOCKED, "1742-0185"));
        let found = read(text.as_bytes(), "me@x.org").unwrap().unwrap();
        assert_eq!(found.code_begins, "17");
        assert!(found.encrypted.starts_with("-----BEGIN PGP MESSAGE-----\nPassphrase-Format: numeric9x4\n"));
        assert!(found.encrypted.ends_with("-----END PGP MESSAGE-----\n"));

        assert!(read(text.as_bytes(), "you@x.org").is_none());
        assert!(read(text.replace("From: me", "From: mallory").as_bytes(), "me@x.org").is_none());
        assert!(read(text.replace(": v1", ": v2").as_bytes(), "me@x.org").is_none());
        assert!(read(message("nothing").as_bytes(), "me@x.org").unwrap().is_err());
        // Encrypted to a key (tag 1) instead of with the code.
        let to_key = LOCKED.replace("wwEE", "wQEE");
        assert!(read(message(&attachment(&to_key, "17")).as_bytes(), "me@x.org").unwrap().is_err());
    }

    #[test]
    fn payloads() {
        // A secret key packet.
        let key = "-----BEGIN PGP PRIVATE KEY BLOCK-----\n\nxQEE\n-----END PGP PRIVATE KEY BLOCK-----\n";
        for mutual in [true, false] {
            let text = payload(key, mutual) + "junk after it";
            let (block, prefer) = open_payload(text.as_bytes()).unwrap();
            assert_eq!(prefer, Some(mutual));
            assert!(!block.contains("junk"));
        }
        assert_eq!(open_payload(key.as_bytes()).unwrap().1, None);
        assert!(open_payload(format!("hello {key}").as_bytes()).is_none());
        // A public key.
        assert!(open_payload(key.replace("xQEE", "xgEE").as_bytes()).is_none());
    }
}
