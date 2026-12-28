//! A JMAP account through the `App` facade, against the test server
//! (`testenv/compose.yaml`). Run with
//! `TERN_TEST_JMAP=http://127.0.0.1:18080 cargo test -p tern-app --test jmap`.
//! Users 11 to 13; `crates/tern-jmap/tests` has others.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use tern_app::*;
use tern_core::Flags;
use tern_core::backend::MailBackend;
use tern_jmap::{JmapBackend, JmapClient, JmapSettings, Login};

fn wait_for(rx: &mpsc::Receiver<Event>, what: &str, mut f: impl FnMut(&Event) -> bool) -> Event {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(e) if f(&e) => return e,
            Ok(_) => {}
            Err(_) => panic!("timed out waiting for {what}"),
        }
    }
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The server as another client sees it.
struct Server {
    rt: tokio::runtime::Runtime,
    backend: JmapBackend,
    _dir: tempfile::TempDir,
}

impl Server {
    fn new(url: &str, user: &str) -> Self {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let login = Login::Password { username: user.into(), password: "pass".into() };
        let settings = JmapSettings { url: url.into(), login, tls: tern_imap::tls_config() };
        let client = JmapClient::new(settings).unwrap();
        let mut backend = JmapBackend::new(client, &dir.path().join("t.sqlite")).unwrap();
        rt.block_on(async {
            for f in backend.list_folders().await.unwrap() {
                let uids = backend.uids(&f.name).await.unwrap();
                backend.expunge(&f.name, &uids).await.unwrap();
            }
        });
        Self { rt, backend, _dir: dir }
    }

    fn append(&mut self, raw: &[u8]) {
        self.rt.block_on(self.backend.append("Inbox", Flags::empty(), raw)).unwrap();
    }

    fn flags(&mut self, folder: &str) -> Vec<Flags> {
        self.rt.block_on(async {
            self.backend.list_folders().await.unwrap();
            let flags = self.backend.fetch_flags(folder, None).await.unwrap_or_default();
            flags.into_iter().map(|f| f.flags).collect()
        })
    }
}

#[test]
fn read_reply_and_push() {
    let Ok(url) = std::env::var("TERN_TEST_JMAP") else { return };
    let mut server = Server::new(&url, "jmap11@example.org");
    let mut friend = Server::new(&url, "jmap12@example.org");
    let mail = |subject: &str| {
        format!(
            "From: Ann <jmap12@example.org>\r\nTo: jmap11@example.org\r\nSubject: {subject}\r\n\
             Message-ID: <{subject}@example.org>\r\nDate: Sat, 04 Oct 2026 10:00:00 +0000\r\n\r\nHello\r\n"
        )
        .into_bytes()
    };
    server.append(&mail("Welcome"));

    let root = tempfile::tempdir().unwrap();
    let dirs = tern_config::Dirs::rooted(root.path());
    let accounts = dirs.config.join("profiles/test/accounts");
    std::fs::create_dir_all(&accounts).unwrap();
    // No [smtp], and polling too rarely to matter: mail goes out through JMAP
    // and changes are pushed.
    let config = format!(
        "name = \"Local\"\nemail = \"jmap11@example.org\"\narchive = \"Archive/{{year}}\"\n\
         [sync]\npoll_interval_secs = 3600\n[jmap]\nurl = \"{url}\"\npassword.command = \"echo pass\"\n"
    );
    std::fs::write(accounts.join("local.toml"), config).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::with_dirs(dirs, move |e| {
        let _ = tx.send(e);
    });
    app.open_profile("test").unwrap();
    wait_for(&rx, "account online", |e| matches!(e, Event::AccountStatus { state: AccountState::Online, .. }));

    let inbox = app.folder_tree().into_iter().find(|n| n.role == "inbox").expect("inbox in tree");
    assert_eq!(inbox.unread, 1);
    let inbox = FolderKey { account: "local".into(), folder: inbox.folder };
    let count = || app.open_list(inbox.clone(), false, "", false, Default::default());
    assert_eq!(count(), 1);
    let key = app.list_rows(0, 1)[0].key.clone();
    app.open_message(key.clone(), false);
    let Event::MessageLoaded(view) = wait_for(&rx, "message", |e| matches!(e, Event::MessageLoaded(_))) else {
        unreachable!()
    };
    assert!(view.text.contains("Hello"));

    // Arrives by itself.
    server.append(&mail("Second"));
    until("the pushed message", || count() == 2);

    // A reply reaches the other user; the copy and the mark are on the server.
    app.prepare_reply(key.clone(), ReplyMode::Reply);
    let Event::ComposeReady(mut draft) = wait_for(&rx, "draft", |e| matches!(e, Event::ComposeReady(_))) else {
        unreachable!()
    };
    draft.body = format!("Thanks!{}", draft.body);
    app.send(draft);
    let Event::SendResult { ok, text } = wait_for(&rx, "send", |e| matches!(e, Event::SendResult { .. })) else {
        unreachable!()
    };
    assert!(ok, "{text}");
    until("the reply", || friend.flags("Inbox").len() == 1);
    until("the mark", || server.flags("Inbox").iter().any(|f| f.contains(Flags::ANSWERED)));
    let sent = app.folder_tree().into_iter().find(|n| n.role == "sent").unwrap();
    let sent = FolderKey { account: "local".into(), folder: sent.folder };
    until("the copy", || app.open_list(sent.clone(), false, "", false, Default::default()) == 1);
    assert_eq!(app.list_rows(0, 1)[0].subject, "Re: Welcome");
    assert_eq!(server.flags(&app.folder_tree().into_iter().find(|n| n.role == "sent").unwrap().path), [Flags::SEEN]);

    // Archive into a new folder.
    app.archive_messages(&[key]);
    until("the archived message", || server.flags("Archive/2026").len() == 1);
    assert_eq!(count(), 1);
}

#[test]
fn refused_mail_opens_again() {
    let Ok(url) = std::env::var("TERN_TEST_JMAP") else { return };
    drop(Server::new(&url, "jmap13@example.org"));
    let root = tempfile::tempdir().unwrap();
    let dirs = tern_config::Dirs::rooted(root.path());
    let accounts = dirs.config.join("profiles/test/accounts");
    std::fs::create_dir_all(&accounts).unwrap();
    // An address the server doesn't let this user send as.
    let config = format!(
        "name = \"Local\"\nemail = \"someone@example.com\"\n[jmap]\nurl = \"{url}\"\n\
         username = \"jmap13@example.org\"\npassword.command = \"echo pass\"\n"
    );
    std::fs::write(accounts.join("local.toml"), config).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::with_dirs(dirs, move |e| {
        let _ = tx.send(e);
    });
    app.open_profile("test").unwrap();
    wait_for(&rx, "account online", |e| matches!(e, Event::AccountStatus { state: AccountState::Online, .. }));
    let draft =
        Draft { account: "local".into(), to: "jmap12@example.org".into(), subject: "x".into(), ..Default::default() };
    app.send(draft);
    let e = wait_for(&rx, "refusal", |e| matches!(e, Event::SendResult { .. }));
    let Event::SendResult { ok, text } = e else { unreachable!() };
    assert!(!ok && text.contains("someone@example.com") && text.contains("open again"), "{text}");
}
