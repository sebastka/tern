//! OpenPGP and S/MIME side by side: the choice for a message, and what both
//! can do.

use tern_pgp::smime::{CmsKind, Gpgsm, cms_kind};
use tern_pgp::{Gpg, PgpError};
use tern_smtp::mime;

use crate::types::CryptoMethod;

/// The configured programs.
#[derive(Debug, Clone)]
pub struct Crypto {
    pub gpg: Gpg,
    pub gpgsm: Gpgsm,
}

impl From<Gpg> for Crypto {
    fn from(gpg: Gpg) -> Self {
        Self { gpg, gpgsm: Gpgsm::new("gpgsm") }
    }
}

/// One of the user's own keys: a fingerprint, or a key id for OpenPGP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnKey<'a> {
    pub method: CryptoMethod,
    pub key: &'a str,
}

/// gpgsm takes a fingerprint without `0x` only.
pub(crate) fn cert_id(key: &str) -> &str {
    key.strip_prefix("0x").or_else(|| key.strip_prefix("0X")).unwrap_or(key)
}

impl Crypto {
    /// The addresses without a usable key or certificate in the local keyring.
    pub async fn without_key(&self, method: CryptoMethod, emails: &[String]) -> Result<Vec<String>, PgpError> {
        match method {
            CryptoMethod::OpenPgp => self.gpg.without_local_key(emails).await,
            CryptoMethod::Smime => self.gpgsm.without_cert(emails).await,
        }
    }

    /// Encrypt for the user alone.
    pub async fn encrypt_to_self(&self, data: &[u8], to: OwnKey<'_>) -> Result<Vec<u8>, PgpError> {
        match to.method {
            CryptoMethod::OpenPgp => self.gpg.encrypt(data, &[], &[], None, Some(to.key)).await,
            CryptoMethod::Smime => self.gpgsm.encrypt(data, &[cert_id(to.key).to_owned()]).await,
        }
    }

    /// Decrypt what [`Self::encrypt_to_self`] returned.
    pub async fn decrypt_own(&self, data: &[u8]) -> Result<Vec<u8>, PgpError> {
        match cms_kind(data) {
            Some(_) => self.gpgsm.decrypt(data).await,
            None => Ok(self.gpg.decrypt(data).await?.plaintext),
        }
    }

    /// A content entity encrypted for the user alone.
    pub async fn entity_to_self(&self, content: &[u8], to: OwnKey<'_>) -> Result<Vec<u8>, PgpError> {
        let data = self.encrypt_to_self(content, to).await?;
        Ok(match to.method {
            CryptoMethod::OpenPgp => mime::encrypted_entity(&data),
            CryptoMethod::Smime => cms_entity(&data),
        })
    }

    pub async fn smime_sign(&self, content: &[u8], key: &str) -> Result<Vec<u8>, PgpError> {
        let (sig, micalg) = self.gpgsm.sign_detached(content, cert_id(key)).await?;
        Ok(mime::smime_signed_entity(content, &sig, micalg))
    }

    /// Encrypt a content entity to `recipients` (addresses) and `own`.
    pub async fn smime_encrypt(
        &self,
        content: &[u8],
        recipients: &[String],
        own: Option<&str>,
    ) -> Result<Vec<u8>, PgpError> {
        let mut certs = self.gpgsm.resolve_recipients(recipients).await?;
        certs.extend(own.map(|k| cert_id(k).to_ascii_uppercase()));
        certs.sort();
        certs.dedup();
        Ok(cms_entity(&self.gpgsm.encrypt(content, &certs).await?))
    }
}

fn cms_entity(cms: &[u8]) -> Vec<u8> {
    mime::smime_encrypted_entity(cms, cms_kind(cms) == Some(CmsKind::AuthEnveloped))
}
