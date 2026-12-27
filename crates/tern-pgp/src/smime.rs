//! S/MIME through the system `gpgsm` binary (ARCHITECTURE.md §11).
//!
//! Left to itself, `gpgsm --verify` does things that opening a message must
//! not do: it asks whether to trust an unknown root certificate (even with
//! `--batch`), and fetches revocation lists from addresses in the sender's
//! certificate, which tells the sender that the message was read. So all but
//! signing and decrypting runs with `--pinentry-mode error`, and nothing uses
//! the network unless [`Gpgsm::with_crl_checks`] allows it.
//!
//! `--pinentry-mode loopback` must never be used: gpgsm then marks every
//! unknown root certificate as trusted without asking.

use std::path::PathBuf;

use crate::{Output, PgpError, Result, Signature, Status, run_program, signature_from_status, write_temp};

/// What a CMS object (the content of a `pkcs7-mime` part) is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmsKind {
    Signed,
    /// Encrypted, without protection against changes (CBC).
    Enveloped,
    /// Encrypted and protected against changes (GCM).
    AuthEnveloped,
}

/// The kind of a DER or BER encoded CMS object, from the object identifier
/// it starts with. MIME parameters aren't reliable: `smime-type` is optional.
pub fn cms_kind(data: &[u8]) -> Option<CmsKind> {
    // SEQUENCE, its length (1 to 5 bytes), OBJECT IDENTIFIER.
    if data.first() != Some(&0x30) {
        return None;
    }
    let length = data.get(1)?;
    let skip = if *length > 0x80 { usize::from(length & 0x7f) } else { 0 };
    let oid = data.get(2 + skip..)?;
    let is = |id: &[u8]| oid.starts_with(id);
    if is(b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x07\x02") {
        Some(CmsKind::Signed)
    } else if is(b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x07\x03") {
        Some(CmsKind::Enveloped)
    } else if is(b"\x06\x0b\x2a\x86\x48\x86\xf7\x0d\x01\x09\x10\x01\x17") {
        Some(CmsKind::AuthEnveloped)
    } else {
        None
    }
}

/// Result of checking an S/MIME signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertSignature {
    /// `user_id` is the certificate's subject, readable.
    pub signature: Signature,
    /// The addresses the certificate was issued for, in lower case. A good
    /// signature says nothing about the sender unless theirs is among them.
    pub emails: Vec<String>,
    /// Why the certificate of a good signature isn't trusted.
    pub untrusted: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CertInfo {
    pub fingerprint: String,
    pub subject: String,
    /// In lower case.
    pub emails: Vec<String>,
    /// gpgsm's validity letter; empty if it wasn't checked.
    pub validity: String,
    pub can_sign: bool,
    pub can_encrypt: bool,
    pub has_secret: bool,
    /// `yyyymmddThhmmss`
    created: String,
}

impl CertInfo {
    /// Issued by a trusted authority, not expired and not revoked.
    pub fn is_valid(&self) -> bool {
        matches!(self.validity.as_str(), "f" | "u")
    }
}

/// Undo the escaping of `--with-colons` (`\x3a` for a colon).
fn unescape(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let code = (b[i] == b'\\' && b.get(i + 1) == Some(&b'x'))
            .then(|| s.get(i + 2..i + 4).and_then(|h| u8::from_str_radix(h, 16).ok()))
            .flatten();
        out.push(code.unwrap_or(b[i]));
        i += if code.is_some() { 4 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The common name in a subject, as listings (`CN=Ann,O=X`) or signatures
/// (`/CN=Ann/O=X`) write it; the whole subject if there is none.
fn common_name(subject: &str) -> String {
    let (sep, s) = match subject.strip_prefix('/') {
        Some(s) => ('/', s),
        None => (',', subject),
    };
    s.split(sep).find_map(|p| p.strip_prefix("CN=")).unwrap_or(subject).to_owned()
}

/// Parse `gpgsm --with-colons` certificate listings.
pub fn parse_certs(colons: &str) -> Vec<CertInfo> {
    let mut certs: Vec<CertInfo> = Vec::new();
    for line in colons.lines() {
        let f: Vec<&str> = line.split(':').collect();
        let field = |i: usize| f.get(i).copied().unwrap_or("");
        match field(0) {
            kind @ ("crt" | "crs") => {
                // Lower case: this certificate's own capabilities.
                certs.push(CertInfo {
                    validity: field(1).to_owned(),
                    can_sign: field(11).contains('s'),
                    can_encrypt: field(11).contains('e'),
                    has_secret: kind == "crs",
                    created: field(5).to_owned(),
                    ..Default::default()
                });
            }
            "fpr" => {
                if let Some(c) = certs.last_mut() {
                    c.fingerprint = field(9).to_owned();
                }
            }
            "uid" => {
                let Some(c) = certs.last_mut() else { continue };
                let id = unescape(field(9));
                match id.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
                    Some(email) => c.emails.push(email.to_ascii_lowercase()),
                    None if c.subject.is_empty() => c.subject = id,
                    None => {}
                }
            }
            _ => {}
        }
    }
    certs
}

/// The certificate to encrypt to `address` with: valid, and the newest.
fn cert_for<'a>(certs: &'a [CertInfo], address: &str) -> Option<&'a CertInfo> {
    let address = address.to_ascii_lowercase();
    certs
        .iter()
        .filter(|c| c.is_valid() && c.can_encrypt && c.emails.contains(&address))
        .max_by(|a, b| a.created.cmp(&b.created))
}

/// What's wrong with a certificate configured as an account's own
/// (`smime.key`). `certs` is the validated listing for the configured
/// fingerprint. Empty if it is fine.
pub fn own_cert_problems(certs: &[CertInfo], key: &str, email: &str) -> Vec<String> {
    let cert = match certs {
        [] => return vec!["not found in the gpgsm keyring".into()],
        [cert] => cert,
        many => return vec![format!("matches {} certificates; use the full 40-digit fingerprint", many.len())],
    };
    let mut problems = Vec::new();
    match cert.validity.as_str() {
        "f" | "u" => {}
        "e" => problems.push("the certificate has expired".into()),
        "r" => problems.push("the certificate is revoked".into()),
        _ => problems.push(format!(
            "gpgsm doesn't trust the certificate: import its issuer's certificates (gpgsm --import), then run \
             `gpgsm --with-validation --list-keys {key}` in a terminal to be asked about the root certificate"
        )),
    }
    if !cert.emails.contains(&email.to_ascii_lowercase()) {
        problems.push(format!(
            "was not issued for {email} (but for: {}); is this the certificate of another account?",
            if cert.emails.is_empty() { "no address".to_owned() } else { cert.emails.join(", ") }
        ));
    }
    if !cert.has_secret {
        problems.push("no secret key for it here: encrypted mail can't be read, nor mail signed".into());
    }
    if !cert.can_encrypt {
        problems.push("is not meant for encryption: encrypted mail can't include your own copy".into());
    }
    if !cert.can_sign {
        problems.push("is not meant for signing".into());
    }
    problems
}

/// Why gpgsm doesn't trust a certificate, from the error code in `TRUST_*`
/// (libgpg-error).
fn trust_problem(status: &[Status]) -> Option<String> {
    let s = status.iter().find(|s| s.keyword.starts_with("TRUST_"))?;
    if matches!(s.keyword.as_str(), "TRUST_FULLY" | "TRUST_ULTIMATE") {
        return None;
    }
    Some(match s.args.first().map(String::as_str) {
        Some("94") => "the certificate is revoked".into(),
        Some("95") => "no revocation list is available for the certificate".into(),
        Some("98") => "the certificate's root authority is not marked as trusted".into(),
        Some("101") => "the certificate has expired".into(),
        Some("185") => "the certificate's issuer is unknown".into(),
        _ => "the certificate is not trusted".into(),
    })
}

/// Whether a program run may ask the user something (PIN, passphrase).
#[derive(Clone, Copy, PartialEq)]
enum Ask {
    Never,
    May,
}

#[derive(Debug, Clone)]
pub struct Gpgsm {
    program: String,
    /// Optional `--homedir` (tests).
    homedir: Option<PathBuf>,
    crl_checks: bool,
}

impl Gpgsm {
    pub fn new(program: impl Into<String>) -> Self {
        Self { program: program.into(), homedir: None, crl_checks: false }
    }

    pub fn with_homedir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.homedir = Some(dir.into());
        self
    }

    /// Check revocation lists when verifying and encrypting. This contacts
    /// servers named in the certificates.
    pub fn with_crl_checks(mut self, enabled: bool) -> Self {
        self.crl_checks = enabled;
        self
    }

    async fn run(&self, ask: Ask, network: bool, args: &[&str], input: &[u8]) -> Result<Output> {
        let mut all = Vec::new();
        if ask == Ask::Never {
            all.extend(["--pinentry-mode", "error"]);
        }
        if !network {
            all.extend(["--disable-dirmngr", "--disable-crl-checks"]);
        }
        all.extend(args);
        run_program(&self.program, self.homedir.as_deref(), &all, input).await
    }

    /// What gpgsm says, without certificate dumps.
    fn reason(out: &Output) -> String {
        let lines = out.stderr_text.lines().filter(|l| !l.contains("DBG:"));
        let text = lines.map(|l| l.strip_prefix("gpgsm: ").unwrap_or(l)).collect::<Vec<_>>().join("\n");
        if text.is_empty() { "unknown error".into() } else { text }
    }

    fn failed(out: &Output) -> PgpError {
        PgpError::Smime(Self::reason(out))
    }

    /// Decrypt a CMS object. Whether it was protected against changes is
    /// known from its [`cms_kind`].
    pub async fn decrypt(&self, cms: &[u8]) -> Result<Vec<u8>> {
        let out = self.run(Ask::May, false, &["--decrypt"], cms).await?;
        // DECRYPTION_OKAY is missing for GCM. The exit code is reliable: it
        // is an error for any change to the ciphertext or its tag.
        if !out.ok || out.status.iter().any(|s| s.keyword == "DECRYPTION_FAILED") {
            let mut reason = Self::reason(&out);
            if cms_kind(cms) == Some(CmsKind::AuthEnveloped) && reason.contains("error getting IV") {
                reason = format!(
                    "gpgsm can't read AES-GCM as other programs write it (RFC 5084). Ask the sender to use \
                     AES-CBC.\n\n{reason}"
                );
            }
            return Err(PgpError::Decrypt(reason));
        }
        Ok(out.stdout)
    }

    async fn checked(&self, out: &Output) -> CertSignature {
        let Some(mut signature) = signature_from_status(&out.status) else {
            return CertSignature {
                signature: Signature::Error(out.stderr_text.lines().next().unwrap_or("no signature found").to_owned()),
                emails: Vec::new(),
                untrusted: None,
            };
        };
        let mut emails = Vec::new();
        if let Signature::Good { fingerprint, user_id, .. } | Signature::Problem { fingerprint, user_id, .. } =
            &mut signature
        {
            // gpgsm keeps the certificates of messages it verified.
            if let Ok(o) = self.run(Ask::Never, false, &["--list-keys", fingerprint], &[]).await
                && let [cert] = parse_certs(&String::from_utf8_lossy(&o.stdout)).as_slice()
            {
                emails = cert.emails.clone();
            }
            *user_id = common_name(user_id);
        } else if let Signature::Bad { user_id, .. } = &mut signature {
            *user_id = common_name(user_id);
        }
        // The exit code covers everything that can be wrong.
        let untrusted = if signature.is_good() {
            trust_problem(&out.status).or_else(|| (!out.ok).then(|| "the certificate is not trusted".into()))
        } else {
            None
        };
        CertSignature { signature, emails, untrusted }
    }

    /// Verify a detached signature over `data`.
    pub async fn verify_detached(&self, data: &[u8], signature: &[u8]) -> Result<CertSignature> {
        let sig = write_temp(signature)?;
        let path = sig.path().to_string_lossy();
        let out = self.run(Ask::Never, self.crl_checks, &["--verify", &path, "-"], data).await?;
        Ok(self.checked(&out).await)
    }

    /// Verify a signed CMS object that contains the content. The content is
    /// returned even if the signature is bad.
    pub async fn verify_opaque(&self, cms: &[u8]) -> Result<(Vec<u8>, CertSignature)> {
        let out = self.run(Ask::Never, self.crl_checks, &["--output", "-", "--verify", "-"], cms).await?;
        let sig = self.checked(&out).await;
        Ok((out.stdout, sig))
    }

    /// Detached signature (DER), and the name of the hash algorithm for
    /// `micalg`.
    pub async fn sign_detached(&self, data: &[u8], key: &str) -> Result<(Vec<u8>, &'static str)> {
        let out = self.run(Ask::May, self.crl_checks, &["--detach-sign", "--local-user", key], data).await?;
        // SIG_CREATED <type> <pk algo> <hash algo> ...
        let hash = out.status.iter().find(|s| s.keyword == "SIG_CREATED").and_then(|s| s.args.get(2));
        let micalg = match hash.map(String::as_str) {
            Some("8") => "sha-256",
            Some("9") => "sha-384",
            Some("10") => "sha-512",
            Some(_) => "unknown",
            None => return Err(Self::failed(&out)),
        };
        if !out.ok {
            return Err(Self::failed(&out));
        }
        Ok((out.stdout, micalg))
    }

    /// Encrypt (DER) to certificates given by fingerprint. gpgsm refuses
    /// certificates it doesn't trust: unlike OpenPGP keys, they arrive in the
    /// keyring with every signed message, whoever sent it.
    ///
    /// Always AES-256-CBC: gpgsm's default, GCM, isn't encoded as RFC 5084
    /// says, and only gpgsm can read it (seen with 2.5.25).
    pub async fn encrypt(&self, data: &[u8], recipients: &[String]) -> Result<Vec<u8>> {
        let mut args = vec!["--cipher-algo", "AES256", "--encrypt"];
        for r in recipients {
            args.extend(["--recipient", r]);
        }
        let out = self.run(Ask::Never, self.crl_checks, &args, data).await?;
        // With an unusable recipient, gpgsm may still encrypt to the others.
        if !out.ok || out.stdout.is_empty() || out.status.iter().any(|s| s.keyword == "INV_RECP") {
            return Err(Self::failed(&out));
        }
        Ok(out.stdout)
    }

    /// Certificates matching `patterns`, validated. Never uses the network,
    /// so that a composer can ask while the user types.
    async fn certs(&self, patterns: &[String]) -> Result<Vec<CertInfo>> {
        let mut args = vec!["--with-validation", "--list-keys"];
        args.extend(patterns.iter().map(String::as_str));
        let out = self.run(Ask::Never, false, &args, &[]).await?;
        Ok(parse_certs(&String::from_utf8_lossy(&out.stdout)))
    }

    /// For each address, the fingerprint of its certificate, if any.
    async fn find(&self, addresses: &[String]) -> Result<Vec<(String, Option<String>)>> {
        if addresses.is_empty() {
            return Ok(Vec::new());
        }
        let patterns: Vec<String> = addresses.iter().map(|a| format!("<{a}>")).collect();
        let certs = self.certs(&patterns).await?;
        Ok(addresses.iter().map(|a| (a.clone(), cert_for(&certs, a).map(|c| c.fingerprint.clone()))).collect())
    }

    /// The addresses without a valid certificate for encryption.
    pub async fn without_cert(&self, addresses: &[String]) -> Result<Vec<String>> {
        Ok(self.find(addresses).await?.into_iter().filter(|(_, c)| c.is_none()).map(|(a, _)| a).collect())
    }

    /// For each address, the fingerprint of a certificate to encrypt to.
    pub async fn resolve_recipients(&self, addresses: &[String]) -> Result<Vec<String>> {
        let found = self.find(addresses).await?;
        let missing: Vec<&str> = found.iter().filter(|(_, c)| c.is_none()).map(|(a, _)| a.as_str()).collect();
        if !missing.is_empty() {
            return Err(PgpError::MissingCerts(missing.join(", ")));
        }
        Ok(found.into_iter().filter_map(|(_, c)| c).collect())
    }

    /// Check the account's own certificate, see [`own_cert_problems`].
    /// `Err` only if gpgsm can't be run at all.
    pub async fn check_own_cert(&self, key: &str, email: &str) -> Result<Vec<String>> {
        let mut certs = Vec::new();
        for list in ["--list-secret-keys", "--list-keys"] {
            let out = self.run(Ask::Never, false, &["--with-validation", list, key], &[]).await?;
            certs = parse_certs(&String::from_utf8_lossy(&out.stdout));
            if !certs.is_empty() {
                break;
            }
        }
        Ok(own_cert_problems(&certs, key, email))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTING: &str = "crs:f:2048:1:D01BC8D34D5C92AE:20261227T205950:20390101T000000:22CE9E49::CN=Test CA::esES:::::::\n\
fpr:::::::::F47B4D8F163BC52CBA5C93C1D01BC8D34D5C92AE:::2120CAFF915FCF8162D385F4732AD2126F54B47A:\n\
fp2:::::::::588CD1FA6AF2::::\n\
uid:f::::::::CN=Me\\x3a Example,O=Org:::\n\
uid:f::::::::<Me@example.org>::\n";

    #[test]
    fn cms_kinds() {
        let oid = b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x07\x03rest";
        for head in [&b"\x30\x80"[..], b"\x30\x20", b"\x30\x82\x01\x00", b"\x30\x84\x00\x00\x01\x00"] {
            assert_eq!(cms_kind(&[head, oid].concat()), Some(CmsKind::Enveloped), "{head:?}");
        }
        assert_eq!(cms_kind(b""), None);
        assert_eq!(cms_kind(b"\x30\xff"), None);
        assert_eq!(cms_kind(b"\x30\x03\x02\x01\x00"), None);
        assert_eq!(cms_kind(b"hello"), None);
    }

    #[test]
    fn listing() {
        let certs = parse_certs(LISTING);
        assert_eq!(certs.len(), 1);
        let c = &certs[0];
        assert_eq!(c.fingerprint, "F47B4D8F163BC52CBA5C93C1D01BC8D34D5C92AE");
        assert_eq!(
            (c.subject.as_str(), c.emails.as_slice()),
            ("CN=Me: Example,O=Org", &["me@example.org".to_owned()][..])
        );
        assert!(c.is_valid() && c.can_sign && c.can_encrypt && c.has_secret);
        assert_eq!(common_name(&c.subject), "Me: Example");
        assert_eq!(common_name("/CN=Ann/EMail=ann@example.org"), "Ann");
        assert_eq!(common_name("/O=Org"), "/O=Org");
    }

    #[test]
    fn recipients() {
        let mut certs = parse_certs(&LISTING.repeat(2));
        certs[1].fingerprint = "NEWER".into();
        certs[1].created = "20270101T000000".into();
        assert_eq!(cert_for(&certs, "ME@example.org").unwrap().fingerprint, "NEWER");
        // Anybody can put an untrusted certificate for any address there.
        for validity in ["n", "", "e", "r", "i"] {
            certs[1].validity = validity.into();
            assert_ne!(cert_for(&certs, "me@example.org").unwrap().fingerprint, "NEWER");
        }
        certs[0].can_encrypt = false;
        assert!(cert_for(&certs, "me@example.org").is_none());
        assert!(cert_for(&certs, "e@example.org").is_none());
    }

    #[test]
    fn own_cert() {
        let certs = parse_certs(LISTING);
        let problems = |c: &[CertInfo], email| own_cert_problems(c, "F47B", email);
        assert!(problems(&certs, "Me@Example.org").is_empty());
        assert!(problems(&certs, "other@example.org")[0].contains("not issued for other@example.org"));
        assert!(problems(&[], "me@example.org")[0].contains("not found"));
        assert!(problems(&parse_certs(&LISTING.repeat(2)), "me@example.org")[0].contains("matches 2"));
        let public = parse_certs(&LISTING.replacen("crs:f:", "crt:n:", 1));
        let p = problems(&public, "me@example.org");
        assert!(p.len() == 2 && p[0].contains("doesn't trust") && p[1].contains("no secret key"), "{p:?}");
    }
}
