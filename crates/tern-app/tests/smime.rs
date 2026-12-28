//! S/MIME through our own MIME writer and the renderer, with a throwaway CA.
//! Skipped when gpgsm isn't installed.

#[path = "../../tern-pgp/tests/common/mod.rs"]
mod common;

use common::{Party, ca_with};
use tern_app::compose::{self, Sender};
use tern_app::crypto::{Crypto, OwnKey};
use tern_app::render::{RenderOptions, Rendered, render};
use tern_app::{CryptoMethod, Draft, SignatureState, drafts};
use tern_core::Address;
use tern_pgp::Gpg;

fn crypto(p: &Party) -> Crypto {
    Crypto { gpg: Gpg::new("gpg").with_homedir(p.path()), gpgsm: p.gpgsm() }
}

fn sender(key: &str) -> Sender<'_> {
    Sender {
        from: Address { name: None, email: "me@example.org".into() },
        key: Some(key),
        encrypt_subject: false,
        autocrypt: None,
    }
}

fn draft(sign: bool, encrypt: bool) -> Draft {
    Draft {
        to: "bob@example.org".into(),
        subject: "Secret plans".into(),
        body: "Grüße! The plan is ready.\nFrom here on, it's secret.\n".into(),
        method: CryptoMethod::Smime,
        sign,
        encrypt,
        ..Default::default()
    }
}

async fn show(crypto: &Crypto, raw: &[u8], allow_remote: bool) -> Rendered {
    render(raw, &RenderOptions { crypto, allow_remote, url_base: "tern-msg:/a/1".into() }).await
}

fn message(content: &[u8]) -> Vec<u8> {
    [b"From: me@example.org\r\nSubject: s\r\nMIME-Version: 1.0\r\n", content].concat()
}

fn cms(kind: &str, data: &[u8]) -> Vec<u8> {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(data);
    format!("Content-Type: application/{kind}\r\nContent-Transfer-Encoding: base64\r\n\r\n{b64}\r\n").into_bytes()
}

#[tokio::test]
async fn sign_encrypt_render() {
    let Some(me) = Party::new() else { return };
    let ca = ca_with(&me, &[("Me", "me@example.org"), ("Bob", "bob@example.org")]);
    me.trust(&ca.ca_fpr);
    let (c, key) = (crypto(&me), ca.people[0].1.as_str());
    let build = async |d: Draft, encrypt_subject| {
        compose::build(&d, &Sender { encrypt_subject, ..sender(key) }, &c, &Default::default(), None).await
    };

    let signed = build(draft(true, false), true).await.unwrap().raw;
    let r = show(&c, &signed, false).await;
    assert_eq!(r.signature, SignatureState::Good, "{}", r.signature_text);
    assert_eq!(r.signature_text, "Good signature from Me <me@example.org>");
    assert!(r.text.contains("Grüße! The plan is ready.\n") && !r.encrypted && r.attachments.is_empty());
    assert_eq!(r.method, Some(CryptoMethod::Smime));
    let text = String::from_utf8(signed).unwrap();
    let r = show(&c, text.replace("plan is", "plan was").as_bytes(), false).await;
    assert_eq!(r.signature, SignatureState::Bad, "{}", r.signature_text);
    // Somebody else's valid certificate doesn't make them the sender.
    let r = show(&c, text.replace("From: me@", "From: boss@").as_bytes(), false).await;
    assert_eq!(r.signature, SignatureState::Warning, "{}", r.signature_text);
    assert!(r.signature_text.contains("for me@example.org, not for the sender boss@"), "{}", r.signature_text);

    for sign in [false, true] {
        let built = build(draft(sign, true), false).await.unwrap();
        let raw = String::from_utf8(built.raw).unwrap();
        assert!(raw.contains("application/pkcs7-mime") && !raw.contains("multipart") && !built.subject_hidden);
        assert!(tern_core::headers::parse_envelope(raw.as_bytes(), None).encrypted);
        let r = show(&c, raw.as_bytes(), false).await;
        assert!(r.encrypted && !r.decryption_failed && r.text.contains("plan is ready"), "{}", r.text);
        assert_eq!(r.signature, if sign { SignatureState::Good } else { SignatureState::None });
        let built = build(draft(sign, true), true).await.unwrap();
        assert!(built.subject_hidden && !String::from_utf8(built.raw.clone()).unwrap().contains("Secret plans"));
        let r = show(&c, &built.raw, false).await;
        assert!(r.subject == "Secret plans" && r.subject_decrypted);
    }

    let error = async |d: Draft| build(d, false).await.err().unwrap_or_default();
    assert!(error(Draft { bcc: "me@example.org".into(), ..draft(false, true) }).await.contains("Bcc"));
    assert!(error(Draft { to: "x@example.org".into(), ..draft(false, true) }).await.contains("x@example.org"));

    // The signed content inside the signature (Outlook's "opaque" format).
    let part = b"Content-Type: text/plain\r\n\r\nopaque text\r\n";
    let out = me.run(&["--sign", "--local-user", key], part);
    for kind in ["pkcs7-mime; smime-type=signed-data", "x-pkcs7-mime", "octet-stream; name=\"smime.p7m\""] {
        let r = show(&c, &message(&cms(kind, &out.stdout)), false).await;
        assert_eq!(r.signature, SignatureState::Good, "{kind}: {}", r.signature_text);
        assert!(r.text.contains("opaque text") && !r.encrypted, "{kind}");
    }

    // A draft for the user alone, though the recipient has no certificate.
    let d = Draft { to: "x@example.org".into(), encryption_required: true, ..draft(false, true) };
    let own = OwnKey { method: CryptoMethod::Smime, key: &format!("0x{key}") };
    let from = sender(key).from;
    let raw = drafts::build(&d, &from, &c, &Default::default(), None, Some(own)).await.unwrap();
    assert!(!String::from_utf8(raw.clone()).unwrap().contains("Secret plans"));
    assert_eq!(drafts::open(&raw, &c).await.unwrap().draft, d);
    let autosave = c.encrypt_to_self(b"text", own).await.unwrap();
    assert_eq!(c.decrypt_own(&autosave).await.unwrap(), b"text");
}

/// "EFAIL": CBC encryption doesn't reveal changes, so remote content could
/// carry the text away. Only a good signature inside allows loading it.
#[tokio::test]
async fn remote_content_in_malleable_mail() {
    let Some(me) = Party::new() else { return };
    let ca = ca_with(&me, &[("Me", "me@example.org")]);
    me.trust(&ca.ca_fpr);
    let (c, key) = (crypto(&me), ca.people[0].1.as_str());
    let html = b"Content-Type: text/html\r\n\r\n<img src=\"http://evil.example/x\">secret\r\n";
    let encrypt = |cipher: &str, content: &[u8]| {
        let out = me.run(&["--cipher-algo", cipher, "--encrypt", "--recipient", key], content);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        cms("pkcs7-mime", &out.stdout)
    };
    let loads = |r: &Rendered| r.html_doc.as_deref().unwrap().contains("http://evil.example");

    let r = show(&c, &message(&encrypt("AES", html)), true).await;
    assert!(r.encrypted && r.malleable && !loads(&r) && !r.remote_allowed && !r.has_remote_content);
    assert!(r.signature_text.contains("stays blocked"), "{}", r.signature_text);
    // Signed by whoever changed it: their certificate is valid, and theirs.
    let around = c.smime_sign(&encrypt("AES", html), key).await.unwrap();
    let r = show(&c, &message(&around), true).await;
    assert!(r.encrypted && !loads(&r) && r.signature == SignatureState::None, "{}", r.signature_text);

    let inside = c.smime_sign(html, key).await.unwrap();
    let r = show(&c, &message(&encrypt("AES", &inside)), true).await;
    assert!(r.signature == SignatureState::Good && loads(&r), "{}", r.signature_text);
}
