//! What the server has, in the terms of the sync engine.
//!
//! JMAP knows messages by string ids, and a message can be in several
//! mailboxes. The engine wants folders with numbered messages (UIDs) and
//! change counters. This small database gives every message a number in each of
//! its mailboxes, exactly as an IMAP server would. It can be deleted: the next
//! sync then starts over.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use tern_core::backend::{BackendError, BackendResult};
use tern_core::model::*;

const SCHEMA: &str = "
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE mailbox (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL DEFAULT '',
    uidvalidity INTEGER NOT NULL,
    uidnext     INTEGER NOT NULL DEFAULT 1,
    modseq      INTEGER NOT NULL DEFAULT 1
) WITHOUT ROWID;
CREATE TABLE email (
    n        INTEGER PRIMARY KEY,
    id       TEXT NOT NULL UNIQUE,
    blob     TEXT NOT NULL,
    flags    INTEGER NOT NULL,
    keywords TEXT NOT NULL,          -- separated by spaces
    size     INTEGER NOT NULL,
    received INTEGER                 -- unix seconds
);
CREATE TABLE member (
    mailbox TEXT NOT NULL REFERENCES mailbox(id) ON DELETE CASCADE,
    uid     INTEGER NOT NULL,
    email   INTEGER NOT NULL REFERENCES email(n) ON DELETE CASCADE,
    modseq  INTEGER NOT NULL,
    PRIMARY KEY (mailbox, uid)
) WITHOUT ROWID;
CREATE UNIQUE INDEX member_email ON member(email, mailbox);
";
const VERSION: i64 = 1;

/// A mailbox, with its complete `/`-separated name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mailbox {
    pub id: String,
    pub name: String,
    pub role: Option<FolderRole>,
    pub readable: bool,
}

/// The parts of an Email object that are kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Email {
    pub id: String,
    pub blob: String,
    pub mailboxes: Vec<String>,
    pub flags: Flags,
    pub keywords: Vec<String>,
    pub size: u32,
    pub received: Option<i64>,
}

/// A message in a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub uid: u32,
    pub id: String,
    pub blob: String,
    pub flags: Flags,
    pub keywords: Vec<String>,
    pub size: u32,
    pub received: Option<i64>,
    pub modseq: u64,
}

pub struct Mirror {
    conn: Connection,
}

fn db(e: rusqlite::Error) -> BackendError {
    BackendError::Protocol(format!("JMAP message table: {e}"))
}

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_owned).collect()
}

impl Mirror {
    pub fn open(path: &Path) -> BackendResult<Self> {
        match Self::try_open(path) {
            // Nothing in it is irreplaceable.
            Err(rusqlite::Error::SqliteFailure(e, _))
                if matches!(e.code, rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt) =>
            {
                tracing::warn!("{} is damaged; starting over", path.display());
                for suffix in ["", "-wal", "-shm"] {
                    let mut p = path.as_os_str().to_owned();
                    p.push(suffix);
                    let _ = std::fs::remove_file(p);
                }
                Self::try_open(path)
            }
            r => r,
        }
        .map_err(db)
    }

    fn try_open(path: &Path) -> rusqlite::Result<Self> {
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version != VERSION {
            let tx = conn.transaction()?;
            tx.execute_batch(
                "DROP TABLE IF EXISTS member; DROP TABLE IF EXISTS email;
                 DROP TABLE IF EXISTS mailbox; DROP TABLE IF EXISTS meta;",
            )?;
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "user_version", VERSION)?;
            tx.commit()?;
        }
        Ok(Self { conn })
    }

    fn meta(&self, key: &str) -> BackendResult<Option<String>> {
        self.conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional().map_err(db)
    }

    /// Make sure the content is about `account`; else forget it.
    pub fn bind(&mut self, account: &str) -> BackendResult<()> {
        if self.meta("account")?.as_deref() == Some(account) {
            return Ok(());
        }
        let tx = self.conn.transaction().map_err(db)?;
        tx.execute_batch("DELETE FROM member; DELETE FROM email; DELETE FROM mailbox; DELETE FROM meta;")
            .and_then(|()| tx.execute("INSERT INTO meta VALUES ('account', ?1)", [account]))
            .and_then(|_| tx.commit())
            .map_err(db)
    }

    /// The server's state (`Email/get`) this reflects; `None` before the first
    /// complete listing.
    pub fn state(&self) -> BackendResult<Option<String>> {
        self.meta("state")
    }

    pub fn set_state(&mut self, state: &str) -> BackendResult<()> {
        self.conn.execute("INSERT OR REPLACE INTO meta VALUES ('state', ?1)", [state]).map(|_| ()).map_err(db)
    }

    /// Take over the complete list of mailboxes.
    pub fn set_mailboxes(&mut self, list: &[Mailbox]) -> BackendResult<()> {
        let run = |conn: &mut Connection| {
            let tx = conn.transaction()?;
            let known: Vec<String> =
                tx.prepare("SELECT id FROM mailbox")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
            let listed: HashSet<&str> = list.iter().map(|m| m.id.as_str()).collect();
            for id in known.iter().filter(|id| !listed.contains(id.as_str())) {
                tx.execute("DELETE FROM mailbox WHERE id = ?1", [id])?;
            }
            for m in list {
                ensure_mailbox(&tx, &m.id)?;
                tx.execute("UPDATE mailbox SET name = ?2 WHERE id = ?1 AND name != ?2", params![m.id, m.name])?;
            }
            tx.commit()
        };
        run(&mut self.conn).map_err(db)
    }

    /// Take over new and changed messages, in this order for new ones.
    pub fn apply(&mut self, emails: &[Email]) -> BackendResult<()> {
        if emails.is_empty() {
            return Ok(());
        }
        let run = |conn: &mut Connection| {
            let tx = conn.transaction()?;
            let modseq = next_modseq(&tx)?;
            for e in emails {
                apply_one(&tx, e, modseq)?;
            }
            tx.commit()
        };
        run(&mut self.conn).map_err(db)
    }

    /// Forget messages that were deleted on the server.
    pub fn remove(&mut self, ids: &[String]) -> BackendResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let run = |conn: &mut Connection| {
            let tx = conn.transaction()?;
            let modseq = next_modseq(&tx)?;
            for id in ids {
                tx.execute(
                    "UPDATE mailbox SET modseq = ?2 WHERE id IN
                         (SELECT mailbox FROM member WHERE email = (SELECT n FROM email WHERE id = ?1))",
                    params![id, modseq],
                )?;
                tx.execute("DELETE FROM email WHERE id = ?1", [id])?;
            }
            tx.commit()
        };
        run(&mut self.conn).map_err(db)
    }

    /// Forget all messages but these, after a complete listing.
    pub fn retain(&mut self, listed: &HashSet<String>) -> BackendResult<()> {
        let known = |conn: &Connection| -> rusqlite::Result<Vec<String>> {
            conn.prepare("SELECT id FROM email")?.query_map([], |r| r.get(0))?.collect()
        };
        let mut gone = known(&self.conn).map_err(db)?;
        gone.retain(|id| !listed.contains(id));
        self.remove(&gone)
    }

    /// Record a move that the server made. Returns the UIDs in `to`.
    pub fn moved(&mut self, ids: &[String], from: &str, to: &str) -> BackendResult<Vec<Option<u32>>> {
        let run = |conn: &mut Connection| {
            let tx = conn.transaction()?;
            let modseq = next_modseq(&tx)?;
            let mut uids = Vec::with_capacity(ids.len());
            for id in ids {
                let n: Option<i64> =
                    tx.query_row("SELECT n FROM email WHERE id = ?1", [id], |r| r.get(0)).optional()?;
                let Some(n) = n else {
                    uids.push(None);
                    continue;
                };
                leave(&tx, n, from, modseq)?;
                uids.push(Some(join(&tx, n, to, modseq)?));
            }
            tx.commit()?;
            Ok(uids)
        };
        run(&mut self.conn).map_err(db)
    }

    /// Record that messages were taken out of one mailbox.
    pub fn left(&mut self, ids: &[String], mailbox: &str) -> BackendResult<()> {
        let run = |conn: &mut Connection| {
            let tx = conn.transaction()?;
            let modseq = next_modseq(&tx)?;
            for id in ids {
                let n = tx.query_row("SELECT n FROM email WHERE id = ?1", [id], |r| r.get(0)).optional()?;
                if let Some(n) = n {
                    leave(&tx, n, mailbox, modseq)?;
                }
            }
            tx.commit()
        };
        run(&mut self.conn).map_err(db)
    }

    /// The id of the mailbox named `name`.
    pub fn mailbox(&self, name: &str) -> BackendResult<Option<String>> {
        self.conn.query_row("SELECT id FROM mailbox WHERE name = ?1", [name], |r| r.get(0)).optional().map_err(db)
    }

    pub fn status(&self, mailbox: &str) -> BackendResult<FolderStatus> {
        self.conn
            .query_row(
                "SELECT uidvalidity, uidnext, modseq, (SELECT count(*) FROM member WHERE mailbox = ?1)
                 FROM mailbox WHERE id = ?1",
                [mailbox],
                |r| {
                    Ok(FolderStatus {
                        uidvalidity: r.get(0)?,
                        uidnext: Some(r.get(1)?),
                        highestmodseq: Some(r.get::<_, i64>(2)? as u64),
                        exists: r.get(3)?,
                    })
                },
            )
            .map_err(db)
    }

    pub fn uids(&self, mailbox: &str) -> BackendResult<Vec<u32>> {
        let run = || -> rusqlite::Result<Vec<u32>> {
            self.conn
                .prepare_cached("SELECT uid FROM member WHERE mailbox = ?1 ORDER BY uid")?
                .query_map([mailbox], |r| r.get(0))?
                .collect()
        };
        run().map_err(db)
    }

    /// The messages with these UIDs, as far as they exist, in this order.
    pub fn entries(&self, mailbox: &str, uids: &[u32]) -> BackendResult<Vec<Entry>> {
        let run = || -> rusqlite::Result<Vec<Entry>> {
            let mut st = self.conn.prepare_cached(&format!("{ENTRY} AND m.uid = ?2"))?;
            uids.iter().filter_map(|uid| st.query_row(params![mailbox, uid], entry).optional().transpose()).collect()
        };
        run().map_err(db)
    }

    /// The messages whose flags changed after `modseq`.
    pub fn changed_since(&self, mailbox: &str, modseq: u64) -> BackendResult<Vec<Entry>> {
        let run = || -> rusqlite::Result<Vec<Entry>> {
            self.conn
                .prepare_cached(&format!("{ENTRY} AND m.modseq > ?2 ORDER BY m.uid"))?
                .query_map(params![mailbox, modseq as i64], entry)?
                .collect()
        };
        run().map_err(db)
    }

    /// The UID of a message in a mailbox.
    pub fn uid_of(&self, mailbox: &str, id: &str) -> BackendResult<Option<u32>> {
        self.conn
            .query_row(
                "SELECT m.uid FROM member m JOIN email e ON e.n = m.email WHERE m.mailbox = ?1 AND e.id = ?2",
                [mailbox, id],
                |r| r.get(0),
            )
            .optional()
            .map_err(db)
    }
}

const ENTRY: &str = "SELECT m.uid, e.id, e.blob, e.flags, e.keywords, e.size, e.received, m.modseq
                     FROM member m JOIN email e ON e.n = m.email WHERE m.mailbox = ?1";

fn entry(r: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        uid: r.get(0)?,
        id: r.get(1)?,
        blob: r.get(2)?,
        flags: Flags(r.get(3)?),
        keywords: words(&r.get::<_, String>(4)?),
        size: r.get(5)?,
        received: r.get(6)?,
        modseq: r.get::<_, i64>(7)? as u64,
    })
}

fn next_modseq(tx: &Transaction<'_>) -> rusqlite::Result<i64> {
    // Every change raises its mailbox's counter; 1 is what mailboxes begin with.
    tx.query_row("SELECT coalesce(max(modseq), 1) + 1 FROM mailbox", [], |r| r.get(0))
}

/// A mailbox deleted and created again under the same name is another one, and
/// so is every mailbox after this database was lost: hence a random UIDVALIDITY.
fn ensure_mailbox(tx: &Transaction<'_>, id: &str) -> rusqlite::Result<()> {
    tx.execute("INSERT OR IGNORE INTO mailbox (id, uidvalidity) VALUES (?1, abs(random() % 4294967295) + 1)", [id])?;
    Ok(())
}

fn apply_one(tx: &Transaction<'_>, e: &Email, modseq: i64) -> rusqlite::Result<()> {
    let keywords = e.keywords.join(" ");
    // Neither ever changes. If they did, the server was set up anew and uses
    // its ids again: this is another message, and needs another number.
    let replaced = tx
        .prepare_cached("SELECT n FROM email WHERE id = ?1 AND (size, received) IS NOT (?2, ?3)")?
        .query_row(params![e.id, e.size, e.received], |r| r.get::<_, i64>(0))
        .optional()?;
    if let Some(n) = replaced {
        tx.execute(
            "UPDATE mailbox SET modseq = ?2 WHERE id IN (SELECT mailbox FROM member WHERE email = ?1)",
            [n, modseq],
        )?;
        tx.execute("DELETE FROM email WHERE n = ?1", [n])?;
    }
    let known: Option<(i64, u32, String)> = tx
        .prepare_cached("SELECT n, flags, keywords FROM email WHERE id = ?1")?
        .query_row([&e.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let n = match known {
        None => {
            tx.prepare_cached(
                "INSERT INTO email (id, blob, flags, keywords, size, received) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![e.id, e.blob, e.flags.0, keywords, e.size, e.received])?;
            tx.last_insert_rowid()
        }
        Some((n, flags, words)) => {
            tx.execute("UPDATE email SET blob = ?2 WHERE n = ?1 AND blob != ?2", params![n, e.blob])?;
            if (flags, &words) != (e.flags.0, &keywords) {
                tx.execute("UPDATE email SET flags = ?2, keywords = ?3 WHERE n = ?1", params![n, e.flags.0, keywords])?;
                tx.execute(
                    "UPDATE mailbox SET modseq = ?2 WHERE id IN (SELECT mailbox FROM member WHERE email = ?1)",
                    [n, modseq],
                )?;
                tx.execute("UPDATE member SET modseq = ?2 WHERE email = ?1", [n, modseq])?;
            }
            n
        }
    };
    let before: Vec<String> = tx
        .prepare_cached("SELECT mailbox FROM member WHERE email = ?1")?
        .query_map([n], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for m in before.iter().filter(|m| !e.mailboxes.contains(m)) {
        leave(tx, n, m, modseq)?;
    }
    for m in e.mailboxes.iter().filter(|m| !before.contains(m)) {
        join(tx, n, m, modseq)?;
    }
    Ok(())
}

fn leave(tx: &Transaction<'_>, email: i64, mailbox: &str, modseq: i64) -> rusqlite::Result<()> {
    if tx.execute("DELETE FROM member WHERE email = ?1 AND mailbox = ?2", params![email, mailbox])? > 0 {
        tx.execute("UPDATE mailbox SET modseq = ?2 WHERE id = ?1", params![mailbox, modseq])?;
    }
    Ok(())
}

/// Put a message in a mailbox. Returns its UID there, new or not.
fn join(tx: &Transaction<'_>, email: i64, mailbox: &str, modseq: i64) -> rusqlite::Result<u32> {
    let known = tx
        .prepare_cached("SELECT uid FROM member WHERE email = ?1 AND mailbox = ?2")?
        .query_row(params![email, mailbox], |r| r.get(0))
        .optional()?;
    if let Some(uid) = known {
        return Ok(uid);
    }
    ensure_mailbox(tx, mailbox)?;
    let uid: u32 = tx
        .prepare_cached("UPDATE mailbox SET uidnext = uidnext + 1, modseq = ?2 WHERE id = ?1 RETURNING uidnext - 1")?
        .query_row(params![mailbox, modseq], |r| r.get(0))?;
    tx.prepare_cached("INSERT INTO member (mailbox, uid, email, modseq) VALUES (?1, ?2, ?3, ?4)")?
        .execute(params![mailbox, uid, email, modseq])?;
    Ok(uid)
}

/// Complete names of the mailboxes, from `(id, name, parent)`.
pub fn full_names(list: &[(String, String, Option<String>)]) -> HashMap<String, String> {
    let by_id: HashMap<&str, _> = list.iter().map(|(id, name, parent)| (id.as_str(), (name, parent))).collect();
    list.iter()
        .map(|(id, _, _)| {
            let mut levels = Vec::new();
            let mut at = Some(id.as_str());
            // The limit is for servers that send circles.
            while let Some((name, parent)) = at.and_then(|id| by_id.get(id))
                && levels.len() < 100
            {
                // "/" separates the levels here; JMAP allows it in names.
                levels.push(name.replace('/', "\u{2215}"));
                at = parent.as_deref();
            }
            levels.reverse();
            (id.clone(), levels.join("/"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn email(id: &str, mailboxes: &[&str], flags: Flags) -> Email {
        Email {
            id: id.into(),
            blob: format!("b{id}"),
            mailboxes: mailboxes.iter().map(|m| m.to_string()).collect(),
            flags,
            keywords: vec![],
            size: 1,
            received: Some(1),
        }
    }

    fn mirror(dir: &Path) -> Mirror {
        let mut m = Mirror::open(&dir.join("jmap.sqlite")).unwrap();
        m.bind("server me a").unwrap();
        let mailbox = |id: &str| Mailbox { id: id.into(), name: id.to_uppercase(), role: None, readable: true };
        m.set_mailboxes(&[mailbox("in"), mailbox("ar"), mailbox("tr")]).unwrap();
        m
    }

    #[test]
    fn numbers_like_imap() {
        let t = tempfile::tempdir().unwrap();
        let mut m = mirror(t.path());
        let (inbox, archive, trash) = (m.status("in").unwrap(), m.status("ar").unwrap(), m.status("tr").unwrap());
        m.apply(&[email("1", &["in"], Flags::empty()), email("2", &["in", "ar"], Flags::SEEN)]).unwrap();
        let after = m.status("in").unwrap();
        assert_eq!((after.exists, after.uidnext, after.uidvalidity), (2, Some(3), inbox.uidvalidity));
        assert!(after.highestmodseq > inbox.highestmodseq);
        assert_eq!(m.status("tr").unwrap(), trash);

        // The same again changes nothing.
        m.apply(&[email("1", &["in"], Flags::empty())]).unwrap();
        assert_eq!(m.status("in").unwrap(), after);

        // Flags show in every mailbox of the message, and only there.
        let ar = m.status("ar").unwrap();
        assert_ne!(ar, archive);
        m.apply(&[email("2", &["in", "ar"], Flags::FLAGGED)]).unwrap();
        for (mailbox, before) in [("in", &after), ("ar", &ar)] {
            let changed = m.changed_since(mailbox, before.highestmodseq.unwrap()).unwrap();
            assert_eq!(changed.iter().map(|e| (e.id.as_str(), e.flags)).collect::<Vec<_>>(), [("2", Flags::FLAGGED)]);
        }

        // Moves give new numbers, which are never used again.
        assert_eq!(m.moved(&["1".into(), "x".into()], "in", "tr").unwrap(), [Some(1), None]);
        assert_eq!(m.moved(&["2".into()], "in", "ar").unwrap(), [Some(1)], "it was there already");
        assert_eq!(m.uids("in").unwrap(), [] as [u32; 0]);
        m.moved(&["1".into()], "tr", "in").unwrap();
        assert_eq!(m.uids("in").unwrap(), [3]);
        // What the server then tells about it isn't news.
        let before = m.status("in").unwrap();
        m.apply(&[email("1", &["in"], Flags::empty())]).unwrap();
        assert_eq!(m.status("in").unwrap(), before);

        // The same id for another message, on a server that was set up anew.
        let other = Email { received: Some(2), ..email("1", &["in"], Flags::empty()) };
        m.apply(&[other]).unwrap();
        assert_eq!(m.uids("in").unwrap(), [4]);

        m.retain(&["2".to_owned()].into()).unwrap();
        assert_eq!((m.status("in").unwrap().exists, m.status("ar").unwrap().exists), (0, 1));
        m.left(&["2".into()], "ar").unwrap();
        assert_eq!(m.uid_of("ar", "2").unwrap(), None);
    }

    #[test]
    fn starts_over_for_another_account_or_mailbox() {
        let t = tempfile::tempdir().unwrap();
        let mut m = mirror(t.path());
        m.apply(&[email("1", &["in"], Flags::empty())]).unwrap();
        m.set_state("s1").unwrap();
        drop(m);
        let mut m = mirror(t.path());
        assert_eq!((m.state().unwrap().as_deref(), m.uids("in").unwrap().len()), (Some("s1"), 1));
        let old = m.status("in").unwrap().uidvalidity;
        m.set_mailboxes(&[]).unwrap();
        assert_eq!(m.mailbox("IN").unwrap(), None);
        m.apply(&[email("1", &["in"], Flags::empty())]).unwrap();
        assert_ne!(m.status("in").unwrap().uidvalidity, old);
        m.bind("server me b").unwrap();
        assert_eq!((m.state().unwrap(), m.mailbox("IN").unwrap()), (None, None));

        drop(m);
        for f in ["jmap.sqlite-wal", "jmap.sqlite-shm"] {
            let _ = std::fs::remove_file(t.path().join(f));
        }
        std::fs::write(t.path().join("jmap.sqlite"), "garbage, long enough to be looked at ".repeat(50)).unwrap();
        assert_eq!(mirror(t.path()).state().unwrap(), None);
    }

    #[test]
    fn names() {
        let m =
            |id: &str, name: &str, parent: Option<&str>| (id.to_owned(), name.to_owned(), parent.map(str::to_owned));
        let n = full_names(&[
            m("1", "Lists", None),
            m("2", "a/b", Some("1")),
            m("3", "x", Some("4")),
            m("4", "y", Some("3")),
        ]);
        assert_eq!((n["1"].as_str(), n["2"].as_str()), ("Lists", "Lists/a\u{2215}b"));
        assert!(n["3"].len() < 500);
    }
}
