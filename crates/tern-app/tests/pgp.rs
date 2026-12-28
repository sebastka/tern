//! PGP/MIME round trip through our own MIME writer and the renderer, with a
//! throwaway gpg keyring. Skipped when gpg isn't installed.

use std::process::Command;

use tern_app::compose::{self, Sender};
use tern_app::crypto::{Crypto, OwnKey};
use tern_app::render::{RenderOptions, render};
use tern_app::{CryptoMethod, Draft, SignatureState, drafts};
use tern_core::Address;
use tern_pgp::Gpg;

fn keyring() -> Option<(tempfile::TempDir, Gpg, String)> {
    Command::new("gpg").arg("--version").output().ok()?;
    let home = tempfile::Builder::new().prefix("tp").tempdir_in("/tmp").ok()?;
    let ok = Command::new("gpg")
        .arg("--homedir")
        .arg(home.path())
        .args(["--batch", "--pinentry-mode", "loopback", "--passphrase", ""])
        .args(["--quick-gen-key", "Me <me@example.org>", "default", "default", "never"])
        .output()
        .ok()?
        .status
        .success();
    assert!(ok);
    let gpg = Gpg::new("gpg").with_homedir(home.path());
    let out =
        Command::new("gpg").arg("--homedir").arg(home.path()).args(["--with-colons", "--list-keys"]).output().ok()?;
    let fpr =
        String::from_utf8_lossy(&out.stdout).lines().find(|l| l.starts_with("fpr:"))?.split(':').nth(9)?.to_owned();
    Some((home, gpg, fpr))
}

async fn roundtrip(gpg: &Gpg, key: &str, sign: bool, encrypt: bool) -> tern_app::render::Rendered {
    let sender = Sender {
        from: Address { name: Some("Me".into()), email: "me@example.org".into() },
        key: Some(key),
        encrypt_subject: true,
        autocrypt: None,
    };
    let draft = Draft {
        to: "me@example.org".into(),
        subject: "Secret plans".into(),
        body: "Grüße! The plan is ready.\nFrom here on, it's secret.\n".into(),
        sign,
        encrypt,
        ..Default::default()
    };
    let built = compose::build(&draft, &sender, &gpg.clone().into(), &Default::default(), None).await.unwrap();
    let raw = String::from_utf8(built.raw.clone()).unwrap();
    if encrypt {
        assert!(raw.contains("multipart/encrypted") && !raw.contains("plan is ready"));
        assert!(raw.contains("Subject: [...]") && !raw.contains("Secret plans") && built.subject_hidden);
    } else if sign {
        assert!(raw.contains("multipart/signed"));
    }
    let opts =
        RenderOptions { crypto: &Crypto::from(gpg.clone()), allow_remote: false, url_base: "tern-msg:/a/1".into() };
    render(&built.raw, &opts).await
}

#[tokio::test]
async fn sign_encrypt_render() {
    let Some((home, gpg, fpr)) = keyring() else { return };

    let r = roundtrip(&gpg, &fpr, true, false).await;
    assert_eq!(r.signature, SignatureState::Good, "{}", r.signature_text);
    assert!(r.text.contains("Grüße! The plan is ready."), "{}", r.text);
    assert!(r.text.contains("From here on"), "{}", r.text);
    assert!(!r.encrypted);

    assert!(r.subject == "Secret plans" && !r.subject_decrypted);

    let r = roundtrip(&gpg, &fpr, false, true).await;
    assert!(r.encrypted && !r.decryption_failed);
    assert!(r.subject == "Secret plans" && r.subject_decrypted);
    assert_eq!(r.signature, SignatureState::None);
    assert!(r.text.contains("plan is ready"));

    let r = roundtrip(&gpg, &fpr, true, true).await;
    assert!(r.encrypted);
    assert_eq!(r.signature, SignatureState::Good, "{}", r.signature_text);

    // Tampering with a signed message is detected.
    let sender = Sender {
        from: Address { name: None, email: "me@example.org".into() },
        key: Some(&fpr),
        encrypt_subject: true,
        autocrypt: None,
    };
    let draft = Draft {
        to: "me@example.org".into(),
        subject: "s".into(),
        body: "original".into(),
        sign: true,
        ..Default::default()
    };
    let built = compose::build(&draft, &sender, &gpg.clone().into(), &Default::default(), None).await.unwrap();
    let tampered = String::from_utf8(built.raw).unwrap().replace("original", "forged!!");
    let opts =
        RenderOptions { crypto: &Crypto::from(gpg.clone()), allow_remote: false, url_base: "tern-msg:/a/1".into() };
    let r = render(tampered.as_bytes(), &opts).await;
    assert_eq!(r.signature, SignatureState::Bad, "{}", r.signature_text);

    let _ = Command::new("gpgconf").arg("--homedir").arg(home.path()).args(["--kill", "all"]).output();
}

/// The subject stays outside if the user wants that, except for replies to
/// encrypted mail. A subject inside counts only if marked as protected, and
/// only in an encrypted message.
#[tokio::test]
async fn subject_protection() {
    let Some((home, gpg, fpr)) = keyring() else { return };
    let sender = Sender {
        from: Address { name: None, email: "me@example.org".into() },
        key: Some(&fpr),
        encrypt_subject: false,
        autocrypt: None,
    };
    let mut draft = Draft {
        to: "me@example.org".into(),
        subject: "Secret plans".into(),
        body: "text".into(),
        encrypt: true,
        ..Default::default()
    };
    let built = compose::build(&draft, &sender, &gpg.clone().into(), &Default::default(), None).await.unwrap();
    assert!(!built.subject_hidden && String::from_utf8(built.raw).unwrap().contains("Subject: Secret plans"));
    draft.encryption_required = true;
    let built = compose::build(&draft, &sender, &gpg.clone().into(), &Default::default(), None).await.unwrap();
    assert!(built.subject_hidden && !String::from_utf8(built.raw).unwrap().contains("Secret plans"));

    let opts =
        RenderOptions { crypto: &Crypto::from(gpg.clone()), allow_remote: false, url_base: "tern-msg:/a/1".into() };
    let fields = "From: a@example.org\r\nSubject: outside\r\nMIME-Version: 1.0\r\n";
    for (params, expected) in [("; hp=\"cipher\"", "inside"), ("; protected-headers=v1", "inside"), ("", "outside")] {
        let content = format!("Subject: inside\r\nContent-Type: text/plain{params}\r\n\r\nx\r\n");
        let armored = gpg.encrypt(content.as_bytes(), &[], &[], None, Some(&fpr)).await.unwrap();
        let mut raw = fields.as_bytes().to_vec();
        raw.extend(tern_smtp::mime::encrypted_entity(&armored));
        assert_eq!(render(&raw, &opts).await.subject, expected, "{params}");
        // Not encrypted: anybody could have changed it on the way.
        let sig = gpg.sign_detached(content.as_bytes(), &fpr).await.unwrap();
        let mut raw = fields.as_bytes().to_vec();
        raw.extend(tern_smtp::mime::signed_entity(content.as_bytes(), &sig));
        assert_eq!(render(&raw, &opts).await.subject, "outside", "{params}");
    }
    let _ = Command::new("gpgconf").arg("--homedir").arg(home.path()).args(["--kill", "all"]).output();
}

/// A draft encrypted to the user's own key comes back unchanged.
#[tokio::test]
async fn encrypted_draft_roundtrip() {
    let Some((home, gpg, fpr)) = keyring() else { return };
    let from = Address { name: None, email: "me@example.org".into() };
    let draft = Draft {
        to: "nokey@example.net".into(),
        subject: "Secret plans".into(),
        body: "Grüße! The plan is ready. \n".into(),
        encrypt: true,
        encryption_required: true,
        ..Default::default()
    };
    let raw = drafts::build(
        &draft,
        &from,
        &gpg.clone().into(),
        &Default::default(),
        None,
        Some(OwnKey { method: CryptoMethod::OpenPgp, key: &fpr }),
    )
    .await
    .unwrap();
    let text = String::from_utf8(raw.clone()).unwrap();
    assert!(!text.contains("plan is ready") && !text.contains("Secret plans"));
    let opened = drafts::open(&raw, &gpg.clone().into()).await.unwrap();
    assert!(opened.was_encrypted);
    assert_eq!(opened.draft, draft);
    let _ = Command::new("gpgconf").arg("--homedir").arg(home.path()).args(["--kill", "all"]).output();
}

/// A person with their own keyring, like a real sender or recipient: only
/// their own secret key, plus the public keys they imported.
struct Party {
    home: tempfile::TempDir,
    email: String,
    fpr: String,
}

impl Party {
    fn new(name: &str, email: &str) -> Option<Self> {
        Command::new("gpg").arg("--version").output().ok()?;
        let home = tempfile::Builder::new().prefix("tq").tempdir_in("/tmp").ok()?;
        let ok = Command::new("gpg")
            .arg("--homedir")
            .arg(home.path())
            .args(["--batch", "--pinentry-mode", "loopback", "--passphrase", ""])
            .args(["--quick-gen-key", &format!("{name} <{email}>"), "default", "default", "never"])
            .output()
            .ok()?
            .status
            .success();
        assert!(ok, "key generation failed for {email}");
        let out = Command::new("gpg")
            .arg("--homedir")
            .arg(home.path())
            .args(["--with-colons", "--list-keys"])
            .output()
            .ok()?;
        let fpr =
            String::from_utf8_lossy(&out.stdout).lines().find(|l| l.starts_with("fpr:"))?.split(':').nth(9)?.to_owned();
        Some(Self { home, email: email.into(), fpr })
    }

    fn gpg(&self) -> Gpg {
        Gpg::new("gpg").with_homedir(self.home.path())
    }

    /// Import `other`'s public key (only the public part).
    fn knows(&self, other: &Party) {
        let public = Command::new("gpg")
            .arg("--homedir")
            .arg(other.home.path())
            .args(["--batch", "--export", &other.fpr])
            .output()
            .unwrap()
            .stdout;
        assert!(!public.is_empty());
        let mut child = Command::new("gpg")
            .arg("--homedir")
            .arg(self.home.path())
            .args(["--batch", "--import"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), &public).unwrap();
        assert!(child.wait().unwrap().success());
    }

    fn has_secret_of(&self, other: &Party) -> bool {
        Command::new("gpg")
            .arg("--homedir")
            .arg(self.home.path())
            .args(["--batch", "--list-secret-keys", &other.fpr])
            .output()
            .unwrap()
            .status
            .success()
    }
}

impl Drop for Party {
    fn drop(&mut self) {
        let _ = Command::new("gpgconf").arg("--homedir").arg(self.home.path()).args(["--kill", "all"]).output();
    }
}

/// Alice (sender) encrypts to Bob (recipient) with Tern; each opens the
/// message with only their own keyring, as on two different machines.
#[tokio::test]
async fn recipient_with_own_keyring_can_decrypt() {
    let (Some(alice), Some(bob), Some(carol)) = (
        Party::new("Alice", "alice@example.org"),
        Party::new("Bob", "bob@example.org"),
        Party::new("Carol", "carol@example.org"),
    ) else {
        return;
    };
    alice.knows(&bob);
    alice.knows(&carol);
    bob.knows(&alice);
    carol.knows(&alice);
    // Separate keyrings: nobody holds anyone else's secret key.
    assert!(!alice.has_secret_of(&bob) && !bob.has_secret_of(&alice) && !carol.has_secret_of(&bob));

    for (sign, wkd) in [(false, false), (true, false), (true, true)] {
        // The sender's settings as in tern.toml (`[gpg] wkd_lookup`).
        let alice_gpg = alice.gpg().with_wkd(wkd);
        let sender = Sender {
            from: Address { name: Some("Alice".into()), email: alice.email.clone() },
            key: Some(&alice.fpr),
            encrypt_subject: true,
            autocrypt: None,
        };
        let draft = Draft {
            to: format!("Bob <{}>", bob.email),
            bcc: carol.email.clone(),
            subject: "Secret plans".into(),
            body: "The plan is ready.\n".into(),
            sign,
            encrypt: true,
            ..Default::default()
        };
        let built =
            compose::build(&draft, &sender, &alice_gpg.clone().into(), &Default::default(), None).await.unwrap();
        let case = format!("sign={sign} wkd={wkd}");

        for (who, party) in [("recipient Bob", &bob), ("Bcc Carol", &carol), ("sender Alice", &alice)] {
            let gpg = party.gpg();
            let opts = RenderOptions {
                crypto: &Crypto::from(gpg.clone()),
                allow_remote: false,
                url_base: "tern-msg:/a/1".into(),
            };
            let r = render(&built.raw, &opts).await;
            assert!(r.encrypted, "{case}: {who}: not encrypted");
            assert!(!r.decryption_failed, "{case}: {who} cannot decrypt: {}", r.text);
            assert!(r.text.contains("The plan is ready."), "{case}: {who}: {}", r.text);
            if sign {
                // A valid signature; only Alice trusts her own key fully, so the
                // others get "valid, but not certified".
                let expected = if std::ptr::eq(party, &alice) { SignatureState::Good } else { SignatureState::Warning };
                assert_eq!(r.signature, expected, "{case}: {who}: {}", r.signature_text);
            }
        }
    }
}
