//! The outline of OpenPGP data (RFC 9580 §4): which packets it consists of.
//! Only to tell what something is before it is given to gpg, or stored.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;

const SESSION_KEY_BY_PASSWORD: u8 = 3;
const SECRET_KEY: u8 = 5;
const PUBLIC_KEY: u8 = 6;
const SECRET_SUBKEY: u8 = 7;
const SIGNATURE: u8 = 2;
const MARKER: u8 = 10;
const TRUST: u8 = 12;
const USER_ID: u8 = 13;
const PUBLIC_SUBKEY: u8 = 14;
const USER_ATTRIBUTE: u8 = 17;
const ENCRYPTED: u8 = 18;
const PADDING: u8 = 21;

/// Tag and body of each packet; for data in several pieces, only the first
/// piece. `None` if the data doesn't consist of whole packets.
fn packets(mut data: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    fn take<'a>(data: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        let (a, b) = data.split_at_checked(n)?;
        *data = b;
        Some(a)
    }
    let number = |b: &[u8]| b.iter().fold(0usize, |n, b| n << 8 | usize::from(*b));
    let mut out = Vec::new();
    while !data.is_empty() {
        let head = take(&mut data, 1)?[0];
        if head & 0x80 == 0 {
            return None;
        }
        if head & 0x40 == 0 {
            // Old format; type 3 (until the end) isn't used for keys.
            let len = number(take(&mut data, 1 << (head & 3)).filter(|_| head & 3 != 3)?);
            out.push((head >> 2 & 0xf, take(&mut data, len)?));
            continue;
        }
        let mut first = None;
        loop {
            let (len, partial) = match take(&mut data, 1)?[0] {
                l @ 0..=191 => (usize::from(l), false),
                l @ 192..=223 => (((usize::from(l) - 192) << 8) + usize::from(take(&mut data, 1)?[0]) + 192, false),
                l @ 224..=254 => (1 << (l & 0x1f), true),
                255 => (number(take(&mut data, 4)?), false),
            };
            let body = take(&mut data, len)?;
            first.get_or_insert(body);
            if !partial {
                break;
            }
        }
        out.push((head & 0x3f, first?));
    }
    Some(out)
}

fn is_key(data: &[u8], primary: u8, subkey: u8) -> bool {
    let Some(packets) = packets(data) else { return false };
    let rest = [subkey, SIGNATURE, USER_ID, USER_ATTRIBUTE, TRUST, MARKER, PADDING];
    packets.first().is_some_and(|(tag, _)| *tag == primary) && packets[1..].iter().all(|(tag, _)| rest.contains(tag))
}

/// Exactly one public key (binary), with nothing secret in it.
pub fn is_public_key(data: &[u8]) -> bool {
    is_key(data, PUBLIC_KEY, PUBLIC_SUBKEY)
}

/// Exactly one secret key (binary).
pub fn is_secret_key(data: &[u8]) -> bool {
    is_key(data, SECRET_KEY, SECRET_SUBKEY)
}

/// Encrypted with a password only, and protected against changes.
pub fn is_password_encrypted(data: &[u8]) -> bool {
    packets(data).is_some_and(|p| matches!(p.as_slice(), [(SESSION_KEY_BY_PASSWORD, _), (ENCRYPTED, _)]))
}

/// Does the secret key (binary) need a passphrase? `None` if that can't be
/// told.
pub fn needs_passphrase(secret_key: &[u8]) -> Option<bool> {
    let packets = packets(secret_key)?;
    let mut keys = packets.iter().filter(|(tag, _)| [SECRET_KEY, SECRET_SUBKEY].contains(tag)).peekable();
    keys.peek()?;
    keys.try_fold(false, |any, (_, body)| Some(any | (*body.get(public_part(body)?)? != 0)))
}

/// Length of the public key in a secret key packet. What follows tells how the
/// secret part is protected; 0 means not at all.
fn public_part(body: &[u8]) -> Option<usize> {
    // Version, creation time, algorithm.
    let (version, algorithm) = (*body.first()?, *body.get(5)?);
    if version != 4 {
        return None;
    }
    let mut at = 6;
    let mpi = |at: usize| {
        let bits = u16::from_be_bytes([*body.get(at)?, *body.get(at + 1)?]);
        Some(at + 2 + usize::from(bits).div_ceil(8))
    };
    let counted = |at: usize| Some(at + 1 + usize::from(*body.get(at)?));
    let mpis = match algorithm {
        1..=3 => 2, // RSA
        16 => 3,    // Elgamal
        17 => 4,    // DSA
        18 | 19 | 22 => {
            // ECDH, ECDSA, EdDSA: the curve comes first.
            at = counted(at)?;
            1
        }
        25 | 27 => return Some(at + 32), // X25519, Ed25519
        26 => return Some(at + 56),      // X448
        28 => return Some(at + 57),      // Ed448
        _ => return None,
    };
    for _ in 0..mpis {
        at = mpi(at)?;
    }
    if algorithm == 18 { counted(at) } else { Some(at) }
}

/// The data in an ASCII-armored block. The checksum isn't compared.
pub fn dearmor(block: &str) -> Option<Vec<u8>> {
    let mut lines = block.lines().map(str::trim_end);
    lines.find(|l| l.starts_with("-----BEGIN PGP "))?;
    // Header fields end with an empty line.
    lines.find(|l| l.is_empty())?;
    let text: String = lines.take_while(|l| !l.starts_with("-----END PGP ") && !is_checksum(l)).collect();
    B64.decode(text).ok()
}

fn is_checksum(line: &str) -> bool {
    line.len() == 5 && line.starts_with('=')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outlines() {
        // Old and new format, one with a two-byte length.
        let mut key = vec![0x98, 2, 4, 0];
        key.extend([0xcd, 192, 0]);
        key.extend([b'x'; 192]);
        key.extend([0x88, 1, 0]);
        assert_eq!(packets(&key).unwrap().iter().map(|p| p.0).collect::<Vec<_>>(), [6, 13, 2]);
        assert!(is_public_key(&key) && !is_secret_key(&key));
        assert!(!is_public_key(&key[..key.len() - 1]));
        // Two keys, and one with a secret subkey.
        assert!(!is_public_key(&key.repeat(2)));
        assert!(!is_public_key(&[&key[..], &[0xc7, 1, 0]].concat()));
        assert!(!is_public_key(b"") && !is_public_key(b"hello"));

        assert!(is_password_encrypted(&[0xc3, 1, 4, 0xd2, 225, 1, 2, 1, 3]));
        assert!(!is_password_encrypted(&[0xc1, 1, 4, 0xd2, 1, 1]));
        assert!(!is_password_encrypted(&[0xc1, 1, 4, 0xc3, 1, 4, 0xd2, 1, 1]));
        // Lengths beyond the end.
        for bad in [&[0xc6, 255, 255, 255, 255, 255][..], &[0xc6], &[0x9a, 1], &[0xd2, 254]] {
            assert!(packets(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn passphrases() {
        // Ed25519 as gpg writes it: curve, then a number of 9 bits here.
        let packet = |tag: u8, usage: u8| {
            let body = [4, 0, 0, 0, 0, 22, 2, 0x2b, 6, 0, 9, 1, 2, usage, 7, 7];
            [&[0xc0 | tag, body.len() as u8][..], &body].concat()
        };
        assert_eq!(needs_passphrase(&packet(5, 0)), Some(false));
        assert_eq!(needs_passphrase(&packet(5, 254)), Some(true));
        assert_eq!(needs_passphrase(&[packet(5, 0), packet(7, 254)].concat()), Some(true));
        assert_eq!(needs_passphrase(&packet(6, 0)), None);
        assert_eq!(needs_passphrase(&[0xc5, 2, 4, 0]), None);
    }

    #[test]
    fn armor() {
        let text =
            "-----BEGIN PGP MESSAGE-----\r\nComment: x\r\n\r\naGVs\r\nbG8=\r\n=abcd\r\n-----END PGP MESSAGE-----";
        assert_eq!(dearmor(text).unwrap(), b"hello");
        assert_eq!(dearmor("hello"), None);
    }
}
