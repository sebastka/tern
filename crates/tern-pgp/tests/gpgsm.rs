//! S/MIME with a real `gpgsm` and a throwaway CA. Skipped without gpgsm.

mod common;

use common::{Party, ca_with};
use tern_pgp::smime::{CmsKind, cms_kind};
use tern_pgp::{PgpError, Signature};

#[tokio::test]
async fn sign_verify_encrypt_decrypt() {
    let Some(me) = Party::new() else { return };
    let ca = ca_with(&me, &[("Me", "me@example.org"), ("Bob", "bob@example.org")]);
    me.trust(&ca.ca_fpr);
    let (sm, fpr) = (me.gpgsm(), ca.people[0].1.clone());
    assert_eq!(sm.check_own_cert(&fpr, "me@example.org").await.unwrap(), Vec::<String>::new());

    let data = b"Content-Type: text/plain\r\n\r\nhello\r\n";
    let (sig, micalg) = sm.sign_detached(data, &fpr).await.unwrap();
    assert_eq!((cms_kind(&sig), micalg), (Some(CmsKind::Signed), "sha-256"));
    let v = sm.verify_detached(data, &sig).await.unwrap();
    assert!(v.signature.is_good() && v.untrusted.is_none(), "{v:?}");
    assert_eq!(v.emails, ["me@example.org"]);
    assert!(matches!(&v.signature, Signature::Good { user_id, .. } if user_id == "Me"));
    let v = sm.verify_detached(b"tampered", &sig).await.unwrap();
    assert!(matches!(v.signature, Signature::Bad { .. }), "{v:?}");

    let addresses = ["me@example.org".to_owned(), "BOB@example.org".into(), "no@example.org".into()];
    assert_eq!(sm.without_cert(&addresses).await.unwrap(), ["no@example.org"]);
    assert!(matches!(sm.resolve_recipients(&addresses).await, Err(PgpError::MissingCerts(m)) if m == "no@example.org"));
    let to = sm.resolve_recipients(&addresses[..2]).await.unwrap();
    assert_eq!(to, [fpr.clone(), ca.people[1].1.clone()]);

    let cms = sm.encrypt(data, &to).await.unwrap();
    // Not gpgsm's own GCM format, which nobody else can read.
    assert_eq!(cms_kind(&cms), Some(CmsKind::Enveloped));
    assert_eq!(sm.decrypt(&cms).await.unwrap(), data);
    let mut cms = me.run(&["--cipher-algo", "AES256.GCM", "--encrypt", "--recipient", &fpr], data).stdout;
    if cms_kind(&cms) == Some(CmsKind::AuthEnveloped) {
        assert_eq!(sm.decrypt(&cms).await.unwrap(), data);
        // In the tag, whichever way the end is encoded.
        let n = cms.len() - 14;
        cms[n] ^= 1;
        assert!(matches!(sm.decrypt(&cms).await, Err(PgpError::Decrypt(_))));
    }
    assert!(matches!(sm.decrypt(b"garbage").await, Err(PgpError::Decrypt(_))));
}

/// Looking at a stranger's message must not change what is trusted, nor
/// allow encrypting to the certificate that came with it.
#[tokio::test]
async fn untrusted_certificates() {
    let (Some(stranger), Some(me)) = (Party::new(), Party::new()) else { return };
    let ca = ca_with(&stranger, &[("Boss", "boss@example.org")]);
    stranger.trust(&ca.ca_fpr);
    let (sig, _) = stranger.gpgsm().sign_detached(b"hi", &ca.people[0].1).await.unwrap();

    let sm = me.gpgsm();
    for import_ca in [false, true] {
        if import_ca {
            me.import(&ca.ca);
        }
        let v = sm.verify_detached(b"hi", &sig).await.unwrap();
        assert!(v.signature.is_good() && v.untrusted.is_some(), "{v:?}");
        // The certificate is in the keyring now, but of no use.
        assert_eq!(sm.without_cert(&["boss@example.org".into()]).await.unwrap(), ["boss@example.org"]);
        assert!(matches!(sm.encrypt(b"x", &[ca.people[0].1.clone()]).await, Err(PgpError::Smime(_))));
    }
    assert!(!me.asked().exists(), "the user was asked to trust a certificate");
    let trusted = std::fs::read_to_string(me.path().join("trustlist.txt")).unwrap_or_default();
    assert!(!trusted.contains(&ca.ca_fpr), "{trusted}");
    let problems = sm.check_own_cert(&ca.people[0].1, "boss@example.org").await.unwrap();
    assert_eq!(problems.len(), 2, "{problems:?}");
}
