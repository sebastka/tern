//! Autocrypt between three people, through the `App` facade and the test
//! server (`testenv/compose.yaml`). Run with
//! `TERN_TEST_JMAP=http://127.0.0.1:18080 cargo test -p tern-app --test autocrypt`.
//! Users 14 to 16.

use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tern_app::*;
use tern_core::backend::MailBackend;
use tern_jmap::{JmapBackend, JmapClient, JmapSettings, Login};

const ANN: &str = "jmap14@example.org";
const BOB: &str = "jmap15@example.org";
const CLEO: &str = "jmap16@example.org";

fn empty_mailbox(url: &str, user: &str) {
    let dir = tempfile::tempdir().unwrap();
    let login = Login::Password { username: user.into(), password: "pass".into() };
    let settings = JmapSettings { url: url.into(), login, tls: tern_imap::tls_config() };
    let mut b = JmapBackend::new(JmapClient::new(settings).unwrap(), &dir.path().join("t.sqlite")).unwrap();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        for f in b.list_folders().await.unwrap() {
            let uids = b.uids(&f.name).await.unwrap();
            b.expunge(&f.name, &uids).await.unwrap();
        }
    });
}

/// Somebody's computer: Tern with an empty keyring.
struct Computer {
    app: App,
    rx: mpsc::Receiver<Event>,
    keyring: tempfile::TempDir,
    _root: tempfile::TempDir,
}

impl Computer {
    fn new(url: &str, email: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let keyring = tempfile::Builder::new().prefix("ta").tempdir_in("/tmp").unwrap();
        let wrapper = root.path().join("gpg-test");
        std::fs::write(&wrapper, format!("#!/bin/sh\nexec gpg --homedir {} \"$@\"\n", keyring.path().display()))
            .unwrap();
        std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let dirs = tern_config::Dirs::rooted(root.path());
        let accounts = dirs.config.join("profiles/test/accounts");
        std::fs::create_dir_all(&accounts).unwrap();
        std::fs::write(dirs.config.join("tern.toml"), format!("[gpg]\nprogram = \"{}\"\n", wrapper.display())).unwrap();
        let config = format!(
            "name = \"Local\"\nemail = \"{email}\"\n[jmap]\nurl = \"{url}\"\npassword.command = \"echo pass\"\n\
             [autocrypt]\nprefer_encrypt = true\n"
        );
        std::fs::write(accounts.join("local.toml"), config).unwrap();
        let (tx, rx) = mpsc::channel();
        let app = App::with_dirs(dirs, move |e| {
            let _ = tx.send(e);
        });
        app.open_profile("test").unwrap();
        let c = Self { app, rx, keyring, _root: root };
        c.wait("online", |e| matches!(e, Event::AccountStatus { state: AccountState::Online, .. }).then_some(()));
        c
    }

    fn wait<T>(&self, what: &str, mut f: impl FnMut(Event) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(e) => {
                    if let Some(found) = f(e) {
                        return found;
                    }
                }
                Err(_) => panic!("timed out waiting for {what}"),
            }
        }
    }

    fn autocrypt(&self, action: AutocryptAction) -> AutocryptReply {
        let id = self.app.autocrypt("local", action);
        self.wait("Autocrypt", |e| match e {
            Event::AutocryptReply(r) if r.request == id => Some(r),
            _ => None,
        })
    }

    fn send(&self, draft: Draft) {
        self.app.send(draft);
        self.wait("sending", |e| match e {
            Event::DraftQueued { error, .. } => {
                assert_eq!(error, "");
                None
            }
            Event::SendResult { ok, text } => {
                assert!(ok, "{text}");
                Some(())
            }
            _ => None,
        });
    }

    fn write(&self, to: &str, subject: &str, encrypt: bool) {
        let draft = self.app.new_draft("local");
        self.send(Draft {
            to: to.into(),
            subject: subject.into(),
            body: format!("text of {subject}"),
            encrypt,
            sign: encrypt,
            ..draft
        });
    }

    /// Wait for a message in the inbox and open it. The list doesn't know an
    /// encrypted subject yet: open such a message to find out.
    fn open(&self, subject: &str) -> MessageView {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let inbox = self.app.folder_tree().into_iter().find(|n| n.role == "inbox");
            let found = inbox.and_then(|n| {
                let key = FolderKey { account: "local".into(), folder: n.folder };
                let count = self.app.open_list(key, false, "", false, Default::default());
                self.app.list_rows(0, count).into_iter().find(|r| r.subject == subject || r.subject == "[...]")
            });
            if let Some(row) = found {
                self.app.open_message(row.key, false);
                let view = self.wait("the message", |e| match e {
                    Event::MessageLoaded(v) if !v.body_missing => Some(v),
                    _ => None,
                });
                if view.subject == subject || view.decryption_failed {
                    return view;
                }
            }
            assert!(Instant::now() < deadline, "no message {subject:?}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn keys_for(&self, to: &str) -> RecipientKeys {
        self.app.recipient_keys("local", CryptoMethod::OpenPgp, to, "", "")
    }

    fn public_keys(&self) -> usize {
        let out = Command::new("gpg").arg("--homedir").arg(self.keyring.path()).args(["--with-colons", "-k"]).output();
        String::from_utf8_lossy(&out.unwrap().stdout).lines().filter(|l| l.starts_with("pub:")).count()
    }
}

impl Drop for Computer {
    fn drop(&mut self) {
        self.app.close_profile();
        let _ = Command::new("gpgconf").arg("--homedir").arg(self.keyring.path()).args(["--kill", "all"]).status();
    }
}

#[test]
fn keys_travel_with_the_mail() {
    let Ok(url) = std::env::var("TERN_TEST_JMAP") else { return };
    if Command::new("gpg").arg("--version").output().is_err() {
        return;
    }
    // Different mailboxes and computers: nothing to wait for.
    let [ann, bob, cleo] = std::thread::scope(|s| {
        [ANN, BOB, CLEO]
            .map(|who| {
                let url = &url;
                s.spawn(move || {
                    empty_mailbox(url, who);
                    let c = Computer::new(url, who);
                    let none = c.autocrypt(AutocryptAction::Status);
                    assert!(none.enabled && none.prefer_encrypt && none.key.is_empty(), "{none:?}");
                    let r = c.autocrypt(AutocryptAction::CreateKey);
                    assert_eq!((r.error.as_str(), r.key.len(), r.key_from_config), ("", 40, false));
                    c
                })
            })
            .map(|t| t.join().unwrap())
    });
    assert!(!ann.autocrypt(AutocryptAction::CreateKey).error.is_empty());
    assert!(ann.app.accounts()[0].has_pgp_key);

    // Nobody knows anybody: in clear, but with the keys.
    assert_eq!(ann.keys_for(BOB).missing, [BOB]);
    bob.write(ANN, "I am Bob", false);
    cleo.write(ANN, "I am Cleo", false);
    let view = ann.open("I am Bob");
    assert!(!view.encrypted && view.headers.iter().any(|h| h.name == "Autocrypt"));
    ann.open("I am Cleo");
    let both = format!("{BOB}, {CLEO}");
    let keys = ann.keys_for(&both);
    assert!(keys.encrypt && keys.missing.is_empty() && keys.unsure.is_empty(), "{keys:?}");
    // One more recipient without a key.
    assert!(!ann.keys_for(&format!("{BOB}, x@example.org")).encrypt);

    // Encrypted; Bob gets Cleo's key from it.
    assert_eq!(bob.keys_for(CLEO).missing, [CLEO]);
    ann.write(&both, "To both", true);
    let view = bob.open("To both");
    assert!(view.encrypted && !view.decryption_failed && view.text.contains("text of To both"), "{}", view.text);
    assert_eq!(view.signature, SignatureState::Warning, "{}", view.signature_text);
    assert!(view.signature_text.contains("Autocrypt"), "{}", view.signature_text);
    let keys = bob.keys_for(CLEO);
    assert_eq!((keys.missing.len(), keys.unsure.as_slice(), keys.encrypt), (0, &[CLEO.to_owned()][..], false));

    // So his answer to all is encrypted and signed without him doing anything.
    bob.app.prepare_reply(view.key, ReplyMode::ReplyAll);
    let draft = bob.wait("the reply", |e| if let Event::ComposeReady(d) = e { Some(d) } else { None });
    assert!(draft.encrypt && draft.sign && draft.encryption_required);
    bob.send(Draft { body: "answer to all".into(), ..draft });
    for c in [&ann, &cleo] {
        let view = c.open("Re: To both");
        assert!(view.encrypted && view.text.contains("answer to all"), "{}", view.text);
        assert!(view.signature_text.contains("Autocrypt"), "{}", view.signature_text);
    }
    // Everybody's keyring only has their own key.
    assert_eq!([&ann, &bob, &cleo].map(Computer::public_keys), [1, 1, 1]);

    // Ann gets another computer.
    let sent = ann.autocrypt(AutocryptAction::SendSetup);
    assert_eq!((sent.error.as_str(), sent.code.len()), ("", 44));
    let new = Computer::new(&url, ANN);
    assert!(new.open("Re: To both").decryption_failed);
    let view = new.open("Autocrypt Setup Message");
    let info = view.setup.expect("offered for import");
    assert!(!info.damaged && sent.code.starts_with(&info.code_begins) && info.code_begins.len() == 2);
    let message = view.key.id;
    let import = |code: &str| new.autocrypt(AutocryptAction::Import { message, code: code.into() });
    let wrong = import("0000-0000-0000-0000-0000-0000-0000-0000-0000");
    assert!(wrong.error.contains("code is not right") && wrong.key.is_empty(), "{wrong:?}");
    let done = import(&sent.code.replace('-', " "));
    assert_eq!((done.error.as_str(), &done.key), ("", &sent.key));
    let view = new.open("Re: To both");
    assert!(view.encrypted && view.text.contains("answer to all"), "{}", view.text);
}
