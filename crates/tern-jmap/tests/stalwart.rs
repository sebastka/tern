//! Integration tests against a real JMAP server (see `testenv/compose.yaml`).
//!
//! Run with `TERN_TEST_JMAP=http://127.0.0.1:18080 cargo test -p tern-jmap`.
//! Without the variable the tests return early. The server has a fixed list of
//! users: each test has its own (`crates/tern-app/tests/jmap.rs` uses others)
//! and empties the mailboxes first.

use std::sync::Mutex;
use std::time::Duration;

use tern_core::backend::{BackendError, MailBackend, WaitOutcome};
use tern_core::blobs::BlobStore;
use tern_core::store::Store;
use tern_core::sync::{SyncContext, SyncEvent};
use tern_core::*;
use tern_jmap::{JmapBackend, JmapClient, JmapSettings, Login, Outgoing, Watcher};

fn client(user: &str, password: &str) -> Option<JmapClient> {
    let url = std::env::var("TERN_TEST_JMAP").ok()?;
    let login = Login::Password { username: format!("{user}@example.org"), password: password.into() };
    Some(JmapClient::new(JmapSettings { url, login, tls: tern_imap::tls_config() }).unwrap())
}

struct Env {
    dir: tempfile::TempDir,
    client: JmapClient,
    store: Store,
    blobs: BlobStore,
    events: Mutex<Vec<SyncEvent>>,
}

/// A user with empty mailboxes, and a backend for them.
async fn setup(user: &str) -> Option<(Env, JmapBackend)> {
    let client = client(user, "pass")?;
    let dir = tempfile::tempdir().unwrap();
    let env = Env {
        store: Store::open(&dir.path().join("store.sqlite")).unwrap(),
        blobs: BlobStore::open(dir.path().join("blobs"), Some(3)).unwrap(),
        events: Mutex::default(),
        client,
        dir,
    };
    let mut other = env.other("cleaner");
    for f in other.list_folders().await.unwrap() {
        let uids = other.uids(&f.name).await.unwrap();
        other.expunge(&f.name, &uids).await.unwrap();
    }
    let b = env.other("jmap");
    Some((env, b))
}

impl Env {
    /// Another client of the same user.
    fn other(&self, name: &str) -> JmapBackend {
        JmapBackend::new(self.client.clone(), &self.dir.path().join(format!("{name}.sqlite"))).unwrap()
    }

    async fn sync(&self, b: &mut JmapBackend) -> ops::ReplayReport {
        self.events.lock().unwrap().clear();
        let sink = |e| self.events.lock().unwrap().push(e);
        let ctx = SyncContext { store: &self.store, blobs: &self.blobs, events: &sink, exclude: &|_| false };
        ctx.sync_account(b).await.unwrap()
    }

    fn folder(&self, name: &str) -> Folder {
        self.store.folder_by_name(name).unwrap().unwrap()
    }

    fn role(&self, role: FolderRole) -> Folder {
        self.store.folder_by_role(role).unwrap().unwrap()
    }

    fn subjects(&self, folder: &Folder) -> Vec<String> {
        let ids = self.store.ids_by_date(folder.id).unwrap();
        let mut v: Vec<String> = self.store.messages(&ids).unwrap().into_iter().map(|m| m.envelope.subject).collect();
        v.sort();
        v
    }
}

fn msg(subject: &str, mid: &str, extra: &str) -> Vec<u8> {
    format!(
        "From: Ann <ann@example.org>\r\nTo: bob@example.org\r\nSubject: {subject}\r\n\
         Message-ID: <{mid}>\r\nDate: Sat, 04 Oct 2026 10:00:00 +0000\r\n{extra}\r\nHello {subject}\r\n"
    )
    .into_bytes()
}

#[tokio::test]
async fn full_cycle() {
    let Some((env, mut b)) = setup("jmap1").await else { return };
    let mut other = env.other("other");
    let one = msg("one", "1@t", "Content-Type: multipart/mixed;\r\n boundary=x\r\n");
    assert!(other.append("Inbox", Flags::empty(), &one).await.unwrap().is_some());
    let two = msg("=?utf-8?q?zw=C3=B6lf?=\r\n folded", "2@t", "References: <0@t>\r\n <1@t>\r\n");
    other.append("Inbox", Flags::SEEN, &two).await.unwrap();

    env.sync(&mut b).await;
    assert!(b.caps().idle && b.caps().condstore);
    let inbox = env.role(FolderRole::Inbox);
    assert_eq!((inbox.total, inbox.unread), (2, 1));
    assert_eq!(env.subjects(&inbox), ["one", "zwölf folded"]);
    let ids = env.store.ids_by_date(inbox.id).unwrap();
    let find = |mid: &str| {
        let all = env.store.messages(&ids).unwrap();
        all.into_iter().find(|m| m.envelope.message_id.as_deref() == Some(mid)).unwrap()
    };
    let (m1, m2) = (find("1@t"), find("2@t"));
    assert!(m1.envelope.has_attachments);
    assert_eq!(m2.envelope.references, ["0@t", "1@t"]);
    assert_eq!(env.blobs.get(m1.blob.as_deref().unwrap()).unwrap(), one, "byte for byte");
    assert_eq!(m1.size as usize, one.len());

    // Nothing happened, so nothing is touched.
    env.sync(&mut b).await;
    assert!(env.events.lock().unwrap().is_empty(), "{:?}", env.events.lock().unwrap());

    // Our changes, seen by the other client.
    ops::set_flags(&env.store, &[m1.id], Flags::SEEN | Flags::FLAGGED, Flags::empty()).unwrap();
    assert_eq!(env.sync(&mut b).await.done, 1);
    other.select("Inbox").await.unwrap();
    other.list_folders().await.unwrap();
    let flags = other.fetch_flags("Inbox", None).await.unwrap();
    assert_eq!(flags.iter().filter(|f| f.flags.contains(Flags::FLAGGED | Flags::SEEN)).count(), 1);

    // Its changes, seen by us; arrivals are news.
    let uids: Vec<u32> = flags.iter().map(|f| f.uid).collect();
    other.store_flags("Inbox", &uids, Flags::ANSWERED | Flags::FORWARDED, Flags::SEEN).await.unwrap();
    other.append("Inbox", Flags::empty(), &msg("three", "3@t", "")).await.unwrap();
    env.sync(&mut b).await;
    assert_eq!(env.role(FolderRole::Inbox).unread, 3);
    let now = env.store.message(m1.id).unwrap().unwrap().flags;
    assert_eq!(now, Flags::FLAGGED | Flags::ANSWERED | Flags::FORWARDED);
    let news = |e: &SyncEvent| matches!(e, SyncEvent::NewMessages { ids, .. } if ids.len() == 1);
    assert!(env.events.lock().unwrap().iter().any(news));

    // Delete: to Trash with its number there, then for good.
    let trash = env.role(FolderRole::Trash);
    ops::delete(&env.store, &[m1.id]).unwrap();
    env.sync(&mut b).await;
    let moved = env.store.message(m1.id).unwrap().unwrap();
    assert_eq!((moved.folder_id, moved.uid.is_some()), (trash.id, true));
    assert_eq!((env.role(FolderRole::Trash).total, env.role(FolderRole::Inbox).total), (1, 2));
    ops::delete(&env.store, &[m1.id]).unwrap();
    env.sync(&mut b).await;
    other.list_folders().await.unwrap();
    assert!(other.uids(&trash.name).await.unwrap().is_empty());

    // Without the table of numbers everything is indexed again, only once.
    drop(b);
    let mut b = env.other("new");
    env.sync(&mut b).await;
    assert_eq!(env.subjects(&env.role(FolderRole::Inbox)), ["three", "zwölf folded"]);
}

#[tokio::test]
async fn many_messages_and_folders() {
    let Some((env, mut b)) = setup("jmap2").await else { return };
    let mut other = env.other("other");
    other.create_folder("Lists/a/ü").await.unwrap();
    other.create_folder("Lists/a/ü").await.unwrap();
    other.create_folder("Lists/b").await.unwrap();
    for i in 0..30 {
        let folder = if i % 3 == 0 { "Lists/a/ü" } else { "Inbox" };
        other.append(folder, Flags::empty(), &msg(&format!("m{i}"), &format!("{i}@m"), "")).await.unwrap();
    }
    env.sync(&mut b).await;

    // The same in small pages, of the list and then of the changes.
    let mut paged = env.other("paged").with_page_size(7);
    paged.list_folders().await.unwrap();
    assert_eq!(paged.uids("Inbox").await.unwrap().len(), 20);
    let uids = other.uids("Inbox").await.unwrap();
    other.store_flags("Inbox", &uids, Flags::FLAGGED, Flags::empty()).await.unwrap();
    paged.list_folders().await.unwrap();
    let flags = paged.fetch_flags("Inbox", None).await.unwrap();
    assert!(flags.len() == 20 && flags.iter().all(|f| f.flags.contains(Flags::FLAGGED)));

    // The server no longer knows the state: everything is compared, and the
    // numbers stay the same.
    let before = paged.select("Inbox").await.unwrap();
    drop(paged);
    let table = rusqlite::Connection::open(env.dir.path().join("paged.sqlite")).unwrap();
    table.execute("UPDATE meta SET value = '!' WHERE key = 'state'", []).unwrap();
    other.expunge("Inbox", &uids[..1]).await.unwrap();
    let mut paged = env.other("paged").with_page_size(7);
    paged.list_folders().await.unwrap();
    let after = paged.select("Inbox").await.unwrap();
    assert_eq!((after.uidvalidity, after.uidnext, after.exists), (before.uidvalidity, before.uidnext, 19));
    other.append("Inbox", Flags::empty(), &msg("m30", "30@m", "")).await.unwrap();
    env.sync(&mut b).await;

    let (inbox, list) = (env.role(FolderRole::Inbox), env.folder("Lists/a/ü"));
    assert_eq!((inbox.total, list.total, list.leaf_name()), (20, 10, "ü"));
    assert_eq!(env.store.count_missing_bodies(inbox.id).unwrap(), 0);

    // Move many at once; the ones that vanished meanwhile are no obstacle.
    let ids = env.store.ids_by_date(inbox.id).unwrap();
    let target = env.folder("Lists/b");
    let gone = other.uids("Inbox").await.unwrap()[0];
    other.expunge("Inbox", &[gone]).await.unwrap();
    ops::move_messages(&env.store, &ids, target.id).unwrap();
    let report = env.sync(&mut b).await;
    assert_eq!((report.done, report.dropped.len()), (1, 0));
    assert_eq!(env.role(FolderRole::Inbox).total, 0);
    other.list_folders().await.unwrap();
    assert_eq!(other.uids("Lists/b").await.unwrap().len(), 19);

    // Nothing left to move, or no such folder: refused, not retried forever.
    let e = b.move_messages("Inbox", &[99], "Lists/b").await.unwrap_err();
    assert!(matches!(e, BackendError::Refused(_)), "{e}");
    let e = b.select("Nope").await.unwrap_err();
    assert!(matches!(e, BackendError::Refused(_)), "{e}");
}

#[tokio::test]
async fn sends_and_files_the_copy() {
    let Some((env, mut b)) = setup("jmap3").await else { return };
    let Some((_, mut receiver)) = setup("jmap4").await else { return };
    let unique = format!("{}-{}@t", std::process::id(), nanos());
    let raw = msg("sent", &unique, "");
    let to = ["jmap4@example.org".to_owned()];
    let from = "jmap3@example.org";
    let message = |sent_folder, retry| Outgoing { from, recipients: &to, raw: &raw, sent_folder, retry };
    let sent = env.client.submit(message(None, false)).await.unwrap().unwrap();
    env.sync(&mut b).await;
    let folder = env.role(FolderRole::Sent);
    assert_eq!(folder.name, sent);
    let copy = env.store.messages(&env.store.ids_by_date(folder.id).unwrap()).unwrap();
    assert_eq!((copy.len(), copy[0].flags), (1, Flags::SEEN));
    assert_eq!(env.role(FolderRole::Drafts).total, 0);

    // The answer got lost: not sent twice.
    env.client.submit(message(None, true)).await.unwrap();
    env.sync(&mut b).await;
    assert_eq!(env.role(FolderRole::Sent).total, 1);

    // A retry of what never left, and a folder of the user's choice.
    let raw = msg("again", &format!("2-{unique}"), "");
    let message = Outgoing { from, recipients: &to, raw: &raw, sent_folder: Some("My/Sent"), retry: true };
    b.append("Drafts", Flags::DRAFT, &raw).await.unwrap(); // left behind
    assert_eq!(env.client.submit(message).await.unwrap().as_deref(), Some("My/Sent"));
    env.sync(&mut b).await;
    assert_eq!((env.folder("My/Sent").total, env.role(FolderRole::Drafts).total), (1, 0));
    assert_eq!(env.folder("My/Sent").role, None, "the server has named another one");

    // Refused for good, without a trace.
    let message = Outgoing { from: "x@example.com", recipients: &to, raw: &raw, sent_folder: None, retry: false };
    assert!(matches!(env.client.submit(message).await, Err(BackendError::Refused(_))));
    let bad = ["nonsense".to_owned()];
    let message = Outgoing { from, recipients: &bad, raw: &raw, sent_folder: None, retry: false };
    let e = env.client.submit(message).await.unwrap_err();
    assert!(matches!(e, BackendError::Refused(_)), "{e}");
    env.sync(&mut b).await;
    assert_eq!((env.role(FolderRole::Sent).total, env.role(FolderRole::Drafts).total), (1, 0));

    for _ in 0..50 {
        receiver.list_folders().await.unwrap();
        if receiver.uids("Inbox").await.unwrap().len() == 2 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("expected 2 messages, got {:?}", receiver.uids("Inbox").await);
}

fn nanos() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
}

#[tokio::test]
async fn hears_about_changes() {
    let Some((env, mut b)) = setup("jmap5").await else { return };
    let mut watcher = Watcher::new(env.client.clone());
    assert_eq!(watcher.wait(Duration::from_secs(5)).await.unwrap(), WaitOutcome::Changed, "connected");
    // What `setup` did may still be announced.
    while watcher.wait(Duration::from_millis(1500)).await.unwrap() == WaitOutcome::Changed {}
    let wait = tokio::spawn(async move { watcher.wait(Duration::from_secs(20)).await });
    b.append("Inbox", Flags::empty(), &msg("ping", "p@t", "")).await.unwrap();
    let r = tokio::time::timeout(Duration::from_secs(10), wait).await.unwrap().unwrap();
    assert_eq!(r.unwrap(), WaitOutcome::Changed);
}

#[tokio::test]
async fn login_problems() {
    let Some(c) = client("jmap1", "wrong") else { return };
    let t = tempfile::tempdir().unwrap();
    let mut b = JmapBackend::new(c, &t.path().join("t.sqlite")).unwrap();
    let e = b.list_folders().await.unwrap_err();
    assert!(matches!(e, BackendError::Auth(_)), "{e}");

    let login = Login::Token("x".into());
    let settings = JmapSettings { url: "http://127.0.0.1:9".into(), login, tls: tern_imap::tls_config() };
    let mut b = JmapBackend::new(JmapClient::new(settings).unwrap(), &t.path().join("u.sqlite")).unwrap();
    let e = b.list_folders().await.unwrap_err();
    assert!(e.is_transient(), "{e}");
}
