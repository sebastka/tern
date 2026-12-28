//! End-to-end through the `App` facade against the test servers
//! (`testenv/compose.yaml`). Run with
//! `TERN_TEST_IMAP=127.0.0.1:31143 TERN_TEST_SMTP=127.0.0.1:1025 cargo test -p tern-app --test e2e`.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use tern_app::*;
use tern_core::Flags;
use tern_core::backend::MailBackend;
use tern_imap::{Credentials, ImapBackend, ImapSettings, Security};

struct Env {
    _root: tempfile::TempDir,
    app: App,
    rx: mpsc::Receiver<Event>,
}

fn wait_for(rx: &mpsc::Receiver<Event>, what: &str, mut f: impl FnMut(&Event) -> bool) -> Event {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(e) if f(&e) => return e,
            Ok(_) => {}
            Err(_) => panic!("timed out waiting for {what}"),
        }
    }
}

fn setup(user: &str) -> Option<(Env, ImapSettings)> {
    let imap = std::env::var("TERN_TEST_IMAP").ok()?;
    let smtp = std::env::var("TERN_TEST_SMTP").ok()?;
    let (ih, ip) = imap.rsplit_once(':')?;
    let (sh, sp) = smtp.rsplit_once(':')?;
    let root = tempfile::tempdir().ok()?;
    let dirs = tern_config::Dirs::rooted(root.path());
    let acc_dir = dirs.config.join("profiles/test/accounts");
    std::fs::create_dir_all(&acc_dir).ok()?;
    let username = format!("{user}-{}", std::process::id());
    std::fs::write(
        acc_dir.join("local.toml"),
        format!(
            r#"name = "Local"
email = "{username}@example.org"
display_name = "Tester"
archive = "Archive/{{year}}"
[sync]
exclude_folders = ["Hidden/*"]
idle_folders = ["Lists/*"]
[imap]
host = "{ih}"
port = {ip}
tls = "insecure-plaintext"
username = "{username}"
password.command = "echo pass"
[smtp]
host = "{sh}"
port = {sp}
tls = "insecure-plaintext"
username = "{username}"
password.command = "echo pass"
"#
        ),
    )
    .ok()?;
    let (tx, rx) = mpsc::channel();
    let app = App::with_dirs(dirs, move |e| {
        let _ = tx.send(e);
    });
    let settings = ImapSettings {
        host: ih.into(),
        port: ip.parse().ok()?,
        security: Security::Plaintext,
        username,
        credentials: Credentials::Password("pass".into()),
        compress: true,
    };
    Some((Env { _root: root, app, rx }, settings))
}

#[test]
fn sync_read_and_send() {
    let Some((env, settings)) = setup("e2e") else { return };
    // Seed the server.
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let mut b = ImapBackend::new(settings.clone());
        let msg = b"From: Ann <ann@example.org>\r\nTo: tester@example.org\r\nSubject: Welcome\r\n\
Message-ID: <w@example.org>\r\nDate: Sat, 04 Oct 2026 10:00:00 +0000\r\nContent-Type: text/html\r\n\r\n\
<p>Hello <b>there</b><img src=\"https://tracker.example/p.gif\"></p>\r\n";
        b.append("INBOX", Flags::empty(), msg).await.unwrap();
    });

    let info = env.app.startup_info(None);
    assert_eq!(info.auto_profile.as_deref(), Some("test"));
    env.app.open_profile("test").unwrap();
    // A second instance can't open the same profile.
    let (tx2, _rx2) = mpsc::channel();
    let other = App::with_dirs(tern_config::Dirs::rooted(env._root.path()), move |e| {
        let _ = tx2.send(e);
    });
    assert!(matches!(other.open_profile("test"), Err(OpenError::AlreadyRunning(_))));
    drop(other);

    wait_for(&env.rx, "account online", |e| matches!(e, Event::AccountStatus { state: AccountState::Online, .. }));
    let tree = env.app.folder_tree();
    assert_eq!(tree[0].name, "Local");
    let inbox = tree.iter().find(|n| n.role == "inbox").expect("inbox in tree");
    assert_eq!(inbox.unread, 1);

    let count = env.app.open_list(
        FolderKey { account: "local".into(), folder: inbox.folder },
        true,
        "",
        false,
        Default::default(),
    );
    assert_eq!(count, 1);
    let rows = env.app.list_rows(0, 50);
    assert_eq!(rows[0].subject, "Welcome");
    assert!(rows[0].unread);

    env.app.open_message(rows[0].key.clone(), false);
    let Event::MessageLoaded(view) = wait_for(&env.rx, "message", |e| matches!(e, Event::MessageLoaded(_))) else {
        unreachable!()
    };
    assert!(view.has_html && view.has_remote_content && !view.remote_allowed);
    assert!(view.text.contains("Hello"));
    let (mime, html) = env.app.resource(&view.url).unwrap();
    assert!(mime.starts_with("text/html"));
    let html = String::from_utf8(html).unwrap();
    assert!(html.contains("<b>there</b>") && html.contains("default-src 'none'"));

    // Mark read: local first, then replayed.
    env.app.mark_read(std::slice::from_ref(&rows[0].key), true);
    wait_for(&env.rx, "list refresh", |e| matches!(e, Event::ListChanged { .. }));
    assert!(!env.app.list_rows(0, 1)[0].unread);

    // Reply and send; a copy lands in Sent on the server.
    env.app.prepare_reply(rows[0].key.clone(), ReplyMode::Reply);
    let Event::ComposeReady(mut draft) = wait_for(&env.rx, "draft", |e| matches!(e, Event::ComposeReady(_))) else {
        unreachable!()
    };
    assert_eq!(draft.subject, "Re: Welcome");
    assert_eq!(draft.to, "\"Ann\" <ann@example.org>");
    draft.body = format!("Thanks!{}", draft.body);
    let request = env.app.send(draft);
    let Event::DraftQueued { request: r, error } =
        wait_for(&env.rx, "queued", |e| matches!(e, Event::DraftQueued { .. }))
    else {
        unreachable!()
    };
    assert_eq!((r, error.as_str()), (request, ""));
    // A draft that can't be built is reported, not lost.
    let bad = env.app.send(Draft { account: "local".into(), to: "nonsense".into(), ..Default::default() });
    let Event::DraftQueued { request: r, error } =
        wait_for(&env.rx, "rejected", |e| matches!(e, Event::DraftQueued { .. }))
    else {
        unreachable!()
    };
    assert_eq!(r, bad);
    assert!(!error.is_empty());
    let Event::SendResult { ok, text } = wait_for(&env.rx, "send", |e| matches!(e, Event::SendResult { .. })) else {
        unreachable!()
    };
    assert!(ok, "{text}");

    let deadline = Instant::now() + Duration::from_secs(20);
    let sent_on_server = loop {
        let n = rt.block_on(async {
            let mut b = ImapBackend::new(settings.clone());
            b.select("Sent").await.unwrap();
            b.uids("Sent").await.unwrap().len()
        });
        if n > 0 || Instant::now() > deadline {
            break n;
        }
        std::thread::sleep(Duration::from_millis(300));
    };
    assert_eq!(sent_on_server, 1);
    // \Answered was set on the original on the server.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let answered = rt.block_on(async {
            let mut b = ImapBackend::new(settings.clone());
            let f = b.fetch_flags("INBOX", None).await.unwrap();
            f[0].flags.contains(Flags::ANSWERED) && f[0].flags.contains(Flags::SEEN)
        });
        if answered {
            break;
        }
        assert!(Instant::now() < deadline, "flags not replayed");
        std::thread::sleep(Duration::from_millis(300));
    }

    // Archive: Archive/<year of the message> is created and the message moved.
    assert!(env.app.accounts()[0].can_archive);
    env.app.archive_messages(std::slice::from_ref(&rows[0].key));
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let archived = rt.block_on(async {
            let mut b = ImapBackend::new(settings.clone());
            if b.select("Archive/2026").await.is_err() {
                return 0;
            }
            b.uids("Archive/2026").await.unwrap().len()
        });
        if archived == 1 {
            break;
        }
        assert!(Instant::now() < deadline, "message not archived on the server");
        std::thread::sleep(Duration::from_millis(300));
    }
    assert!(env.app.folder_tree().iter().any(|n| n.path == "Archive/2026"));
}

#[test]
fn search_text_and_folders() {
    let Some((env, settings)) = setup("search") else { return };
    let mail = |subject: &str, body: &str| {
        format!(
            "From: Ann <ann@example.org>\r\nTo: tester@example.org\r\nSubject: {subject}\r\n\
             Message-ID: <{subject}@example.org>\r\nDate: Sat, 04 Oct 2026 10:00:00 +0000\r\n\r\n{body}\r\n"
        )
        .into_bytes()
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let mut b = ImapBackend::new(settings.clone());
        for name in ["Lists", "Lists/rust", "Hidden"] {
            b.create_folder(name).await.unwrap();
        }
        b.append("INBOX", Flags::empty(), &mail("one", "a zeppelin")).await.unwrap();
        b.append("INBOX", Flags::SEEN, &mail("two", "nothing")).await.unwrap();
        b.append("INBOX", Flags::empty(), &mail("three", "nothing")).await.unwrap();
        b.append("Lists/rust", Flags::empty(), &mail("four", "another zeppelin")).await.unwrap();
        b.append("Hidden", Flags::empty(), &mail("five", "zeppelin")).await.unwrap();
    });
    env.app.open_profile("test").unwrap();
    wait_for(&env.rx, "account online", |e| matches!(e, Event::AccountStatus { state: AccountState::Online, .. }));

    let tree = env.app.folder_tree();
    assert!(tree.iter().all(|n| n.path != "Hidden"), "excluded folders are not shown");
    let inbox = tree.iter().find(|n| n.role == "inbox").unwrap();
    let inbox = FolderKey { account: "local".into(), folder: inbox.folder };
    let subjects = |query: &str, all: bool| {
        let n = env.app.open_list(inbox.clone(), false, query, all, Default::default());
        let mut v: Vec<_> = env.app.list_rows(0, n).into_iter().map(|r| (r.subject, r.folder)).collect();
        v.sort();
        v
    };
    // The index follows shortly after the download, and refreshes the search.
    if subjects("zepp", false).is_empty() {
        wait_for(&env.rx, "index", |e| matches!(e, Event::ListChanged { count: 1.. }));
    }
    assert_eq!(subjects("zepp", false), [("one".to_owned(), String::new())]);
    assert_eq!(
        subjects("zepp ann", true),
        [("four".to_owned(), "Lists/rust".to_owned()), ("one".to_owned(), "INBOX".to_owned())]
    );
    assert_eq!(subjects("", true).len(), 3, "only searches cover all folders");

    // Unread: "one" and "three", but not "two".
    let at = |subject: &str| env.app.list_rows(0, 3).iter().position(|r| r.subject == subject).map(|i| i as u32);
    let (one, two, three) = (at("one"), at("two"), at("three"));
    assert_eq!(env.app.next_unread(one, true), three);
    assert_eq!(env.app.next_unread(three, true), one);
    assert_eq!(env.app.next_unread(one, false), three);
    let after = env.app.next_unread(two, true);
    assert!(after == one || after == three);
    env.app.mark_read(&env.app.list_rows(0, 3).iter().map(|r| r.key.clone()).collect::<Vec<_>>(), true);
    assert_eq!(env.app.next_unread(None, true), None);
}

fn sieve(env: &Env, action: SieveAction) -> SieveReply {
    let wanted = env.app.sieve("local", action);
    let e = wait_for(&env.rx, "Sieve reply", |e| matches!(e, Event::SieveReply(r) if r.request == wanted));
    let Event::SieveReply(r) = e else { unreachable!() };
    r
}

#[test]
fn filters_on_the_server() {
    let Some((env, _)) = setup("filters") else { return };
    let Ok(addr) = std::env::var("TERN_TEST_SIEVE") else { return };
    let port = addr.rsplit_once(':').unwrap().1;
    let file = tern_config::Dirs::rooted(env._root.path()).config.join("profiles/test/accounts/local.toml");
    let config = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, format!("{config}[sieve]\nport = {port}\ntls = \"insecure-plaintext\"\n")).unwrap();
    env.app.open_profile("test").unwrap();
    assert!(env.app.accounts()[0].has_sieve);

    let r = sieve(&env, SieveAction::List);
    assert_eq!((r.outcome, r.scripts.len()), (SieveOutcome::Done, 0), "{}", r.message);
    assert!(r.extensions.iter().any(|e| e == "vacation"));

    let save = |script: &str, original: Option<&str>, overwrite| {
        let original = original.map(str::to_owned);
        sieve(&env, SieveAction::Save { name: "main".into(), script: script.into(), original, overwrite })
    };
    let r = save("keep;\nnonsense;\n", None, false);
    assert_eq!((r.outcome, r.line, r.scripts.len()), (SieveOutcome::Refused, 2, 0), "{}", r.message);
    assert_eq!(save("keep;\n", None, false).outcome, SieveOutcome::Done);
    assert_eq!(save("keep;\n", None, false).outcome, SieveOutcome::Done, "the same text again");
    assert_eq!(save("stop;\n", None, false).outcome, SieveOutcome::Conflict, "the name is taken");
    assert_eq!(save("stop;\n", Some("discard;\n"), false).outcome, SieveOutcome::Conflict, "changed meanwhile");
    assert_eq!(save("stop;\n", Some("keep;\n"), false).outcome, SieveOutcome::Done);
    assert_eq!(save("keep;\n", None, true).outcome, SieveOutcome::Done);
    assert_eq!(sieve(&env, SieveAction::Open { name: "main".into() }).script, "keep;\n");

    let r = sieve(&env, SieveAction::Activate { name: Some("main".into()) });
    assert_eq!(r.scripts, [SieveScript { name: "main".into(), active: true }]);
    assert_eq!(sieve(&env, SieveAction::Delete { name: "main".into() }).outcome, SieveOutcome::Refused);
    assert!(!sieve(&env, SieveAction::Activate { name: None }).scripts[0].active);
    assert!(sieve(&env, SieveAction::Delete { name: "main".into() }).scripts.is_empty());
    assert_eq!(sieve(&env, SieveAction::Open { name: "main".into() }).outcome, SieveOutcome::Refused);
}

#[test]
fn cards_show_the_beginning_of_the_text() {
    let Some((env, settings)) = setup("cards") else { return };
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let mut b = ImapBackend::new(settings.clone());
        for (subject, body) in [("Clear", "Hello   there"), ("Secret", "-----BEGIN PGP MESSAGE-----\r\nx")] {
            let msg = format!("From: ann@example.org\r\nSubject: {subject}\r\n\r\n{body}\r\n");
            b.append("INBOX", Flags::empty(), msg.as_bytes()).await.unwrap();
        }
    });
    env.app.open_profile("test").unwrap();
    wait_for(&env.rx, "account online", |e| matches!(e, Event::AccountStatus { state: AccountState::Online, .. }));
    let folder = env.app.folder_tree().into_iter().find(|n| n.role == "inbox").unwrap().folder;
    let inbox = FolderKey { account: "local".into(), folder };
    assert_eq!(env.app.open_list(inbox, false, "", false, Default::default()), 2);
    assert!(env.app.list_rows(0, 9).iter().all(|r| r.snippet.is_empty()), "only for cards");

    // These messages have no Date field: the time of arrival is shown.
    let row = env.app.list_rows(0, 1).remove(0);
    env.app.open_message(row.key, false);
    let Event::MessageLoaded(view) = wait_for(&env.rx, "message", |e| matches!(e, Event::MessageLoaded(_))) else {
        unreachable!()
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    assert!(view.date == row.date && (now - view.date).abs() < 600, "{}", view.date);

    // Switched on while Tern runs.
    let config = tern_config::Dirs::rooted(env._root.path()).config;
    std::fs::write(config.join("tern.toml"), "[ui.message_list]\nstyle = \"cards\"\n").unwrap();
    wait_for(&env.rx, "snippets", |e| matches!(e, Event::RowsChanged));
    let rows = env.app.list_rows(0, 9);
    let snippet = |s: &str| rows.iter().find(|r| r.subject == s).unwrap().snippet.clone();
    assert_eq!((snippet("Clear").as_str(), snippet("Secret").as_str()), ("Hello there", ""));
}
