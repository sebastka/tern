//! OpenPGP through the system `gpg` binary, and S/MIME through `gpgsm`
//! ([`smime`]) (ARCHITECTURE.md §11).
//!
//! Every invocation uses `--batch --no-tty --status-fd 2 --with-colons` and
//! only the machine-readable `[GNUPG:]` status lines are interpreted. The
//! user's keyring, gpg-agent, smartcards and pinentry are used as configured.
//! Plaintext only ever lives in memory: it goes through pipes, never files.

pub mod packet;
pub mod smime;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tracing::debug;

#[derive(Debug, thiserror::Error)]
pub enum PgpError {
    #[error("cannot run {0}: {1}")]
    Spawn(String, std::io::Error),
    #[error("gpg failed: {0}")]
    Failed(String),
    #[error("no public key usable for encryption to: {0}")]
    MissingKeys(String),
    #[error("gpgsm failed: {0}")]
    Smime(String),
    #[error("no valid S/MIME certificate for: {0}")]
    MissingCerts(String),
    #[error("decryption failed: {0}")]
    Decrypt(String),
    /// Unlike `Decrypt`, it may work another time.
    #[error("decryption failed: {0}")]
    KeyRefused(String),
    #[error("{0} returned more than {MAX_OUTPUT_MB} MB: too large for a message")]
    TooLarge(String),
}

/// A small message can be decompressed to any size.
const MAX_OUTPUT_MB: u64 = 256;

pub type Result<T> = std::result::Result<T, PgpError>;

/// Trust level of a valid signature's key, from the `TRUST_*` status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    Undefined,
    Never,
    Marginal,
    Full,
    Ultimate,
}

/// Result of checking one signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signature {
    Good {
        fingerprint: String,
        user_id: String,
        trust: Trust,
    },
    /// Correct, with the key given through [`Gpg::with_peer_key`]: nobody
    /// checked whose it is, so what it says about itself isn't repeated.
    Peer {
        fingerprint: String,
    },
    /// Cryptographically correct, but the key or signature expired, or the
    /// key was revoked.
    Problem {
        fingerprint: String,
        user_id: String,
        reason: String,
    },
    Bad {
        key_id: String,
        user_id: String,
    },
    /// We don't have the public key.
    UnknownKey {
        key_id: String,
    },
    Error(String),
}

impl Signature {
    pub fn is_good(&self) -> bool {
        matches!(self, Self::Good { .. })
    }
}

#[derive(Debug, Clone)]
pub struct Decrypted {
    pub plaintext: Vec<u8>,
    /// Present when the message was also signed.
    pub signature: Option<Signature>,
}

/// One status line: keyword and arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub keyword: String,
    pub args: Vec<String>,
}

/// Extract `[GNUPG:]` status lines from gpg's stderr (status-fd 2). Other
/// lines are human-readable messages and ignored.
pub fn parse_status(stderr: &[u8]) -> Vec<Status> {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter_map(|l| l.strip_prefix("[GNUPG:] "))
        .map(|l| {
            let mut it = l.split(' ');
            let keyword = it.next().unwrap_or("").to_owned();
            // The last argument of GOODSIG & co. is a user id with spaces.
            let rest: Vec<&str> = it.collect();
            let args = match keyword.as_str() {
                "GOODSIG" | "BADSIG" | "EXPSIG" | "EXPKEYSIG" | "REVKEYSIG" if rest.len() > 1 => {
                    vec![rest[0].to_owned(), rest[1..].join(" ")]
                }
                _ => rest.iter().map(|s| (*s).to_owned()).collect(),
            };
            Status { keyword, args }
        })
        .collect()
}

/// There is a secret key for the message, but it can't be used: no passphrase or
/// PIN given, smartcard missing or not touched.
fn key_refused(st: &[Status]) -> bool {
    /// `GPG_ERR_NO_SECKEY`; the upper bits say which part of GnuPG it was.
    const NO_SECRET_KEY: u32 = 17;
    st.iter().any(|s| {
        s.keyword == "ERROR"
            && s.args.first().is_some_and(|a| a == "pkdecrypt_failed")
            && s.args.get(1).and_then(|c| c.parse::<u32>().ok()).is_some_and(|c| c & 0xffff != NO_SECRET_KEY)
    })
}

/// Interpret signature statuses. Returns `None` if no signature was checked.
/// Of several signatures, a bad one counts most, then the best one.
pub fn signature_from_status(st: &[Status]) -> Option<Signature> {
    // Each starts with NEWSIG. What belongs to one signature must never be
    // combined with what belongs to another.
    let mut all: Vec<Signature> = st.split(|s| s.keyword == "NEWSIG").filter_map(one_signature).collect();
    all.sort_by_key(|s| match s {
        Signature::Bad { .. } => 0,
        Signature::Good { trust: Trust::Full | Trust::Ultimate, .. } => 1,
        Signature::Good { .. } | Signature::Peer { .. } => 2,
        Signature::Problem { .. } => 3,
        Signature::UnknownKey { .. } => 4,
        Signature::Error(_) => 5,
    });
    all.into_iter().next()
}

fn one_signature(st: &[Status]) -> Option<Signature> {
    let find = |k: &str| st.iter().find(|s| s.keyword == k);
    let arg = |s: &Status, i: usize| s.args.get(i).cloned().unwrap_or_default();
    let fingerprint = find("VALIDSIG").map(|s| arg(s, 0)).unwrap_or_default();
    if let Some(s) = find("GOODSIG") {
        let trust = st
            .iter()
            .find_map(|s| match s.keyword.as_str() {
                "TRUST_UNDEFINED" => Some(Trust::Undefined),
                "TRUST_NEVER" => Some(Trust::Never),
                "TRUST_MARGINAL" => Some(Trust::Marginal),
                "TRUST_FULLY" => Some(Trust::Full),
                "TRUST_ULTIMATE" => Some(Trust::Ultimate),
                _ => None,
            })
            .unwrap_or(Trust::Undefined);
        let fingerprint = if fingerprint.is_empty() { arg(s, 0) } else { fingerprint };
        return Some(Signature::Good { fingerprint, user_id: arg(s, 1), trust });
    }
    for (k, reason) in [("EXPSIG", "signature expired"), ("EXPKEYSIG", "key expired"), ("REVKEYSIG", "key revoked")] {
        if let Some(s) = find(k) {
            let fingerprint = if fingerprint.is_empty() { arg(s, 0) } else { fingerprint.clone() };
            return Some(Signature::Problem { fingerprint, user_id: arg(s, 1), reason: reason.into() });
        }
    }
    if let Some(s) = find("BADSIG") {
        return Some(Signature::Bad { key_id: arg(s, 0), user_id: arg(s, 1) });
    }
    if let Some(s) = find("ERRSIG") {
        // ERRSIG <keyid> <pkalgo> <hashalgo> <sig_class> <time> <rc> <fpr>
        return Some(if arg(s, 5) == "9" || find("NO_PUBKEY").is_some() {
            Signature::UnknownKey { key_id: arg(s, 0) }
        } else {
            Signature::Error(format!("cannot check signature (rc {})", arg(s, 5)))
        });
    }
    None
}

/// A gpg key from `--list-keys --with-colons`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInfo {
    pub fingerprint: String,
    pub user_ids: Vec<String>,
    /// Usable for encryption: not expired, revoked or disabled, and has an
    /// encryption-capable (sub)key.
    pub can_encrypt: bool,
    /// The user (or somebody they trust) certified one of the user ids.
    pub certified: bool,
    pub created: i64,
    pub subkeys: Vec<Subkey>,
}

/// The primary key or a subkey.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subkey {
    /// Long key id.
    pub key_id: String,
    /// Its own capabilities (lowercase letters).
    pub caps: String,
    pub valid: bool,
    pub created: i64,
}

impl KeyInfo {
    /// Does it belong to `address`, going by its user ids?
    pub fn is_for(&self, address: &str) -> bool {
        self.user_ids.iter().any(|u| user_id_is(u, address))
    }

    /// The newest valid (sub)key that can do `cap`.
    fn newest(&self, cap: char) -> Option<&Subkey> {
        self.subkeys.iter().filter(|k| k.valid && k.caps.contains(cap)).max_by_key(|k| k.created)
    }
}

/// `Name <address>` or the address alone, ignoring case, as gpg's `<address>`
/// patterns match.
pub fn user_id_is(user_id: &str, address: &str) -> bool {
    let address = address.to_ascii_lowercase();
    let user_id = user_id.trim().to_ascii_lowercase();
    user_id == address || user_id.contains(&format!("<{address}>"))
}

fn unusable(validity: &str) -> bool {
    // Expired, revoked, disabled, invalid, never valid.
    matches!(validity, "e" | "r" | "d" | "i" | "n")
}

/// Parse `--with-colons` key listings.
pub fn parse_keys(colons: &str) -> Vec<KeyInfo> {
    let mut keys: Vec<KeyInfo> = Vec::new();
    let mut want_fpr = false;
    for line in colons.lines() {
        let f: Vec<&str> = line.split(':').collect();
        let field = |i: usize| f.get(i).copied().unwrap_or("");
        let kind = field(0);
        match kind {
            "pub" | "sub" => {
                let subkey = Subkey {
                    key_id: field(4).to_owned(),
                    caps: field(11).chars().filter(char::is_ascii_lowercase).collect(),
                    valid: !unusable(field(1)),
                    created: field(5).parse().unwrap_or(0),
                };
                if kind == "pub" {
                    keys.push(KeyInfo {
                        fingerprint: String::new(),
                        user_ids: vec![],
                        // Capital letters cover the whole key including subkeys.
                        can_encrypt: subkey.valid && field(11).contains('E'),
                        certified: false,
                        created: subkey.created,
                        subkeys: vec![subkey],
                    });
                } else if let Some(k) = keys.last_mut() {
                    k.subkeys.push(subkey);
                }
                want_fpr = kind == "pub";
            }
            "fpr" if want_fpr => {
                if let Some(k) = keys.last_mut() {
                    k.fingerprint = field(9).to_owned();
                }
                want_fpr = false;
            }
            // A revoked address doesn't belong to the key any more. (All are
            // "expired" if the key is; that is known already.)
            "uid" if field(1) != "r" => {
                if let Some(k) = keys.last_mut() {
                    k.user_ids.push(field(9).to_owned());
                    k.certified |= matches!(field(1), "f" | "u");
                }
            }
            _ => {}
        }
    }
    keys
}

/// The key to encrypt to `address` with: a certified one if there is any, then
/// the newest.
fn best_key<'a>(keys: &'a [KeyInfo], address: &str) -> Option<&'a KeyInfo> {
    keys.iter().filter(|k| k.can_encrypt && k.is_for(address)).max_by_key(|k| (k.certified, k.created))
}

/// The addresses no key in `keys` can encrypt to (exact address in a user
/// id, ignoring case, as gpg's `<address>` patterns match).
pub fn addresses_without_key(keys: &[KeyInfo], addresses: &[String]) -> Vec<String> {
    addresses.iter().filter(|a| best_key(keys, a).is_none()).cloned().collect()
}

/// Where a secret (sub)key is, from field 15 of `--list-secret-keys
/// --with-colons`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretLocation {
    /// In the local keyring.
    Local,
    /// Only a stub: the secret part is kept offline.
    Offline,
    /// On a smartcard (OpenPGP card serial number, as printed on the card).
    Card(String),
}

impl std::fmt::Display for SecretLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local => write!(f, "secret key on this computer"),
            Self::Offline => write!(f, "secret key kept offline (only a stub here)"),
            Self::Card(serial) => write!(f, "secret key on smartcard {serial}"),
        }
    }
}

/// The serial printed on an OpenPGP card, from its application id
/// (`D276000124 01 0304 0006 40146786 0000` → `40146786`).
fn card_serial(aid: &str) -> String {
    match aid.get(20..28) {
        Some(serial) if aid.len() == 32 && aid.starts_with("D276000124") => serial.to_owned(),
        _ => aid.to_owned(),
    }
}

/// One secret (sub)key from `--list-secret-keys --with-colons`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretKey {
    /// Long key id.
    pub key_id: String,
    /// Its own capabilities (lowercase letters: `s`, `e`, `a`, `c`).
    pub caps: String,
    /// Not expired or revoked.
    pub valid: bool,
    pub location: SecretLocation,
}

/// Parse `sec`/`ssb` lines of a secret key listing.
pub fn parse_secret_keys(colons: &str) -> Vec<SecretKey> {
    colons
        .lines()
        .map(|l| l.split(':').collect::<Vec<_>>())
        .filter(|f| matches!(f.first().copied(), Some("sec" | "ssb")))
        .map(|f| {
            let field = |i: usize| f.get(i).copied().unwrap_or("");
            let location = match field(14) {
                "#" => SecretLocation::Offline,
                "" | "+" => SecretLocation::Local,
                serial => SecretLocation::Card(card_serial(serial)),
            };
            SecretKey {
                key_id: field(4).to_owned(),
                caps: field(11).chars().filter(char::is_ascii_lowercase).collect(),
                valid: !unusable(field(1)),
                location,
            }
        })
        .collect()
}

/// What's wrong with a key configured as an account's own key (`pgp.key`).
/// `public` and `secret` are `--list-keys` / `--list-secret-keys` colon
/// listings for the configured key id; `email` is the account's address.
/// Empty if the key is fine.
pub fn own_key_problems(public: &str, secret: &str, email: &str, need_sign: bool) -> Vec<String> {
    let mut problems = Vec::new();
    let keys = parse_keys(public);
    let validity = public.lines().find(|l| l.starts_with("pub:")).and_then(|l| l.split(':').nth(1)).unwrap_or("");
    match keys.len() {
        0 => {
            problems.push("not found in the gpg keyring".to_owned());
            return problems;
        }
        1 => {}
        n => {
            problems.push(format!("matches {n} keys; use the full 40-digit fingerprint"));
            return problems;
        }
    }
    let key = &keys[0];
    match validity {
        "e" => problems.push("the key has expired".to_owned()),
        "r" => problems.push("the key is revoked".to_owned()),
        "d" => problems.push("the key is disabled".to_owned()),
        "i" | "n" => problems.push("gpg considers the key invalid".to_owned()),
        _ => {}
    }
    if !key.is_for(email) {
        problems.push(format!(
            "has no user id for {email} (it has: {}); is this the key of another account?",
            key.user_ids.join(", ")
        ));
    }
    if !unusable(validity) && !key.can_encrypt {
        problems.push("has no valid encryption subkey: encrypted mail can't include your own copy".to_owned());
    }
    let secret = parse_secret_keys(secret);
    let usable =
        |cap: char| secret.iter().any(|k| k.valid && k.caps.contains(cap) && k.location != SecretLocation::Offline);
    if need_sign && !usable('s') {
        problems.push("no usable secret signing key here, but sign_by_default = true".to_owned());
    }
    if !usable('e') {
        problems.push("no usable secret encryption key here: encrypted mail to this account can't be read".to_owned());
    }
    problems
}

#[derive(Debug, Clone)]
pub struct Gpg {
    program: String,
    /// Optional `--homedir` (tests).
    homedir: Option<PathBuf>,
    /// Allow `--locate-keys` (WKD) for missing recipient keys.
    wkd: bool,
    peer_key: Option<Arc<[u8]>>,
}

/// Whom to encrypt to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recipient {
    /// Fingerprint of a key in the user's keyring.
    Keyring(String),
    /// A public key (binary) that isn't in it, and won't be added.
    Key(Vec<u8>),
}

struct Output {
    ok: bool,
    stdout: Vec<u8>,
    status: Vec<Status>,
    stderr_text: String,
}

/// Run gpg or gpgsm, which share their options and status lines.
async fn run_program(program: &str, homedir: Option<&Path>, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut cmd = Command::new(program);
    cmd.args(["--batch", "--no-tty", "--status-fd", "2", "--with-colons"]);
    if let Some(h) = homedir {
        cmd.arg("--homedir").arg(h);
    }
    cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    debug!(program, ?args, "gpg");
    let mut child = cmd.spawn().map_err(|e| PgpError::Spawn(program.to_owned(), e))?;
    let mut stdin = child.stdin.take().expect("piped");
    let input = input.to_vec();
    // Feed stdin concurrently: gpg may fill stdout before reading all
    // input, which would deadlock a sequential write-then-read.
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
        let _ = stdin.shutdown().await;
    });
    let failed = |e| PgpError::Spawn(program.to_owned(), e);
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    const MAX: u64 = MAX_OUTPUT_MB * 1024 * 1024;
    let mut out = child.stdout.take().expect("piped").take(MAX + 1);
    let mut err = child.stderr.take().expect("piped");
    let read_out = async {
        let r = out.read_to_end(&mut stdout).await;
        // Too much: gpg ends when it can't write the rest.
        drop(out);
        r
    };
    let (a, b) = tokio::join!(read_out, err.read_to_end(&mut stderr));
    a.and(b).map_err(failed)?;
    let exit = child.wait().await.map_err(failed)?;
    let _ = writer.await;
    if stdout.len() as u64 > MAX {
        return Err(PgpError::TooLarge(program.to_owned()));
    }
    let stderr_text =
        String::from_utf8_lossy(&stderr).lines().filter(|l| !l.starts_with("[GNUPG:]")).collect::<Vec<_>>().join("\n");
    Ok(Output { ok: exit.success(), stdout, status: parse_status(&stderr), stderr_text })
}

/// A detached signature or public key in a file: gpg takes only one input from
/// a pipe, and these aren't secret.
fn write_temp(signature: &[u8]) -> Result<tempfile::NamedTempFile> {
    let mut f = tempfile::Builder::new().prefix("tern-").tempfile().map_err(|e| PgpError::Failed(e.to_string()))?;
    std::io::Write::write_all(&mut f, signature).map_err(|e| PgpError::Failed(e.to_string()))?;
    Ok(f)
}

impl Gpg {
    pub fn new(program: impl Into<String>) -> Self {
        Self { program: program.into(), homedir: None, wkd: false, peer_key: None }
    }

    pub fn with_homedir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.homedir = Some(dir.into());
        self
    }

    pub fn with_wkd(mut self, enabled: bool) -> Self {
        self.wkd = enabled;
        self
    }

    /// Also accept signatures made with this public key (binary), as
    /// [`Signature::Peer`]. It isn't added to the keyring.
    pub fn with_peer_key(mut self, key: Vec<u8>) -> Self {
        self.peer_key = Some(key.into());
        self
    }

    async fn run(&self, args: &[&str], input: &[u8]) -> Result<Output> {
        run_program(&self.program, self.homedir.as_deref(), args, input).await
    }

    /// Like [`Self::run`], for commands that check signatures. The peer key
    /// must be there the first time: decrypting again would ask for the
    /// smartcard again.
    async fn run_checking(&self, args: &[&str], input: &[u8]) -> Result<(Output, Option<Signature>)> {
        let Some(key) = &self.peer_key else {
            let out = self.run(args, input).await?;
            let signature = signature_from_status(&out.status);
            return Ok((out, signature));
        };
        let file = write_temp(key)?;
        let path = file.path().to_string_lossy();
        let mut all = vec!["--keyring", &*path];
        all.extend(args);
        let out = self.run(&all, input).await?;
        let mut signature = signature_from_status(&out.status);
        let signer = match &signature {
            Some(Signature::Good { fingerprint, .. } | Signature::Problem { fingerprint, .. }) => fingerprint,
            _ => return Ok((out, signature)),
        };
        // Whatever gpg is configured to trust, only the user's own keyring
        // says whose key it is.
        let known = self.run(&["--list-keys", signer], &[]).await?;
        if parse_keys(&String::from_utf8_lossy(&known.stdout)).is_empty() {
            signature = Some(match signature {
                Some(Signature::Problem { fingerprint, reason, .. }) => {
                    Signature::Problem { fingerprint, user_id: "a key nobody checked".into(), reason }
                }
                _ => Signature::Peer { fingerprint: signer.clone() },
            });
        }
        Ok((out, signature))
    }

    /// Does the key with this fingerprint have `address` in a user id?
    pub async fn key_is_for(&self, fingerprint: &str, address: &str) -> Result<bool> {
        let out = self.run(&["--list-keys", fingerprint], &[]).await?;
        Ok(parse_keys(&String::from_utf8_lossy(&out.stdout)).iter().any(|k| k.is_for(address)))
    }

    /// Decrypt (and verify, if signed) an OpenPGP message.
    pub async fn decrypt(&self, ciphertext: &[u8]) -> Result<Decrypted> {
        let (out, signature) = self.run_checking(&["--decrypt"], ciphertext).await?;
        let has = |k: &str| out.status.iter().any(|s| s.keyword == k);
        if !has("DECRYPTION_OKAY") || has("DECRYPTION_FAILED") {
            let reason = self.explain_decrypt_failure(&out).await;
            return Err(if key_refused(&out.status) {
                PgpError::KeyRefused(reason)
            } else {
                PgpError::Decrypt(reason)
            });
        }
        Ok(Decrypted { plaintext: out.stdout, signature })
    }

    /// Which keys the message is encrypted to and where their secret keys
    /// are (here, offline, on which smartcard), plus gpg's own message.
    async fn explain_decrypt_failure(&self, out: &Output) -> String {
        let mut recipients: Vec<String> = Vec::new();
        for s in out.status.iter().filter(|s| s.keyword == "ENC_TO") {
            let Some(id) = s.args.first() else { continue };
            let line = if id.trim_start_matches('0').is_empty() {
                "a hidden recipient (key id not shown)".to_owned()
            } else {
                let secret = match self.run(&["--list-secret-keys", id], &[]).await {
                    Ok(o) => parse_secret_keys(&String::from_utf8_lossy(&o.stdout))
                        .into_iter()
                        .find(|k| k.key_id.eq_ignore_ascii_case(id)),
                    Err(_) => None,
                };
                match secret {
                    Some(SecretKey { location: SecretLocation::Card(serial), .. }) => {
                        format!("0x{id}: secret key on smartcard {serial} (is it inserted and unlocked?)")
                    }
                    Some(k) => format!("0x{id}: {}", k.location),
                    None => format!("0x{id}: no secret key for it on this computer"),
                }
            };
            recipients.push(line);
        }
        let gpg_says = if out.stderr_text.trim().is_empty() { "unknown error" } else { out.stderr_text.trim() };
        if recipients.is_empty() {
            return gpg_says.to_owned();
        }
        format!("The message is encrypted to:\n  {}\n\ngpg: {gpg_says}", recipients.join("\n  "))
    }

    /// Check the account's own key (`pgp.key`), see [`own_key_problems`].
    /// `Err` only if gpg can't be run at all.
    pub async fn check_own_key(&self, key: &str, email: &str, need_sign: bool) -> Result<Vec<String>> {
        let public = self.run(&["--list-keys", key], &[]).await?;
        let secret = self.run(&["--list-secret-keys", key], &[]).await?;
        Ok(own_key_problems(
            &String::from_utf8_lossy(&public.stdout),
            &String::from_utf8_lossy(&secret.stdout),
            email,
            need_sign,
        ))
    }

    /// Verify a detached signature over `data`.
    pub async fn verify_detached(&self, data: &[u8], signature: &[u8]) -> Result<Signature> {
        let sig = write_temp(signature)?;
        let path = sig.path().to_string_lossy().into_owned();
        let (out, signature) = self.run_checking(&["--verify", &path, "-"], data).await?;
        Ok(signature.unwrap_or(Signature::Error(out.stderr_text)))
    }

    /// Verify an inline (cleartext-signed or opaque) message; returns the
    /// signed content and the signature result.
    pub async fn verify_inline(&self, message: &[u8]) -> Result<(Vec<u8>, Signature)> {
        let (out, signature) = self.run_checking(&["--decrypt"], message).await?;
        Ok((out.stdout, signature.unwrap_or(Signature::Error(out.stderr_text))))
    }

    /// ASCII-armored detached signature (for PGP/MIME, SHA-256).
    pub async fn sign_detached(&self, data: &[u8], key: &str) -> Result<Vec<u8>> {
        let out = self.run(&["--armor", "--detach-sign", "--digest-algo", "SHA256", "--local-user", key], data).await?;
        if !out.ok || !out.status.iter().any(|s| s.keyword == "SIG_CREATED") {
            return Err(PgpError::Failed(out.stderr_text));
        }
        Ok(out.stdout)
    }

    /// ASCII-armored encryption to `recipients`, and to
    /// `hidden` (Bcc: their key ids are not visible to other recipients),
    /// optionally signed with `sign_key`. `self_key` is added as a normal
    /// recipient so the sender can read their own sent copy: hiding it would
    /// protect nothing (the sender's key is public), but every reader's gpg
    /// would have to try all its secret keys on the anonymous packet,
    /// prompting for each smartcard.
    ///
    /// Keys are used regardless of their certification ("trust model
    /// always"): callers pass fingerprints they selected from the user's own
    /// keyring (see [`Self::resolve_recipients`]). Otherwise gpg in batch mode
    /// refuses every key the user hasn't signed, which is most of them.
    pub async fn encrypt(
        &self,
        data: &[u8],
        recipients: &[Recipient],
        hidden: &[Recipient],
        sign_key: Option<&str>,
        self_key: Option<&str>,
    ) -> Result<Vec<u8>> {
        let mut keys: Vec<(&str, String)> = Vec::new();
        let mut args: Vec<&str> = vec!["--armor", "--encrypt", "--trust-model", "always"];
        let mut files = Vec::new();
        for (list, option, file_option) in
            [(recipients, "--recipient", "--recipient-file"), (hidden, "--hidden-recipient", "--hidden-recipient-file")]
        {
            for r in list {
                let arg = match r {
                    Recipient::Keyring(fingerprint) => (option, fingerprint.clone()),
                    Recipient::Key(key) => {
                        let file = write_temp(key)?;
                        let path = file.path().to_string_lossy().into_owned();
                        files.push(file);
                        (file_option, path)
                    }
                };
                keys.push(arg);
            }
        }
        for (option, value) in &keys {
            args.extend([*option, value]);
        }
        if let Some(k) = self_key {
            args.extend(["--recipient", k]);
        }
        if let Some(k) = sign_key {
            args.extend(["--sign", "--digest-algo", "SHA256", "--local-user", k]);
        }
        let out = self.run(&args, data).await?;
        let invalid: Vec<String> =
            out.status.iter().filter(|s| s.keyword == "INV_RECP").filter_map(|s| s.args.get(1).cloned()).collect();
        if !invalid.is_empty() {
            return Err(PgpError::MissingKeys(invalid.join(", ")));
        }
        if !out.ok || !out.status.iter().any(|s| s.keyword == "END_ENCRYPTION") {
            return Err(PgpError::Failed(out.stderr_text));
        }
        Ok(out.stdout)
    }

    /// Public keys matching an address (exact `<address>` match).
    pub async fn keys_for(&self, address: &str) -> Result<Vec<KeyInfo>> {
        let pattern = format!("<{address}>");
        let mode = if self.wkd { "--locate-keys" } else { "--list-keys" };
        let out = self.run(&[mode, &pattern], &[]).await?;
        Ok(parse_keys(&String::from_utf8_lossy(&out.stdout)))
    }

    /// The addresses without a key usable for encryption in the local
    /// keyring. Local only (never WKD), with a single gpg call, so a
    /// composer can ask while the user types.
    pub async fn without_local_key(&self, addresses: &[String]) -> Result<Vec<String>> {
        if addresses.is_empty() {
            return Ok(Vec::new());
        }
        let patterns: Vec<String> = addresses.iter().map(|a| format!("<{a}>")).collect();
        let mut args = vec!["--list-keys"];
        args.extend(patterns.iter().map(String::as_str));
        // gpg fails when a pattern matches nothing, but lists the others.
        let out = self.run(&args, &[]).await?;
        Ok(addresses_without_key(&parse_keys(&String::from_utf8_lossy(&out.stdout)), addresses))
    }

    /// The fingerprint of the key to use for `address`, from the keyring or
    /// WKD (if enabled).
    pub async fn find_recipient(&self, address: &str) -> Result<Option<String>> {
        Ok(best_key(&self.keys_for(address).await?, address).map(|k| k.fingerprint.clone()))
    }

    /// For each address, a fingerprint of a key usable for encryption.
    /// `Err(MissingKeys)` lists the addresses without one.
    pub async fn resolve_recipients(&self, addresses: &[String]) -> Result<Vec<String>> {
        let mut found = Vec::new();
        let mut missing = Vec::new();
        for a in addresses {
            match self.find_recipient(a).await? {
                Some(fingerprint) => found.push(fingerprint),
                None => missing.push(a.clone()),
            }
        }
        if missing.is_empty() { Ok(found) } else { Err(PgpError::MissingKeys(missing.join(", "))) }
    }

    /// Can this public key (binary) be encrypted to? Looks at it without
    /// adding it to the keyring.
    pub async fn is_usable(&self, key: &[u8]) -> Result<bool> {
        let out = self.run(&["--show-keys"], key).await?;
        let keys = parse_keys(&String::from_utf8_lossy(&out.stdout));
        Ok(matches!(keys.as_slice(), [k] if k.can_encrypt))
    }

    /// The smallest form of a public key that others can use for `address`
    /// (binary): one user id, the newest encryption subkey, and with
    /// `signing` also the signing subkey, if it has one.
    pub async fn export_minimal(&self, key: &str, address: &str, signing: bool) -> Result<Vec<u8>> {
        let listing = self.run(&["--list-keys", key], &[]).await?;
        let keys = parse_keys(&String::from_utf8_lossy(&listing.stdout));
        let [info] = keys.as_slice() else {
            return Err(PgpError::Failed(format!("key {key} not found, or not unique")));
        };
        let encrypt = info.newest('e').ok_or_else(|| PgpError::Failed(format!("key {key} can't encrypt")))?;
        // `!`: this subkey only (with the primary key, always).
        let mut wanted = vec![format!("{}!", encrypt.key_id)];
        let primary_signs = info.subkeys[0].valid && info.subkeys[0].caps.contains('s');
        if signing
            && !primary_signs
            && let Some(k) = info.newest('s')
        {
            wanted.push(format!("{}!", k.key_id));
        }
        let filter = info.uid_filter(address);
        let mut args = vec!["--export", "--export-options", "export-minimal"];
        if let Some(f) = &filter {
            args.extend(["--export-filter", f]);
        }
        args.extend(wanted.iter().map(String::as_str));
        let out = self.run(&args, &[]).await?;
        if !out.ok || !packet::is_public_key(&out.stdout) {
            return Err(PgpError::Failed(out.stderr_text));
        }
        Ok(out.stdout)
    }

    /// Fingerprint of a usable key for `address` whose secret part the user has.
    pub async fn secret_key_for(&self, address: &str) -> Result<Option<String>> {
        let out = self.run(&["--list-secret-keys", &format!("<{address}>")], &[]).await?;
        // The same format as for public keys, but for the names of the lines.
        let text = String::from_utf8_lossy(&out.stdout).replace("\nsec:", "\npub:").replace("\nssb:", "\nsub:");
        let keys = parse_keys(&match text.strip_prefix("sec:") {
            Some(rest) => format!("pub:{rest}"),
            None => text,
        });
        Ok(best_key(&keys, address).map(|k| k.fingerprint.clone()))
    }

    /// The key is the user's own: their signatures are good.
    pub async fn trust_own_key(&self, fingerprint: &str) -> Result<()> {
        // 6: ultimate.
        let out = self.run(&["--import-ownertrust"], format!("{fingerprint}:6:\n").as_bytes()).await?;
        if out.ok { Ok(()) } else { Err(PgpError::Failed(out.stderr_text)) }
    }

    /// Create a key without a passphrase; returns its fingerprint.
    pub async fn create_key(&self, user_id: &str) -> Result<String> {
        let args = ["--pinentry-mode", "loopback", "--passphrase", "", "--quick-generate-key", user_id];
        // Only "default" makes an encryption subkey as well.
        let algorithms = ["default", "default", "never"];
        let out = self.run(&[&args[..], &algorithms].concat(), &[]).await?;
        // KEY_CREATED <type> <fingerprint>
        let created = out.status.iter().find(|s| s.keyword == "KEY_CREATED").and_then(|s| s.args.get(1));
        created.filter(|_| out.ok).cloned().ok_or(PgpError::Failed(out.stderr_text))
    }

    /// The secret key (armored), to be used in another mail program. That only
    /// works for keys that are on this computer and have no passphrase.
    pub async fn export_secret(&self, key: &str, address: &str) -> Result<String> {
        let refused = |why: &str| PgpError::Failed(format!("the key can't be copied: {why}"));
        let secret = self.run(&["--list-secret-keys", key], &[]).await?;
        let secret = String::from_utf8_lossy(&secret.stdout);
        let parts = parse_secret_keys(&secret);
        if parts.is_empty() {
            return Err(refused("its secret part is not on this computer"));
        }
        for part in &parts {
            match &part.location {
                SecretLocation::Local => {}
                SecretLocation::Card(_) => return Err(refused("it is on a smartcard")),
                SecretLocation::Offline => return Err(refused("part of it is kept elsewhere")),
            }
        }
        let listing = self.run(&["--list-keys", key], &[]).await?;
        let keys = parse_keys(&String::from_utf8_lossy(&listing.stdout));
        let filter = keys.first().and_then(|k| k.uid_filter(address));
        // Never asks: a key with a passphrase would keep it, and the other
        // program could do nothing with it.
        let mut args = vec!["--armor", "--pinentry-mode", "error", "--export-options", "export-minimal"];
        if let Some(f) = &filter {
            args.extend(["--export-filter", f]);
        }
        args.extend(["--export-secret-keys", key]);
        let out = self.run(&args, &[]).await?;
        let armored = String::from_utf8_lossy(&out.stdout).into_owned();
        let binary = packet::dearmor(&armored).filter(|_| out.ok).filter(|b| packet::is_secret_key(b));
        match binary.map(|b| packet::needs_passphrase(&b)) {
            Some(Some(false)) => Ok(armored),
            Some(None) => Err(refused("its kind is not known to Tern")),
            _ => Err(refused("it has a passphrase, which other mail programs can't use")),
        }
    }

    /// Add a secret key to the user's keyring; returns its fingerprint.
    pub async fn import_secret(&self, armored: &str) -> Result<String> {
        let out = self.run(&["--pinentry-mode", "error", "--import"], armored.as_bytes()).await?;
        // IMPORT_OK <reason> <fingerprint>; 16: contains a secret key.
        let imported = out.status.iter().filter(|s| s.keyword == "IMPORT_OK").find_map(|s| {
            let [reason, fingerprint] = s.args.as_slice() else { return None };
            (reason.parse::<u32>().ok()? & 16 != 0).then(|| fingerprint.clone())
        });
        imported.ok_or(PgpError::Failed(out.stderr_text))
    }

    /// The password goes before the data, on the same pipe: process arguments
    /// are visible to others.
    async fn run_with_password(&self, args: &[&str], password: &str, data: &[u8]) -> Result<Output> {
        if password.contains(['\n', '\r']) {
            return Err(PgpError::Failed("a password can't have several lines".into()));
        }
        let mut all = vec!["--pinentry-mode", "loopback", "--passphrase-fd", "0"];
        all.extend(args);
        let input = [password.as_bytes(), b"\n", data].concat();
        self.run(&all, &input).await
    }

    /// Encrypt with a password (armored), as Autocrypt setup messages need it.
    pub async fn encrypt_with_password(&self, data: &[u8], password: &str) -> Result<String> {
        // The older format: no compression, nor modes others may not know.
        let args = ["--rfc4880", "--cipher-algo", "AES256", "--s2k-digest-algo", "SHA256", "--compress-algo", "none"];
        let out = self.run_with_password(&[&args[..], &["--armor", "--symmetric"]].concat(), password, data).await?;
        if !out.ok || !out.status.iter().any(|s| s.keyword == "END_ENCRYPTION") {
            return Err(PgpError::Failed(out.stderr_text));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// The caller must have checked that the data is encrypted with a password
    /// and nothing else ([`packet::is_password_encrypted`]).
    pub async fn decrypt_with_password(&self, data: &[u8], password: &str) -> Result<Vec<u8>> {
        let out = self.run_with_password(&["--decrypt"], password, data).await?;
        if !out.ok || !out.status.iter().any(|s| s.keyword == "DECRYPTION_OKAY") {
            return Err(PgpError::Decrypt(out.stderr_text));
        }
        Ok(out.stdout)
    }
}

impl KeyInfo {
    /// Leaves out the user ids for other addresses when exporting. `None` if
    /// there is none for `address`, or it can't be written in a filter.
    fn uid_filter(&self, address: &str) -> Option<String> {
        let simple = !address.contains(|c: char| c.is_whitespace() || c.is_control() || "&|()".contains(c));
        (simple && self.is_for(address)).then(|| format!("keep-uid=mbox = {}", address.to_ascii_lowercase()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_keys() {
        let refused = |line: &str| key_refused(&parse_status(line.as_bytes()));
        assert!(refused("[GNUPG:] NO_SECKEY 03D4\n[GNUPG:] ERROR pkdecrypt_failed 67108949\n"), "no pinentry");
        assert!(refused("[GNUPG:] ERROR pkdecrypt_failed 83886179\n"), "canceled");
        assert!(!refused("[GNUPG:] NO_SECKEY 6DFB\n[GNUPG:] ERROR pkdecrypt_failed 33554449\n"), "somebody else's");
        assert!(!refused("[GNUPG:] DECRYPTION_FAILED\n"));
    }

    #[test]
    fn status_parsing() {
        let stderr = b"gpg: Signature made ...\n\
[GNUPG:] NEWSIG\n\
[GNUPG:] GOODSIG 1234ABCD Ann Example <ann@example.org>\n\
[GNUPG:] VALIDSIG ABCDEF0123456789 2026-10-04 1791100000 0 4 0 22 8 00 ABCDEF0123456789\n\
[GNUPG:] TRUST_ULTIMATE 0 pgp\n";
        let st = parse_status(stderr);
        assert_eq!(st.len(), 4);
        assert_eq!(st[1].args, vec!["1234ABCD", "Ann Example <ann@example.org>"]);
        assert_eq!(
            signature_from_status(&st),
            Some(Signature::Good {
                fingerprint: "ABCDEF0123456789".into(),
                user_id: "Ann Example <ann@example.org>".into(),
                trust: Trust::Ultimate
            })
        );
        let st = parse_status(b"[GNUPG:] ERRSIG 1234ABCD 1 8 00 1791100000 9 -\n[GNUPG:] NO_PUBKEY 1234ABCD\n");
        assert_eq!(signature_from_status(&st), Some(Signature::UnknownKey { key_id: "1234ABCD".into() }));
        assert_eq!(signature_from_status(&parse_status(b"[GNUPG:] DECRYPTION_OKAY\n")), None);
    }

    #[test]
    fn several_signatures_are_not_mixed_up() {
        let sig = |lines: &str| signature_from_status(&parse_status(lines.as_bytes()));
        // Somebody unknown under a trusted name, and an expired trusted key.
        let stranger = "[GNUPG:] NEWSIG\n[GNUPG:] GOODSIG 11 Boss <boss@example.org>\n\
                        [GNUPG:] VALIDSIG AAAA\n[GNUPG:] TRUST_UNDEFINED\n";
        let expired = "[GNUPG:] NEWSIG\n[GNUPG:] EXPKEYSIG 22 Boss <boss@example.org>\n\
                       [GNUPG:] VALIDSIG BBBB\n[GNUPG:] TRUST_ULTIMATE\n";
        for both in [format!("{stranger}{expired}"), format!("{expired}{stranger}")] {
            match sig(&both) {
                Some(Signature::Good { fingerprint, trust, .. }) => {
                    assert_eq!((fingerprint.as_str(), trust), ("AAAA", Trust::Undefined));
                }
                other => panic!("{other:?}"),
            }
        }
        let bad = "[GNUPG:] NEWSIG\n[GNUPG:] BADSIG 33 Ann <ann@example.org>\n";
        assert!(matches!(sig(&format!("{stranger}{bad}")), Some(Signature::Bad { .. })));
    }

    #[test]
    fn choosing_a_key() {
        let key = |id: &str, created: u32, uid: &str, validity: &str| {
            format!(
                "pub:{validity}:255:22:{id}:{created}:::-:::scESC::\nfpr:::::::::{id}:\n\
                 uid:{validity}::::1::H::{uid}:\nsub:{validity}:255:18:SUB:{created}::::::e::\n"
            )
        };
        let best = |text: String| best_key(&parse_keys(&text), "ann@x.org").map(|k| k.fingerprint.clone());
        let (old, new) = (key("OLD", 1, "Ann <ann@x.org>", "-"), key("NEW", 2, "ann@x.org", "-"));
        assert_eq!(best(format!("{old}{new}")).as_deref(), Some("NEW"));
        assert_eq!(best(format!("{new}{old}")).as_deref(), Some("NEW"));
        // Certified by the user.
        assert_eq!(best(format!("{}{new}", key("OLD", 1, "Ann <ann@x.org>", "f"))).as_deref(), Some("OLD"));
        // The address was revoked, but not the key.
        let revoked = new.replace("uid:-", "uid:r");
        assert_eq!(best(format!("{old}{revoked}")).as_deref(), Some("OLD"));
        assert_eq!(best(revoked), None);
    }

    #[test]
    fn key_listing() {
        let colons = "tru::1:1791100000:0:3:1:5\n\
pub:u:255:22:AAAA:1791100000:::u:::scESC:::::ed25519:::0:\n\
fpr:::::::::FPRAAAA:\n\
uid:u::::1791100000::HASH::Ann <ann@example.org>::::::::::0:\n\
sub:u:255:18:BBBB:1791100000::::::e:::::cv25519::\n\
fpr:::::::::FPRBBBB:\n\
pub:e:255:22:CCCC:1600000000:1700000000::u:::sc:::::ed25519:::0:\n\
fpr:::::::::FPRCCCC:\n";
        let keys = parse_keys(colons);
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].fingerprint, "FPRAAAA");
        assert!(keys[0].can_encrypt);
        assert_eq!(keys[0].user_ids, vec!["Ann <ann@example.org>"]);
        assert!(!keys[1].can_encrypt);
    }

    // Shaped like a real key: primary key offline, subkeys on a YubiKey.
    const PUBLIC: &str = "pub:u:255:22:C74C02E66D0CBECF:1789746560:1852818560::u:::cESCA:::::ed25519:::0:\n\
fpr:::::::::0B25B26C537B40B5B208F3A6C74C02E66D0CBECF:\n\
uid:u::::1789746560::HASH::Sebastian Karlsen <sebastian@karlsen.fr>::::::::::0:\n\
sub:u:255:22:35495314BE571DA3:1789746672:1821282672:::::s:::::ed25519::\n\
sub:u:255:18:5C6776D77A0675AE:1789746688:1821282688:::::e:::::cv25519::\n";
    const SECRET: &str = "sec:u:255:22:C74C02E66D0CBECF:1789746560:1852818560::u:::cESCA:::#:::ed25519:::0:\n\
fpr:::::::::0B25B26C537B40B5B208F3A6C74C02E66D0CBECF:\n\
ssb:u:255:22:35495314BE571DA3:1789746672:1821282672:::::s:::D2760001240100000006401467850000:::ed25519::\n\
ssb:u:255:18:5C6776D77A0675AE:1789746688:1821282688:::::e:::D2760001240100000006401467850000:::cv25519::\n";

    #[test]
    fn recipients_without_key() {
        let mut keys = parse_keys(PUBLIC);
        let addrs = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(addresses_without_key(&keys, &addrs(&["Sebastian@Karlsen.fr"])).is_empty());
        assert_eq!(
            addresses_without_key(&keys, &addrs(&["sebastian@karlsen.fr", "ann@example.org"])),
            ["ann@example.org"]
        );
        // Not a substring match: "x" + address is someone else.
        assert_eq!(addresses_without_key(&keys, &addrs(&["an@karlsen.fr"])), ["an@karlsen.fr"]);
        // A key that can't encrypt (expired...) doesn't count.
        keys[0].can_encrypt = false;
        assert_eq!(addresses_without_key(&keys, &addrs(&["sebastian@karlsen.fr"])), ["sebastian@karlsen.fr"]);
    }

    #[test]
    fn secret_key_locations() {
        let keys = parse_secret_keys(SECRET);
        assert_eq!(keys.len(), 3);
        assert_eq!(keys[0].location, SecretLocation::Offline);
        assert_eq!(keys[0].caps, "c");
        assert_eq!(keys[2].key_id, "5C6776D77A0675AE");
        assert_eq!(keys[2].caps, "e");
        assert_eq!(keys[2].location, SecretLocation::Card("40146785".into()));
        let local = "ssb:u:255:18:AA:1:2:::::e:::+:::cv25519::\nssb:u:255:18:BB:1:2:::::e::::::cv25519::\n";
        assert!(parse_secret_keys(local).iter().all(|k| k.location == SecretLocation::Local));
    }

    #[test]
    fn own_key_checks() {
        assert!(own_key_problems(PUBLIC, SECRET, "sebastian@karlsen.fr", true).is_empty());
        assert!(own_key_problems(PUBLIC, SECRET, "Sebastian@Karlsen.FR", false).is_empty());
        // Key of another account.
        let p = own_key_problems(PUBLIC, SECRET, "sebastian@corp.inbox.com", false);
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("no user id for sebastian@corp.inbox.com"), "{p:?}");
        // Not in the keyring at all.
        assert_eq!(own_key_problems("", "", "a@b.c", false), ["not found in the gpg keyring"]);
        // Public key only: can't read encrypted mail, can't sign.
        let p = own_key_problems(PUBLIC, "", "sebastian@karlsen.fr", true);
        assert_eq!(p.len(), 2, "{p:?}");
        // Everything offline counts as missing.
        let offline = SECRET.replace("D2760001240100000006401467850000", "#");
        assert_eq!(own_key_problems(PUBLIC, &offline, "sebastian@karlsen.fr", false).len(), 1);
        // Expired: reported once, not also as "no encryption subkey".
        let expired = PUBLIC.replacen("pub:u:", "pub:e:", 1);
        let p = own_key_problems(&expired, SECRET, "sebastian@karlsen.fr", false);
        assert_eq!(p, ["the key has expired"]);
        // An ambiguous id.
        let two = format!("{PUBLIC}{}", PUBLIC.replace("C74C02E66D0CBECF", "1111111111111111"));
        assert!(own_key_problems(&two, SECRET, "sebastian@karlsen.fr", false)[0].contains("matches 2 keys"));
    }
}
