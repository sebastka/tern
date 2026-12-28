//! Round trips through a real `gpg` with a throwaway keyring. Skipped when
//! gpg isn't installed.

use std::process::Command;

use tern_pgp::{Gpg, PgpError, Recipient, Signature, packet};

fn setup() -> Option<(tempfile::TempDir, Gpg, String)> {
    Command::new("gpg").arg("--version").output().ok()?;
    let home = tempfile::Builder::new().prefix("tg").tempdir_in("/tmp").ok()?;
    let ok = Command::new("gpg")
        .args(["--homedir"])
        .arg(home.path())
        .args(["--batch", "--pinentry-mode", "loopback", "--passphrase", ""])
        .args(["--quick-gen-key", "Test User <test@example.org>", "default", "default", "never"])
        .output()
        .ok()?
        .status
        .success();
    assert!(ok, "key generation failed");
    let gpg = Gpg::new("gpg").with_homedir(home.path());
    Some((home, gpg, "test@example.org".into()))
}

fn kill_agent(home: &tempfile::TempDir) {
    let _ = Command::new("gpgconf").arg("--homedir").arg(home.path()).args(["--kill", "all"]).output();
}

#[tokio::test]
async fn sign_verify_encrypt_decrypt() {
    let Some((home, gpg, me)) = setup() else { return };

    let keys = gpg.keys_for(&me).await.unwrap();
    assert_eq!(keys.len(), 1);
    assert!(keys[0].can_encrypt);
    let fpr = keys[0].fingerprint.clone();
    assert_eq!(gpg.resolve_recipients(std::slice::from_ref(&me)).await.unwrap(), vec![fpr.clone()]);
    match gpg.resolve_recipients(&["nobody@example.org".into()]).await {
        Err(PgpError::MissingKeys(m)) => assert_eq!(m, "nobody@example.org"),
        other => panic!("{other:?}"),
    }

    let data = b"Content-Type: text/plain\r\n\r\nhello\r\n";
    let sig = gpg.sign_detached(data, &fpr).await.unwrap();
    assert!(sig.starts_with(b"-----BEGIN PGP SIGNATURE-----"));
    let v = gpg.verify_detached(data, &sig).await.unwrap();
    assert!(v.is_good(), "{v:?}");
    let v = gpg.verify_detached(b"tampered", &sig).await.unwrap();
    assert!(matches!(v, Signature::Bad { .. }), "{v:?}");

    let ct = gpg.encrypt(data, &[Recipient::Keyring(fpr.clone())], &[], Some(&fpr), None).await.unwrap();
    assert!(ct.starts_with(b"-----BEGIN PGP MESSAGE-----"));
    let d = gpg.decrypt(&ct).await.unwrap();
    assert_eq!(d.plaintext, data);
    assert!(d.signature.as_ref().is_some_and(Signature::is_good), "{:?}", d.signature);

    let ct = gpg.encrypt(b"x", &[], &[Recipient::Keyring(fpr.clone())], None, None).await.unwrap();
    assert!(gpg.decrypt(&ct).await.unwrap().signature.is_none());
    assert!(matches!(gpg.decrypt(b"garbage").await, Err(PgpError::Decrypt(_))));

    kill_agent(&home);
}

/// A keyring of its own, with a key made by [`Gpg::create_key`].
async fn person(user_id: &str) -> Option<(tempfile::TempDir, Gpg, String)> {
    Command::new("gpg").arg("--version").output().ok()?;
    let home = tempfile::Builder::new().prefix("tg").tempdir_in("/tmp").ok()?;
    let gpg = Gpg::new("gpg").with_homedir(home.path());
    let key = gpg.create_key(user_id).await.unwrap();
    Some((home, gpg, key))
}

/// As with Autocrypt: both only have the other's key as data, and neither
/// keyring changes.
#[tokio::test]
async fn keys_that_are_not_in_the_keyring() {
    let Some((ann_home, ann, ann_key)) = person("Ann <ann@example.org>").await else { return };
    let (bob_home, bob, bob_key) = person("<bob@example.org>").await.unwrap();
    let ann_public = ann.export_minimal(&ann_key, "ann@example.org", true).await.unwrap();
    let bob_public = bob.export_minimal(&bob_key, "bob@example.org", true).await.unwrap();
    assert!(packet::is_public_key(&ann_public) && ann_public.len() < 1000, "{}", ann_public.len());
    assert!(bob.is_usable(&ann_public).await.unwrap());
    assert!(!bob.is_usable(b"garbage").await.unwrap());
    assert!(!bob.is_usable(&[&ann_public[..], &bob_public].concat()).await.unwrap());

    let to_bob = [Recipient::Key(bob_public.clone())];
    for (to, hidden) in [(&to_bob[..], &[][..]), (&[], &to_bob[..])] {
        let ct = ann.encrypt(b"hello", to, hidden, Some(&ann_key), Some(&ann_key)).await.unwrap();
        let d = bob.decrypt(&ct).await.unwrap();
        assert!(d.plaintext == b"hello" && matches!(d.signature, Some(Signature::UnknownKey { .. })));
        let with_key = bob.clone().with_peer_key(ann_public.clone());
        let d = with_key.decrypt(&ct).await.unwrap();
        assert_eq!(d.signature, Some(Signature::Peer { fingerprint: ann_key.clone() }));
        // Her own keyring knows better than the key that came along.
        let d = ann.clone().with_peer_key(ann_public.clone()).decrypt(&ct).await.unwrap();
        assert!(d.signature.is_some_and(|s| s.is_good()));
    }
    let sig = ann.sign_detached(b"data", &ann_key).await.unwrap();
    let with_key = bob.clone().with_peer_key(ann_public.clone());
    assert!(matches!(with_key.verify_detached(b"data", &sig).await.unwrap(), Signature::Peer { .. }));
    assert!(matches!(with_key.verify_detached(b"Data", &sig).await.unwrap(), Signature::Bad { .. }));
    // Somebody else's key doesn't help.
    let other = bob.clone().with_peer_key(bob_public);
    assert!(matches!(other.verify_detached(b"data", &sig).await.unwrap(), Signature::UnknownKey { .. }));

    assert_eq!(bob.find_recipient("ann@example.org").await.unwrap(), None);
    assert_eq!(ann.find_recipient("bob@example.org").await.unwrap(), None);
    assert!(ann.encrypt(b"x", &[Recipient::Key(b"garbage".to_vec())], &[], None, Some(&ann_key)).await.is_err());
    kill_agent(&ann_home);
    kill_agent(&bob_home);
}

/// Only what is needed is in the exported key.
#[tokio::test]
async fn minimal_export() {
    let Some((home, gpg, key)) = person("Ann <ann@example.org>").await else { return };
    let run = |args: &[&str]| {
        let out = Command::new("gpg")
            .arg("--homedir")
            .arg(home.path())
            .args(["--batch", "--pinentry-mode", "loopback", "--passphrase", ""])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    };
    run(&["--quick-add-uid", &key, "Ann <ann@work.example>"]);
    run(&["--quick-add-key", &key, "ed25519", "auth", "never"]);
    run(&["--quick-add-key", &key, "cv25519", "encr", "never"]);
    let full = run(&["--export", &key]);
    let small = gpg.export_minimal(&key, "Ann@Example.org", true).await.unwrap();
    assert!(small.len() * 3 < full.len() * 2, "{} of {}", small.len(), full.len());
    let has = |data: &[u8], text: &str| data.windows(text.len()).any(|w| w == text.as_bytes());
    assert!(has(&small, "ann@example.org") && !has(&small, "work.example"));
    // No user id for the address: all of them stay, a key needs one.
    let any = gpg.export_minimal(&key, "ann@other.example", true).await.unwrap();
    assert!(has(&any, "work.example"));
    kill_agent(&home);
}

/// The way of a key to another computer.
#[tokio::test]
async fn moving_a_secret_key() {
    let Some((old_home, old, key)) = person("<ann@example.org>").await else { return };
    let new_home = tempfile::Builder::new().prefix("tg").tempdir_in("/tmp").unwrap();
    let new = Gpg::new("gpg").with_homedir(new_home.path());

    let secret = old.export_secret(&key, "ann@example.org").await.unwrap();
    let code = "1742-0185-6197-1303-7016-8412-3581-4441-0597";
    let locked = old.encrypt_with_password(secret.as_bytes(), code).await.unwrap();
    assert!(packet::is_password_encrypted(&packet::dearmor(&locked).unwrap()));
    assert!(new.decrypt_with_password(locked.as_bytes(), "1742").await.is_err());
    let opened = new.decrypt_with_password(locked.as_bytes(), code).await.unwrap();
    assert_eq!(opened, secret.as_bytes());
    assert_eq!(new.import_secret(&secret).await.unwrap(), key);
    // Importing it again is not an error.
    assert_eq!(new.import_secret(&secret).await.unwrap(), key);
    let ct = old.encrypt(b"hello", &[], &[], None, Some(&key)).await.unwrap();
    assert_eq!(new.decrypt(&ct).await.unwrap().plaintext, b"hello");
    // A public key is not enough.
    let public = Command::new("gpg").arg("--homedir").arg(old_home.path()).args(["--armor", "--export"]).output();
    assert!(new.import_secret(&String::from_utf8(public.unwrap().stdout).unwrap()).await.is_err());
    kill_agent(&old_home);
    kill_agent(&new_home);
}

#[tokio::test]
async fn keys_with_a_passphrase_are_not_copied() {
    let Some((home, gpg, _)) = setup() else { return };
    let made = Command::new("gpg")
        .arg("--homedir")
        .arg(home.path())
        .args(["--batch", "--pinentry-mode", "loopback", "--passphrase", "secret"])
        .args(["--quick-gen-key", "Locked <locked@example.org>", "default", "default", "never"])
        .output()
        .unwrap();
    assert!(made.status.success());
    let key = gpg.find_recipient("locked@example.org").await.unwrap().unwrap();
    let e = gpg.export_secret(&key, "locked@example.org").await.unwrap_err().to_string();
    assert!(e.contains("has a passphrase"), "{e}");
    kill_agent(&home);
}
