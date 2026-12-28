//! Servers that refuse, break off, stay silent or send nonsense: nothing
//! local may be lost, and nothing may wait forever. A scripted server plays
//! all of that.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tern_core::backend::{BackendError, MailBackend};
use tern_core::blobs::BlobStore;
use tern_core::ops::{self, ReplayReport};
use tern_core::store::Store;
use tern_core::sync::{SyncContext, SyncEvent};
use tern_core::{Error, Flags, Result};
use tern_imap::{Credentials, ImapBackend, ImapSettings, Security};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// What to answer to (tag, command), instead of the normal answer; `None` for
/// that. Without a line end at the end, the connection is closed.
type Fault = dyn Fn(&str, &str) -> Option<String> + Send + Sync;

/// A server with three messages in INBOX and in "Z".
struct Server {
    port: u16,
    commands: Arc<Mutex<Vec<String>>>,
    /// Is the fault active?
    faulty: Arc<AtomicBool>,
}

fn normal(tag: &str, cmd: &str) -> String {
    let ok = format!("{tag} OK done\r\n");
    let each = |f: &dyn Fn(u32) -> String| (1..4).map(f).collect::<String>() + &ok;
    if cmd == "CAPABILITY" {
        format!("* CAPABILITY IMAP4rev1 UIDPLUS MOVE\r\n{ok}")
    } else if cmd.starts_with("LIST") {
        format!("* LIST () \"/\" INBOX\r\n* LIST () \"/\" Z\r\n{ok}")
    } else if cmd.starts_with("SELECT") {
        format!("* 3 EXISTS\r\n* OK [UIDVALIDITY 7] x\r\n* OK [UIDNEXT 4] x\r\n{ok}")
    } else if cmd.starts_with("UID SEARCH") {
        format!("* SEARCH 1 2 3\r\n{ok}")
    } else if cmd.contains("BODY.PEEK[HEADER") {
        each(&|i| {
            let h = format!("Subject: s{i}\r\nMessage-ID: <{i}@x>\r\n\r\n");
            format!("* {i} FETCH (UID {i} FLAGS () RFC822.SIZE 20 BODY[HEADER] {{{}}}\r\n{h})\r\n", h.len())
        })
    } else if cmd.starts_with("UID FETCH 1:* (UID FLAGS") {
        each(&|i| format!("* {i} FETCH (UID {i} FLAGS ())\r\n"))
    } else if let Some(set) = cmd.strip_suffix(" (UID BODY.PEEK[])").and_then(|c| c.strip_prefix("UID FETCH ")) {
        let one = set.parse::<u32>().ok();
        let body = |i| format!("* {i} FETCH (UID {i} BODY[] {{12}}\r\nA: b\r\n\r\nxy{i}\n)\r\n");
        one.map_or_else(|| each(&body), |i| body(i) + &ok)
    } else {
        ok
    }
}

async fn serve(fault: impl Fn(&str, &str) -> Option<String> + Send + Sync + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let commands = Arc::new(Mutex::new(Vec::new()));
    let faulty = Arc::new(AtomicBool::new(true));
    let (log, active, fault) = (commands.clone(), faulty.clone(), Arc::<Fault>::from(Box::new(fault) as Box<Fault>));
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let (log, active, fault) = (log.clone(), active.clone(), fault.clone());
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut r = BufReader::new(r);
                let _ = w.write_all(b"* OK ready\r\n").await;
                let mut line = String::new();
                while r.read_line(&mut line).await.is_ok_and(|n| n > 0) {
                    let Some((tag, cmd)) = line.trim_end().split_once(' ') else { return };
                    log.lock().unwrap().push(cmd.to_owned());
                    let bad = if active.load(Ordering::Relaxed) { fault(tag, cmd) } else { None };
                    if let Some(n) = cmd.strip_suffix('}').and_then(|c| c.rsplit_once('{')).filter(|_| bad.is_none()) {
                        let _ = w.write_all(b"+ go\r\n").await;
                        let mut literal = vec![0; n.1.parse::<usize>().unwrap() + 2];
                        let _ = r.read_exact(&mut literal).await;
                    }
                    let answer = bad.unwrap_or_else(|| normal(tag, cmd));
                    if w.write_all(answer.as_bytes()).await.is_err() || (!answer.is_empty() && !answer.ends_with('\n'))
                    {
                        return;
                    }
                    line.clear();
                }
            });
        }
    });
    Server { port, commands, faulty }
}

impl Server {
    fn backend(&self, security: Security) -> ImapBackend {
        ImapBackend::new(ImapSettings {
            host: "127.0.0.1".into(),
            port: self.port,
            security,
            username: "u".into(),
            credentials: Credentials::Password("p".into()),
            compress: false,
        })
    }

    fn count(&self, start: &str) -> usize {
        self.commands.lock().unwrap().iter().filter(|c| c.starts_with(start)).count()
    }
}

struct Local {
    _dir: tempfile::TempDir,
    store: Store,
    blobs: BlobStore,
    events: Mutex<Vec<SyncEvent>>,
}

impl Local {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("s.sqlite")).unwrap();
        let blobs = BlobStore::open(dir.path().join("b"), None).unwrap();
        Self { _dir: dir, store, blobs, events: Mutex::default() }
    }

    async fn sync(&self, b: &mut ImapBackend) -> Result<ReplayReport> {
        let events = |e| self.events.lock().unwrap().push(e);
        SyncContext { store: &self.store, blobs: &self.blobs, events: &events, exclude: &|_| false }
            .sync_account(b)
            .await
    }

    async fn replay(&self, b: &mut ImapBackend) -> (Result<()>, ReplayReport) {
        let mut report = ReplayReport::default();
        (ops::replay(&self.store, &self.blobs, b, &mut report).await, report)
    }

    fn folder(&self, name: &str) -> i64 {
        self.store.folder_by_name(name).unwrap().unwrap().id
    }

    fn count(&self, name: &str) -> usize {
        self.store.uids(self.folder(name)).unwrap().len()
    }

    fn new_mail_events(&self) -> usize {
        let events = std::mem::take(&mut *self.events.lock().unwrap());
        events.iter().filter(|e| matches!(e, SyncEvent::NewMessages { .. })).count()
    }
}

/// A folder whose messages can't be listed isn't an empty one.
#[tokio::test]
async fn failed_commands_are_not_empty_folders() {
    for answer in
        ["{tag} NO [SERVERBUG] Internal error\r\n", "{tag} BAD what\r\n", "* BYE shutting down", "{tag} OK\r\n"]
    {
        for command in ["UID SEARCH", "SELECT", "LIST"] {
            let server = serve(move |tag, cmd| {
                if cmd.starts_with(command) {
                    return Some(answer.replace("{tag}", tag));
                }
                // Something changed: the client has to look.
                cmd.starts_with("SELECT").then(|| normal(tag, cmd).replace("UIDNEXT 4", "UIDNEXT 5"))
            })
            .await;
            server.faulty.store(false, Ordering::Relaxed);
            let local = Local::new();
            let mut b = server.backend(Security::Plaintext);
            local.sync(&mut b).await.unwrap();
            assert_eq!(local.count("INBOX"), 3, "{command}");

            server.faulty.store(true, Ordering::Relaxed);
            local.sync(&mut b).await.unwrap_err();
            assert_eq!((local.count("INBOX"), local.count("Z")), (3, 3), "{command}: {answer}");
            server.faulty.store(false, Ordering::Relaxed);
            local.new_mail_events();
            local.sync(&mut b).await.unwrap();
            assert_eq!((local.count("INBOX"), local.new_mail_events()), (3, 0), "{command}: {answer}");
        }
    }
}

#[tokio::test]
async fn unreadable_messages_are_skipped() {
    // Message 2 can't be had; and with it, no batch it is in.
    let server = serve(|tag, cmd| {
        let bodies = cmd.contains("BODY.PEEK[])");
        (bodies && (cmd.contains("1:3") || cmd.contains(" 2 "))).then(|| format!("{tag} NO [SERVERBUG] broken\r\n"))
    })
    .await;
    let local = Local::new();
    local.sync(&mut server.backend(Security::Plaintext)).await.unwrap();
    let inbox = local.folder("INBOX");
    assert_eq!((local.count("INBOX"), local.store.count_missing_bodies(inbox).unwrap()), (3, 1));
    assert_eq!(local.store.missing_bodies(inbox, 9).unwrap()[0].0, 2);
}

/// The user hears of it, and sees again what the server has.
#[tokio::test]
async fn refused_changes_are_undone() {
    let server = serve(|tag, cmd| cmd.starts_with("UID STORE").then(|| format!("{tag} NO read-only\r\n"))).await;
    let local = Local::new();
    let mut b = server.backend(Security::Plaintext);
    local.sync(&mut b).await.unwrap();
    let ids = local.store.ids_by_date(local.folder("INBOX")).unwrap();
    ops::set_flags(&local.store, &ids, Flags::SEEN, Flags::empty()).unwrap();
    let report = local.sync(&mut b).await.unwrap();
    assert_eq!(report.dropped.len(), 1);
    assert!(local.store.messages(&ids).unwrap().iter().all(|m| !m.flags.contains(Flags::SEEN)));
}

#[tokio::test]
async fn wrong_password_drops_nothing() {
    let server =
        serve(|tag, cmd| cmd.starts_with("LOGIN").then(|| format!("{tag} NO [AUTHENTICATIONFAILED] wrong\r\n"))).await;
    server.faulty.store(false, Ordering::Relaxed);
    let local = Local::new();
    local.sync(&mut server.backend(Security::Plaintext)).await.unwrap();
    server.faulty.store(true, Ordering::Relaxed);
    let sent = local.folder("Z");
    for _ in 0..3 {
        ops::append(&local.store, &local.blobs, sent, b"Subject: only copy\r\n\r\nx", Flags::SEEN).unwrap();
    }
    for attempt in 1..=8 {
        let before = server.count("LOGIN");
        let (r, report) = local.replay(&mut server.backend(Security::Plaintext)).await;
        assert!(matches!(r, Err(Error::Backend(BackendError::Auth(_)))), "{r:?}");
        assert!(report.dropped.is_empty());
        assert_eq!((local.store.pending_ops().unwrap().len(), server.count("LOGIN") - before), (3, 1), "{attempt}");
    }
}

/// A sent message that the server never takes stays here.
#[tokio::test]
async fn refused_sent_copy_is_kept() {
    let server = serve(|tag, cmd| cmd.starts_with("APPEND").then(|| format!("{tag} NO [OVERQUOTA] full\r\n"))).await;
    let local = Local::new();
    let mut b = server.backend(Security::Plaintext);
    local.sync(&mut b).await.unwrap();
    let raw = b"Subject: only copy\r\n\r\nx";
    let id = ops::append(&local.store, &local.blobs, local.folder("Z"), raw, Flags::SEEN).unwrap();
    let mut dropped = Vec::new();
    for _ in 0..10 {
        dropped.extend(local.replay(&mut b).await.1.dropped);
    }
    assert_eq!((dropped.len(), local.store.pending_ops().unwrap().len()), (1, 0));
    local.sync(&mut b).await.unwrap();
    let kept = local.store.message(id).unwrap().unwrap();
    assert_eq!(local.blobs.get(&kept.blob.unwrap()).unwrap(), raw);
}

/// The connection broke after the server got the message.
#[tokio::test]
async fn interrupted_upload_is_not_repeated() {
    let server = serve(|_, cmd| cmd.starts_with("APPEND").then(|| "* BYE".into())).await;
    let local = Local::new();
    local.sync(&mut server.backend(Security::Plaintext)).await.unwrap();
    let raw = b"Message-ID: <3@x>\r\nSubject: s3\r\n\r\nx";
    ops::append(&local.store, &local.blobs, local.folder("Z"), raw, Flags::SEEN).unwrap();
    let mut b = server.backend(Security::Plaintext);
    assert!(matches!(local.replay(&mut b).await.0, Err(Error::Backend(BackendError::Connection(_)))));
    server.faulty.store(false, Ordering::Relaxed);
    local.replay(&mut b).await.0.unwrap();
    assert!(local.store.pending_ops().unwrap().is_empty());
    assert_eq!(server.count("APPEND"), 1);
}

#[tokio::test]
async fn folders_with_unsent_messages_are_kept() {
    let server = serve(|tag, cmd| {
        let answer = format!("* LIST () \"/\" INBOX\r\n{tag} OK\r\n");
        if cmd.starts_with("APPEND") {
            return Some(format!("{tag} NO [TRYCREATE] no such folder\r\n"));
        }
        cmd.starts_with("LIST").then_some(answer)
    })
    .await;
    server.faulty.store(false, Ordering::Relaxed);
    let local = Local::new();
    let mut b = server.backend(Security::Plaintext);
    local.sync(&mut b).await.unwrap();
    server.faulty.store(true, Ordering::Relaxed);
    let id = ops::append(&local.store, &local.blobs, local.folder("Z"), b"Subject: a\r\n\r\nx", Flags::SEEN).unwrap();
    ops::ensure_folder(&local.store, "New", Some("/")).unwrap();
    let remote = b.list_folders().await.unwrap();
    local.store.sync_folder_list(&remote).unwrap();
    assert!(local.store.message(id).unwrap().is_some());
    assert!(local.store.folder_by_name("New").unwrap().is_some());
}

#[tokio::test(start_paused = true)]
async fn silent_servers_are_given_up() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let silent = Server { port, commands: Arc::default(), faulty: Arc::default() };
    let limit = Duration::from_secs(600);
    for security in [Security::Implicit, Security::StartTls, Security::Plaintext] {
        let r = tokio::time::timeout(limit, silent.backend(security).connect()).await.expect("waits forever");
        assert!(matches!(r, Err(BackendError::Connection(_))), "{r:?}");
    }
}

#[tokio::test]
async fn hostile_answers() {
    let deep = "(".repeat(400_000);
    let server = serve(move |tag, cmd| {
        if cmd.starts_with("LOGIN") {
            return Some(format!("* 1 FETCH (BODYSTRUCTURE {deep}\r\n{tag} OK\r\n"));
        }
        None
    })
    .await;
    let e = server.backend(Security::Plaintext).connect().await.unwrap_err();
    assert!(e.to_string().len() < 200, "{e}");

    // More members than asked for, by a lot.
    let server = serve(|tag, cmd| {
        cmd.starts_with("UID MOVE")
            .then(|| format!("* OK [COPYUID 1 1:4000000000 1:4000000000] x\r\n{tag} OK done\r\n"))
    })
    .await;
    let moved = server.backend(Security::Plaintext).move_messages("INBOX", &[1], "Z").await.unwrap();
    assert_eq!(moved, [None]);

    // Mail must not get into error messages, and with them into the log.
    let server = serve(|_, cmd| {
        cmd.contains("BODY.PEEK[])").then(|| "* 1 FETCH (UID 1 BODY[] {18}\r\nSubject: SECRET\r\n BOGUS)\r\n".into())
    })
    .await;
    let e = server.backend(Security::Plaintext).fetch_bodies("INBOX", &[1]).await.unwrap_err();
    assert!(!e.to_string().contains("SECRET"), "{e}");
}

/// Not about the password, whatever the command was.
#[tokio::test]
async fn temporary_refusal_of_a_login() {
    let server =
        serve(|tag, cmd| cmd.starts_with("LOGIN").then(|| format!("{tag} NO [UNAVAILABLE] try again later\r\n"))).await;
    let e = server.backend(Security::Plaintext).connect().await.unwrap_err();
    assert!(matches!(e, BackendError::Connection(_)), "{e:?}");
}
