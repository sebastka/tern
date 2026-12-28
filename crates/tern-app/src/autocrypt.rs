//! Autocrypt for the running accounts: learn keys from received mail, choose
//! keys when writing, and the user's own key. The rules are in
//! `tern_autocrypt`.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use tern_autocrypt::{Advice, Header, Peers, Sighting, advise, canonical, setup};
use tern_config::PgpConfig;
use tern_core::{FolderRole, blobs};
use tern_pgp::Gpg;
use tern_smtp::mime;
use tracing::warn;

use crate::account::{AccountRt, Request};
use crate::render::Rendered;
use crate::types::{AutocryptAction, AutocryptReply, SetupInfo};
use crate::{Identity, Inner, compose, time};

/// An account's Autocrypt state, while `[autocrypt]` is on.
#[derive(Clone)]
pub struct State {
    pub peers: Arc<Peers>,
    /// `prefer_encrypt` in the configuration.
    prefer: Option<bool>,
}

impl State {
    pub fn new(peers: Arc<Peers>, prefer: Option<bool>) -> Self {
        Self { peers, prefer }
    }

    /// Does the user want encryption by default, with those who want it too?
    pub fn mutual(&self) -> bool {
        self.prefer.or_else(|| self.peers.prefer_encrypt().ok().flatten()).unwrap_or(false)
    }

    /// The key Tern created or imported, as if it was in the configuration.
    pub fn own_key(&self) -> Option<PgpConfig> {
        let key = self.peers.own_key().map_err(|e| warn!("{e}")).ok().flatten()?;
        Some(PgpConfig { key, sign_by_default: false, encrypt_when_possible: false, encrypt_subject: true })
    }

    /// The best known key for checking somebody's signatures.
    pub fn verification_key(&self, addr: &str) -> Option<Vec<u8>> {
        let peer = self.peers.peer(addr).map_err(|e| warn!("{e}")).ok().flatten()?;
        peer.key.or(peer.gossip_key)
    }
}

/// Messages read between two writes.
const BATCH: usize = 200;

/// Learn from the headers of received mail that wasn't read yet. Mail in the
/// junk folder doesn't count.
pub fn learn_all(acc: &AccountRt, state: &State) -> Result<(), String> {
    let hashes: HashMap<u64, String> = acc
        .store
        .received_blobs()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter_map(|h| Some((blobs::short_key(&h)?, h)))
        .collect();
    let unread = state.peers.unread(hashes.keys().copied()).map_err(|e| e.to_string())?;
    for chunk in unread.chunks(BATCH) {
        let mut found = Vec::with_capacity(chunk.len());
        for id in chunk {
            if acc.is_stopped() {
                return Ok(());
            }
            // Missing files are downloaded and read later.
            let Ok(raw) = acc.blobs.get(&hashes[id]) else { continue };
            found.push((*id, sighting(acc, &raw)));
        }
        state.peers.learn(&found).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn sighting(acc: &AccountRt, raw: &[u8]) -> Option<Sighting> {
    let read = || Sighting::read(raw, time::now_unix());
    let s = catch_unwind(AssertUnwindSafe(read)).unwrap_or_default()?;
    (s.from != canonical(&acc.config.config.email)).then_some(s)
}

/// Learn from a message about to be shown, so that its own key can be used.
pub fn learn_one(acc: &AccountRt, state: &State, blob: &str, raw: &[u8]) {
    let Some(id) = blobs::short_key(blob) else { return };
    let r = state.peers.unread([id]).and_then(|new| match new.is_empty() {
        true => Ok(()),
        false => state.peers.learn(&[(id, sighting(acc, raw))]),
    });
    if let Err(e) = r {
        warn!(account = %acc.id, "{e}");
    }
}

/// Learn the other recipients' keys from a decrypted message.
pub fn learn_gossip(acc: &AccountRt, state: &State, r: &Rendered) {
    let own = canonical(&acc.config.config.email);
    let others: Vec<Header> = r.gossip.iter().filter(|h| h.addr != own).cloned().collect();
    let now = time::now_unix();
    let date = if r.date > 0 { r.date.min(now) } else { now };
    if let Err(e) = state.peers.learn_gossip(&others, date) {
        warn!(account = %acc.id, "{e}");
    }
}

/// Is mail in this folder read for keys?
pub fn counts(acc: &AccountRt, folder: i64) -> bool {
    let role = acc.store.folder(folder).ok().flatten().and_then(|f| f.role);
    !matches!(role, Some(FolderRole::Junk | FolderRole::Drafts))
}

/// Whether gpg can encrypt to a key: asked again only after a while, as the
/// composer wants to know while the user types.
async fn is_usable(gpg: &Gpg, key: &[u8]) -> bool {
    static KNOWN: LazyLock<Mutex<HashMap<String, (bool, Instant)>>> = LazyLock::new(Mutex::default);
    const KEEP: Duration = Duration::from_secs(600);
    let hash = blobs::hash(key);
    let known = KNOWN.lock().unwrap_or_else(|p| p.into_inner()).get(&hash).copied();
    if let Some((usable, at)) = known
        && at.elapsed() < KEEP
    {
        return usable;
    }
    let usable = match gpg.is_usable(key).await {
        Ok(usable) => usable,
        // Not the key's fault.
        Err(_) => return false,
    };
    let mut known = KNOWN.lock().unwrap_or_else(|p| p.into_inner());
    known.retain(|_, (_, at)| at.elapsed() < KEEP);
    known.insert(hash, (usable, Instant::now()));
    usable
}

/// See [`advise`]; for recipients without a key in the user's keyring.
pub async fn advice(state: &State, gpg: &Gpg, addr: &str, mutual: bool) -> (Advice, Option<Vec<u8>>) {
    let peer = state.peers.peer(addr).unwrap_or_else(|e| {
        warn!("{e}");
        None
    });
    let known: Vec<Vec<u8>> =
        peer.clone().map(|p| [p.key, p.gossip_key].into_iter().flatten().collect()).unwrap_or_default();
    let mut usable = Vec::new();
    for key in known {
        if is_usable(gpg, &key).await {
            usable.push(key);
        }
    }
    advise(peer.as_ref(), mutual, |k| usable.iter().any(|u| u == k))
}

/// What a message from this account needs: the header field, and the keys of
/// `recipients` as far as they are known.
pub async fn for_sending(who: &Identity, state: &State, gpg: &Gpg, recipients: &[String]) -> compose::Autocrypt {
    let mut keys = HashMap::new();
    for r in recipients {
        if let (_, Some(key)) = advice(state, gpg, r, false).await {
            keys.insert(canonical(r), key);
        }
    }
    compose::Autocrypt { header: header(who, state, gpg).await, keys }
}

/// The `Autocrypt` field. Mail must not fail because of it: without, it is
/// just mail without a key.
async fn header(who: &Identity, state: &State, gpg: &Gpg) -> Option<String> {
    let own = who.pgp.as_ref()?;
    let email = &who.from.email;
    // The subkey for signing is only needed to check signatures.
    for signing in [true, false] {
        let key = match gpg.export_minimal(&own.key, email, signing).await {
            Ok(key) => key,
            Err(e) => {
                warn!("no Autocrypt header: {e}");
                return None;
            }
        };
        let header = Header { addr: canonical(email), mutual: state.mutual(), key };
        if let Some(value) = header.format() {
            return Some(value);
        }
    }
    warn!("no Autocrypt header: the key {} is too large (more than 10 KB)", own.key);
    None
}

/// A setup message for this account?
pub fn setup_info(acc: &AccountRt, raw: &[u8], r: &Rendered) -> Option<SetupInfo> {
    r.headers.iter().find(|(name, _)| name.eq_ignore_ascii_case(setup::HEADER))?;
    Some(match setup::read(&tern_core::headers::parse_message(raw)?, &acc.config.config.email)? {
        Ok(m) => SetupInfo { damaged: false, code_begins: m.code_begins },
        Err(_) => SetupInfo { damaged: true, code_begins: String::new() },
    })
}

impl Inner {
    pub(crate) async fn autocrypt(&self, account: &str, action: AutocryptAction) -> AutocryptReply {
        let mut reply = AutocryptReply::default();
        if let Err(e) = self.autocrypt_action(account, action, &mut reply).await {
            reply.error = e;
        }
        // The state after the action, whatever came of it.
        if let Ok(who) = self.identity(account)
            && let Some(state) = who.acc.autocrypt()
        {
            reply.enabled = true;
            reply.key = who.pgp.map(|p| p.key).unwrap_or_default();
            reply.key_from_config = who.pgp_configured;
            reply.prefer_encrypt = state.mutual();
            reply.peers = state.peers.count().unwrap_or_default();
        }
        reply
    }

    async fn autocrypt_action(
        &self,
        account: &str,
        action: AutocryptAction,
        reply: &mut AutocryptReply,
    ) -> Result<(), String> {
        let who = self.identity(account)?;
        let Some(state) = who.acc.autocrypt() else {
            return if action == AutocryptAction::Status {
                Ok(())
            } else {
                Err("Autocrypt is off for this account ([autocrypt] in its configuration)".into())
            };
        };
        let gpg = self.crypto().gpg;
        match action {
            AutocryptAction::Status => Ok(()),
            AutocryptAction::CreateKey => create_key(&who, &state, &gpg).await,
            AutocryptAction::SendSetup => {
                reply.code = send_setup(&who, &state, &gpg).await?;
                Ok(())
            }
            AutocryptAction::Import { message, code } => {
                let m = who.acc.store.message(message).map_err(|e| e.to_string())?.ok_or("message not found")?;
                let raw = who.acc.read_blob(m.blob.as_deref()).map_err(|e| e.to_string())?;
                let raw = raw.ok_or("the message is not downloaded yet; try again in a moment")?;
                import(&who, &state, &gpg, &raw, &code).await
            }
        }
    }
}

async fn create_key(who: &Identity, state: &State, gpg: &Gpg) -> Result<(), String> {
    let email = &who.from.email;
    if let Some(own) = &who.pgp {
        return Err(format!("this account has a key already: {}", own.key));
    }
    if let Some(key) = gpg.secret_key_for(email).await.map_err(|e| e.to_string())? {
        return Err(format!(
            "there is a key for {email} in your keyring. To use it, add this to the account's configuration:\n\n\
             [pgp]\nkey = \"{key}\""
        ));
    }
    let name: String = who.from.name.iter().flat_map(|n| n.chars()).filter(|c| !"<>()\"".contains(*c)).collect();
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let user_id = if name.is_empty() { format!("<{email}>") } else { format!("{name} <{email}>") };
    let key = gpg.create_key(&user_id).await.map_err(|e| e.to_string())?;
    state.peers.set_own_key(&key).map_err(|e| e.to_string())
}

/// Send the user's secret key to themselves. Returns the code that opens it.
async fn send_setup(who: &Identity, state: &State, gpg: &Gpg) -> Result<String, String> {
    let own = who.pgp.as_ref().ok_or("this account has no key yet")?;
    let email = &who.from.email;
    let secret = gpg.export_secret(&own.key, email).await.map_err(|e| e.to_string())?;
    let code = setup::new_code(crate::oauth::fill_random);
    let payload = setup::payload(&secret, state.mutual());
    let encrypted = gpg.encrypt_with_password(payload.as_bytes(), &code).await.map_err(|e| e.to_string())?;

    let boundary = format!("=_{}", mime::random_token());
    let content = format!(
        "Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n\
         --{boundary}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n\
         --{boundary}\r\nContent-Type: {}\r\n\
         Content-Disposition: attachment; filename=\"autocrypt-setup-message.html\"\r\n\r\n{}\r\n\
         --{boundary}--\r\n",
        setup::EXPLANATION.replace('\n', "\r\n"),
        setup::CONTENT_TYPE,
        setup::attachment(&encrypted, &code).replace("\r\n", "\n").replace('\n', "\r\n"),
    );
    let draft = crate::Draft { subject: setup::SUBJECT.into(), ..Default::default() };
    // Others check that To is the same as From, so without a name.
    let me = tern_core::Address { name: None, email: email.clone() };
    let mut headers = compose::headers(&draft, &me, vec![me.clone()], Vec::new());
    headers.extra.push((setup::HEADER.into(), setup::VERSION.into()));
    headers.extra.extend(header(who, state, gpg).await.map(|h| ("Autocrypt".to_owned(), h)));
    let raw = mime::message(&headers, content.as_bytes());
    let meta = tern_smtp::OutboxMeta {
        from: email.clone(),
        recipients: vec![email.clone()],
        subject: setup::SUBJECT.into(),
        queued_at: time::now_unix(),
        attempts: 0,
        last_error: None,
        failed: false,
        // It arrives in the inbox.
        save_to_sent: false,
        reply_to_message: None,
        draft_state: String::new(),
        forwarded_message: None,
    };
    who.acc.outbox.enqueue(&raw, &meta).map_err(|e| format!("cannot write to the outbox: {e}"))?;
    who.acc.request(Request::Outbox);
    Ok(code)
}

async fn import(who: &Identity, state: &State, gpg: &Gpg, raw: &[u8], code: &str) -> Result<(), String> {
    let email = &who.from.email;
    let parsed = tern_core::headers::parse_message(raw).ok_or("the message cannot be read")?;
    let message = setup::read(&parsed, email).ok_or("this is not a setup message for this account")??;
    let opened = gpg
        .decrypt_with_password(message.encrypted.as_bytes(), &setup::clean_code(code))
        .await
        .map_err(|_| "The code is not right. Enter all 36 digits as the other program shows them.")?;
    let (secret, prefer) = setup::open_payload(&opened).ok_or("the message doesn't contain a key that Tern can use")?;
    let key = gpg.import_secret(&secret).await.map_err(|e| format!("the key could not be imported: {e}"))?;
    if !gpg.key_is_for(&key, email).await.map_err(|e| e.to_string())? {
        return Err(format!("the key {key} was added to your keyring, but it isn't for {email}, so it is not used"));
    }
    if let Some(own) = who.pgp.as_ref().filter(|p| who.pgp_configured && !same_key(&p.key, &key)) {
        return Err(format!(
            "the key {key} was added to your keyring, but the configuration of this account says to use {}",
            own.key
        ));
    }
    if let Err(e) = gpg.trust_own_key(&key).await {
        warn!("cannot mark the imported key as the user's own: {e}");
    }
    state.peers.set_own_key(&key).map_err(|e| e.to_string())?;
    if let Some(mutual) = prefer {
        state.peers.set_prefer_encrypt(mutual).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// `configured` may be just the end of the fingerprint.
fn same_key(configured: &str, fingerprint: &str) -> bool {
    let id = configured.trim_start_matches("0x").trim_start_matches("0X").to_ascii_uppercase();
    fingerprint.to_ascii_uppercase().ends_with(&id)
}

impl AccountRt {
    pub fn autocrypt(&self) -> Option<State> {
        self.autocrypt.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    /// Turn Autocrypt on or off, as configured.
    pub fn set_autocrypt(&self, config: Option<&tern_config::AutocryptConfig>) {
        let mut current = self.autocrypt.lock().unwrap_or_else(|p| p.into_inner());
        let peers = match (&*current, config) {
            (_, None) => {
                *current = None;
                return;
            }
            (Some(state), _) => state.peers.clone(),
            (None, _) => match Peers::open(&self.dir.join("autocrypt.sqlite")) {
                Ok(peers) => Arc::new(peers),
                Err(e) => {
                    warn!(account = %self.id, "no Autocrypt: {e}");
                    return;
                }
            },
        };
        let started = current.is_none();
        *current = config.map(|c| State::new(peers, c.prefer_encrypt));
        if started {
            self.wake_index();
        }
    }
}
