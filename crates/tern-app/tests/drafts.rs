//! Drafts through the `App` facade: autosave and crash recovery, saving to
//! the Drafts folder, and what may reach the disk unencrypted. The last test
//! needs the test servers (see `e2e.rs`), the others run offline.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tern_app::*;
use tern_core::Flags;
use tern_core::backend::MailBackend;
use tern_imap::{Credentials, ImapBackend, ImapSettings, Security};

struct Running {
    app: App,
    rx: mpsc::Receiver<Event>,
}

/// A profile with one account; `imap` and `smtp` are `host:port`.
fn configure(root: &Path, user: &str, imap: &str, smtp: &str, extra: &str) {
    let dirs = tern_config::Dirs::rooted(root);
    let acc_dir = dirs.config.join("profiles/test/accounts");
    std::fs::create_dir_all(&acc_dir).unwrap();
    let server = |addr: &str| {
        let (host, port) = addr.rsplit_once(':').unwrap();
        format!(
            "host = \"{host}\"\nport = {port}\ntls = \"insecure-plaintext\"\nusername = \"{user}\"\n\
             password.command = \"echo pass\"\n"
        )
    };
    let config = format!(
        "name = \"Local\"\nemail = \"{user}@example.org\"\n[imap]\n{}[smtp]\n{}{extra}",
        server(imap),
        server(smtp)
    );
    std::fs::write(acc_dir.join("local.toml"), config).unwrap();
}

fn start(root: &Path) -> Running {
    let (tx, rx) = mpsc::channel();
    let app = App::with_dirs(tern_config::Dirs::rooted(root), move |e| {
        let _ = tx.send(e);
    });
    app.open_profile("test").unwrap();
    Running { app, rx }
}

impl Running {
    fn wait<T>(&self, what: &str, mut f: impl FnMut(Event) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match self.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(e) => {
                    if let Some(t) = f(e) {
                        return t;
                    }
                }
                Err(_) => panic!("timed out waiting for {what}"),
            }
        }
    }

    fn composer(&self) -> Draft {
        self.wait("a composer", |e| match e {
            Event::ComposeReady(d) => Some(d),
            _ => None,
        })
    }

    fn save(&self, d: &Draft) -> Result<MessageKey, String> {
        let wanted = self.app.save_draft(d.clone());
        self.wait("draft saved", |e| match e {
            Event::DraftSaved { request, error, message } if request == wanted => Some(message.ok_or(error)),
            _ => None,
        })
    }
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn files_below(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().is_dir() {
            out.extend(files_below(&e.path()));
        } else {
            out.push(e.path());
        }
    }
    out
}

fn autosaves(root: &Path) -> Vec<PathBuf> {
    files_below(&tern_config::Dirs::rooted(root).profile_data("test").join("local/drafts"))
}

const NOWHERE: &str = "127.0.0.1:9";

#[test]
fn autosave_survives_a_crash_until_closed() {
    let root = tempfile::tempdir().unwrap();
    configure(root.path(), "me", NOWHERE, NOWHERE, "");
    let first = start(root.path());
    let mut d = first.app.new_draft("local");
    d.to = "half-typed@".into();
    d.body = "first words".into();
    // Several, so that some are still waiting when the newest is written and
    // Tern quits: they must not replace it.
    for _ in 0..50 {
        first.app.autosave_draft(d.clone());
    }
    d.body = "first words, and more".into();
    first.app.autosave_draft(d.clone());
    until("autosave", || {
        autosaves(root.path()).iter().any(|f| std::fs::read_to_string(f).is_ok_and(|s| s.contains("and more")))
    });
    // The process ends without the composer having been closed.
    drop(first);

    let second = start(root.path());
    let restored = second.composer();
    assert!(restored.recovered);
    assert_eq!((&restored.to, &restored.body, &restored.id), (&d.to, &d.body, &d.id));
    // An autosave still running when the composer closes must not bring the
    // message back.
    for _ in 0..20 {
        second.app.autosave_draft(restored.clone());
    }
    second.app.close_draft(&restored.id);
    std::thread::sleep(Duration::from_millis(500));
    assert!(autosaves(root.path()).is_empty());
}

#[test]
fn saved_offline_and_edited_again() {
    let root = tempfile::tempdir().unwrap();
    configure(root.path(), "me", NOWHERE, NOWHERE, "");
    let r = start(root.path());
    let file = root.path().join("notes.txt");
    std::fs::write(&file, "attached notes").unwrap();

    let mut d = r.app.new_draft("local");
    d.bcc = "b@example.org".into();
    d.subject = "Plan".into();
    d.body = "v1".into();
    d.attachments = vec![file.to_str().unwrap().into()];
    let v1 = r.save(&d).unwrap();
    assert!(autosaves(root.path()).is_empty());
    std::fs::remove_file(&file).unwrap();

    r.app.edit_draft(v1.clone());
    let mut e = r.composer();
    assert_eq!((e.subject.as_str(), e.body.as_str(), e.bcc.as_str()), ("Plan", "v1", "b@example.org"));
    assert_eq!(e.draft_message, Some(v1));
    assert!(!e.recovered && e.attachments[0].ends_with("/notes.txt"));

    // Saving twice from the same composer leaves one version, with the
    // attachment that only exists in memory now.
    e.body = "v2".into();
    e.draft_message = Some(r.save(&e).unwrap());
    e.body = "v3".into();
    e.draft_message = Some(r.save(&e).unwrap());
    let drafts = r.app.folder_tree().into_iter().find(|n| n.name == "Drafts").unwrap();
    assert_eq!(drafts.total, 1);

    // Crash while editing the saved draft: its attachment is found again.
    e.body = "v4".into();
    r.app.autosave_draft(e.clone());
    until("autosave", || !autosaves(root.path()).is_empty());
    drop(r);
    let r = start(root.path());
    let restored = r.composer();
    assert_eq!((restored.body.as_str(), &restored.draft_message), ("v4", &e.draft_message));
    let last = r.save(&restored).unwrap();
    r.app.edit_draft(last.clone());
    let last_draft = r.composer();
    assert_eq!((last_draft.body.as_str(), last_draft.attachments.len()), ("v4", 1));
    r.app.open_message(last.clone(), false);
    let view = r.wait("message", |e| match e {
        Event::MessageLoaded(v) => Some(v),
        _ => None,
    });
    assert_eq!(r.app.attachment(&last, view.attachments[0].index).unwrap().1, b"attached notes");
}

#[test]
fn drafts_to_be_encrypted_never_reach_the_disk_in_clear() {
    if Command::new("gpg").arg("--version").output().is_err() {
        return;
    }
    let home = tempfile::Builder::new().prefix("td").tempdir_in("/tmp").unwrap();
    let gpg = |args: &[&str]| Command::new("gpg").arg("--homedir").arg(home.path()).args(args).output().unwrap();
    let made = gpg(&[
        "--batch",
        "--pinentry-mode",
        "loopback",
        "--passphrase",
        "",
        "--quick-gen-key",
        "Me <me@example.org>",
        "default",
        "default",
        "never",
    ]);
    assert!(made.status.success());
    let keys = String::from_utf8(gpg(&["--with-colons", "--list-keys"]).stdout).unwrap();
    let fpr = keys.lines().find(|l| l.starts_with("fpr:")).unwrap().split(':').nth(9).unwrap().to_owned();

    let root = tempfile::tempdir().unwrap();
    // The app runs the configured gpg with the throwaway keyring.
    let wrapper = root.path().join("gpg-test");
    std::fs::write(&wrapper, format!("#!/bin/sh\nexec gpg --homedir {} \"$@\"\n", home.path().display())).unwrap();
    std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let config = tern_config::Dirs::rooted(root.path()).config;
    let data = tern_config::Dirs::rooted(root.path()).profile_data("test");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("tern.toml"), format!("[gpg]\nprogram = \"{}\"\n", wrapper.display())).unwrap();
    let pgp = format!("[pgp]\nkey = \"{fpr}\"\nencrypt_when_possible = true\n");
    configure(root.path(), "me", NOWHERE, NOWHERE, &pgp);
    // Uncompressed, so the search below sees the text.
    std::fs::write(config.join("profiles/test/profile.toml"), "[store]\ncompress = false\n").unwrap();

    let secret = "xyzzy-the-secret-plan";
    let leaks = || -> Vec<PathBuf> {
        files_below(&data)
            .into_iter()
            .filter(|f| std::fs::read(f).is_ok_and(|d| d.windows(secret.len()).any(|w| w == secret.as_bytes())))
            .collect()
    };

    let r = start(root.path());
    // No recipients yet, so Encrypt is still off: but it may be on later.
    let mut d = r.app.new_draft("local");
    assert!(!d.encrypt);
    d.body = secret.into();
    d.subject = format!("About {secret}");
    r.app.autosave_draft(d.clone());
    until("autosave", || !autosaves(root.path()).is_empty());
    assert_eq!(leaks(), Vec::<PathBuf>::new());
    drop(r);

    let r = start(root.path());
    let restored = r.composer();
    assert_eq!(restored.body, secret);
    let key = r.save(&restored).unwrap();
    assert_eq!(leaks(), Vec::<PathBuf>::new());
    // The list knows the subject only while it has seen the message decrypted.
    let subject = |r: &Running| {
        let folder = r.app.folder_tree().into_iter().find(|n| n.path == "Drafts").unwrap().folder;
        r.app.open_list(FolderKey { account: "local".into(), folder }, false, "", false, Default::default());
        r.app.list_rows(0, 1)[0].subject.clone()
    };
    assert_eq!(subject(&r), restored.subject);
    drop(r);
    // After a restart, it is decrypted again without opening the message...
    let r = start(root.path());
    until("the subject", || subject(&r) == restored.subject);
    assert_eq!(leaks(), Vec::<PathBuf>::new());
    drop(r);
    // ...unless that is off.
    let off = format!("[gpg]\nprogram = \"{}\"\n[ui.message_list]\ndecrypt_subjects = false\n", wrapper.display());
    std::fs::write(config.join("tern.toml"), off).unwrap();
    let r = start(root.path());
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(subject(&r), "[...]");
    r.app.open_message(key.clone(), false);
    until("the decrypted subject", || r.app.list_rows(0, 1)[0].subject == restored.subject);
    r.app.edit_draft(key);
    let mut d = r.composer();
    assert_eq!((d.body.as_str(), &d.subject), (secret, &restored.subject));

    // Waiting in the outbox: the server can't be reached.
    d.to = "me@example.org".into();
    d.encrypt = true;
    r.app.send(d);
    let error = r.wait("queued", |e| match e {
        Event::DraftQueued { error, .. } => Some(error.clone()),
        _ => None,
    });
    assert_eq!(error, "");
    assert!(files_below(&data).iter().any(|f| f.to_string_lossy().contains("outbox")));
    assert_eq!(leaks(), Vec::<PathBuf>::new());
    drop(r);

    // Quoting decrypted mail without a key to encrypt the draft to: refused,
    // with a reason, rather than stored in clear.
    configure(root.path(), "me", NOWHERE, NOWHERE, "");
    let r = start(root.path());
    let mut d = r.app.new_draft("local");
    d.body = secret.into();
    d.encryption_required = true;
    assert!(r.save(&d).unwrap_err().contains("no PGP key"));
    r.app.autosave_draft(d);
    r.wait("a warning", |e| match e {
        Event::Error { text } if text.contains("not being autosaved") => Some(()),
        _ => None,
    });
    assert_eq!(leaks(), Vec::<PathBuf>::new());
    drop(r);
    let _ = Command::new("gpgconf").arg("--homedir").arg(home.path()).args(["--kill", "all"]).output();
}

#[test]
fn drafts_folder_on_the_server() {
    let (Ok(imap), Ok(smtp)) = (std::env::var("TERN_TEST_IMAP"), std::env::var("TERN_TEST_SMTP")) else { return };
    let user = format!("drafts-{}", std::process::id());
    let root = tempfile::tempdir().unwrap();
    configure(root.path(), &user, &imap, &smtp, "");
    let (host, port) = imap.rsplit_once(':').unwrap();
    let settings = ImapSettings {
        host: host.into(),
        port: port.parse().unwrap(),
        security: Security::Plaintext,
        username: user,
        credentials: Credentials::Password("pass".into()),
        compress: true,
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    // Bodies in Drafts on the server, and whether all have \Draft.
    let on_server = || -> (Vec<String>, bool) {
        rt.block_on(async {
            let mut b = ImapBackend::new(settings.clone());
            if b.select("Drafts").await.is_err() {
                return (Vec::new(), true);
            }
            let uids = b.uids("Drafts").await.unwrap();
            if uids.is_empty() {
                return (Vec::new(), true);
            }
            let bodies = b.fetch_bodies("Drafts", &uids).await.unwrap();
            let flags = b.fetch_flags("Drafts", None).await.unwrap();
            let text = bodies.into_iter().map(|(_, raw)| String::from_utf8(raw).unwrap()).collect();
            (text, flags.iter().all(|f| f.flags.contains(Flags::DRAFT)))
        })
    };

    let r = start(root.path());
    let online = |e| matches!(e, Event::AccountStatus { state: AccountState::Online, .. }).then_some(());
    r.wait("online", online);
    let mut d = r.app.new_draft("local");
    d.to = "ann@example.org".into();
    d.bcc = "hidden@example.org".into();
    d.subject = "Server draft".into();
    d.body = "version one".into();
    d.draft_message = Some(r.save(&d).unwrap());
    until("first version on the server", || {
        let (msgs, flagged) = on_server();
        flagged && msgs.len() == 1 && msgs[0].contains("version one") && msgs[0].contains("Bcc: hidden@example.org")
    });
    d.body = "version two".into();
    let key = r.save(&d).unwrap();
    until("only the second version", || {
        let (msgs, _) = on_server();
        msgs.len() == 1 && msgs[0].contains("version two")
    });

    r.app.edit_draft(key);
    let d = r.composer();
    r.app.send(d);
    let sent = r.wait("sent", |e| match e {
        Event::SendResult { ok, text } => Some((ok, text)),
        _ => None,
    });
    assert!(sent.0, "{}", sent.1);
    until("the draft is gone once sent", || on_server().0.is_empty());
    assert!(autosaves(root.path()).is_empty());
}

/// An SMTP server that rejects every recipient.
fn rejecting_smtp() -> String {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut out = stream.try_clone().unwrap();
            let _ = out.write_all(b"220 test\r\n");
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let answer: &[u8] = match line.get(..4).unwrap_or_default().to_ascii_uppercase().as_str() {
                    "EHLO" => b"250-test\r\n250 AUTH PLAIN LOGIN\r\n",
                    "AUTH" => b"235 ok\r\n",
                    "RCPT" => b"550 no such user\r\n",
                    _ => b"250 ok\r\n",
                };
                if out.write_all(answer).is_err() {
                    break;
                }
            }
        }
    });
    addr
}

#[test]
fn rejected_mail_opens_again() {
    let root = tempfile::tempdir().unwrap();
    configure(root.path(), "me", NOWHERE, &rejecting_smtp(), "");
    let r = start(root.path());
    let mut d = r.app.new_draft("local");
    d.to = "typo@example.org".into();
    d.bcc = "hidden@example.org".into();
    d.subject = "Important".into();
    d.body = "**long** text".into();
    d.format = BodyFormat::Markdown;
    d.draft_message = Some(r.save(&d).unwrap());
    r.app.send(d);
    let back = r.composer();
    assert!(back.recovered);
    assert_eq!((back.to.as_str(), back.bcc.as_str()), ("typo@example.org", "hidden@example.org"));
    assert_eq!((back.body.trim_end(), back.format), ("**long** text", BodyFormat::Markdown));
    // On disk once: as the autosave of that composer.
    let left = files_below(&tern_config::Dirs::rooted(root.path()).profile_data("test").join("local/outbox"));
    assert_eq!(left, Vec::<PathBuf>::new());
    assert_eq!(autosaves(root.path()).len(), 1);
}
