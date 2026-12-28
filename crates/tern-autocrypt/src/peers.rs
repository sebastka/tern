//! What Tern remembers about correspondents, per account.
//!
//! These keys never enter the user's own keyring: nobody checked them, and
//! any sender can add one. If the file is deleted, it is filled again from
//! the messages (except for keys learnt from encrypted mail).

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use rusqlite::{Connection, OptionalExtension, params};

use crate::{Header, Sighting, canonical};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Autocrypt keys: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("Autocrypt keys: {0}")]
    Io(#[from] std::io::Error),
    #[error("the Autocrypt keys were stored by a newer version of Tern")]
    Newer,
}

pub type Result<T> = std::result::Result<T, Error>;

const SCHEMA: &str = "
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE peer (
    addr        TEXT PRIMARY KEY,           -- canonical
    last_seen   INTEGER NOT NULL DEFAULT 0, -- unix seconds, like all dates here
    key_seen    INTEGER NOT NULL DEFAULT 0,
    key         BLOB,
    mutual      INTEGER NOT NULL DEFAULT 0,
    gossip_seen INTEGER NOT NULL DEFAULT 0,
    gossip_key  BLOB
) WITHOUT ROWID;
-- Messages already read, by the beginning of their hash.
CREATE TABLE done (message INTEGER PRIMARY KEY);
";
const VERSION: i64 = 1;

const OWN_KEY: &str = "own_key";
const PREFER_ENCRYPT: &str = "prefer_encrypt";

/// The state of one correspondent (names as in the specification in brackets).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Peer {
    /// Newest message (`last_seen`).
    pub last_seen: i64,
    /// Newest message with a key (`autocrypt_timestamp`).
    pub key_seen: i64,
    pub key: Option<Vec<u8>>,
    /// They prefer encryption (`prefer_encrypt = mutual`).
    pub mutual: bool,
    /// Newest message in which somebody else sent their key.
    pub gossip_seen: i64,
    pub gossip_key: Option<Vec<u8>>,
}

pub struct Peers {
    conn: Mutex<Connection>,
}

impl Peers {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        Self::init(Connection::open(path)?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let tx = conn.transaction()?;
        match tx.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? {
            0 => {
                tx.execute_batch(SCHEMA)?;
                tx.pragma_update(None, "user_version", VERSION)?;
            }
            VERSION => {}
            _ => return Err(Error::Newer),
        }
        tx.commit()?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn peer(&self, addr: &str) -> Result<Option<Peer>> {
        let conn = self.conn();
        let mut st = conn.prepare_cached(
            "SELECT last_seen, key_seen, key, mutual, gossip_seen, gossip_key FROM peer WHERE addr = ?1",
        )?;
        let peer = st.query_row([canonical(addr)], |r| {
            Ok(Peer {
                last_seen: r.get(0)?,
                key_seen: r.get(1)?,
                key: r.get(2)?,
                mutual: r.get(3)?,
                gossip_seen: r.get(4)?,
                gossip_key: r.get(5)?,
            })
        });
        Ok(peer.optional()?)
    }

    /// Number of correspondents with a key.
    pub fn count(&self) -> Result<u32> {
        let sql = "SELECT count(*) FROM peer WHERE key IS NOT NULL OR gossip_key IS NOT NULL";
        Ok(self.conn().query_row(sql, [], |r| r.get(0))?)
    }

    /// The messages (short hashes) that weren't read yet.
    pub fn unread(&self, messages: impl IntoIterator<Item = u64>) -> Result<Vec<u64>> {
        let conn = self.conn();
        let mut st = conn.prepare_cached("SELECT 1 FROM done WHERE message = ?1")?;
        let mut out = Vec::new();
        for m in messages {
            if !st.exists([m.cast_signed()])? {
                out.push(m);
            }
        }
        Ok(out)
    }

    /// Learn from received messages, in any order. `None`: nothing to learn.
    pub fn learn(&self, messages: &[(u64, Option<Sighting>)]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        {
            let mut seen = tx.prepare_cached(
                "INSERT INTO peer (addr, last_seen) VALUES (?1, ?2)
                 ON CONFLICT (addr) DO UPDATE SET last_seen = max(last_seen, excluded.last_seen)",
            )?;
            let mut key = tx.prepare_cached(
                "UPDATE peer SET key_seen = ?2, key = ?3, mutual = ?4 WHERE addr = ?1 AND key_seen <= ?2",
            )?;
            let mut done = tx.prepare_cached("INSERT OR IGNORE INTO done VALUES (?1)")?;
            for (message, sighting) in messages {
                if let Some(s) = sighting {
                    seen.execute(params![s.from, s.date])?;
                    if let Some(h) = &s.header {
                        key.execute(params![s.from, s.date, h.key, h.mutual])?;
                    }
                }
                done.execute([message.cast_signed()])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Learn keys from an encrypted message sent on `date`.
    pub fn learn_gossip(&self, headers: &[Header], date: i64) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for h in headers {
            tx.execute(
                "INSERT INTO peer (addr, gossip_seen, gossip_key) VALUES (?1, ?2, ?3)
                 ON CONFLICT (addr) DO UPDATE SET gossip_seen = excluded.gossip_seen, gossip_key = excluded.gossip_key
                 WHERE gossip_seen <= excluded.gossip_seen",
                params![h.addr, date, h.key],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self.conn().query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional()?)
    }

    fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn().execute("INSERT OR REPLACE INTO meta VALUES (?1, ?2)", [key, value])?;
        Ok(())
    }

    /// Fingerprint of the user's key, if Tern created or imported one for this
    /// account.
    pub fn own_key(&self) -> Result<Option<String>> {
        self.meta(OWN_KEY)
    }

    pub fn set_own_key(&self, fingerprint: &str) -> Result<()> {
        self.set_meta(OWN_KEY, fingerprint)
    }

    /// What the program said that the user's key was imported from.
    pub fn prefer_encrypt(&self) -> Result<Option<bool>> {
        Ok(self.meta(PREFER_ENCRYPT)?.map(|v| v == "mutual"))
    }

    pub fn set_prefer_encrypt(&self, mutual: bool) -> Result<()> {
        self.set_meta(PREFER_ENCRYPT, if mutual { "mutual" } else { "nopreference" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::key;

    fn sighting(date: i64, header: Option<(u8, bool)>) -> Option<Sighting> {
        let header = header.map(|(id, mutual)| Header { addr: "ann@x.org".into(), mutual, key: key(id) });
        Some(Sighting { from: "ann@x.org".into(), date, header })
    }

    #[test]
    fn newest_key_wins_in_any_order() {
        let messages = [
            (1, sighting(100, Some((1, false)))),
            (2, sighting(200, Some((2, true)))),
            (3, sighting(300, None)),
            (u64::MAX, None),
        ];
        let mut reversed = messages.clone();
        reversed.reverse();
        for order in [messages, reversed] {
            let p = Peers::init(Connection::open_in_memory().unwrap()).unwrap();
            assert_eq!(p.unread([1, 2, 3, 4, u64::MAX]).unwrap().len(), 5);
            for m in order {
                p.learn(&[m]).unwrap();
            }
            assert_eq!(p.unread([1, 2, 3, 4, u64::MAX]).unwrap(), [4]);
            let ann = p.peer("Ann@X.org").unwrap().unwrap();
            assert_eq!((ann.last_seen, ann.key_seen, ann.mutual), (300, 200, true));
            assert_eq!(ann.key, Some(key(2)));
            assert_eq!(p.count().unwrap(), 1);
        }
    }

    #[test]
    fn gossip_never_replaces_a_key() {
        let p = Peers::init(Connection::open_in_memory().unwrap()).unwrap();
        p.learn(&[(1, sighting(100, Some((1, true))))]).unwrap();
        let about = |id| [Header { addr: "ann@x.org".into(), mutual: true, key: key(id) }];
        p.learn_gossip(&about(2), 500).unwrap();
        p.learn_gossip(&about(3), 400).unwrap();
        let ann = p.peer("ann@x.org").unwrap().unwrap();
        assert_eq!((ann.key, ann.gossip_key, ann.gossip_seen), (Some(key(1)), Some(key(2)), 500));
        assert_eq!(ann.last_seen, 100);
    }

    #[test]
    fn reopening() {
        // Without a temporary directory crate: in memory is enough for the
        // statements, a file for the versions.
        let path = std::env::temp_dir().join(format!("tern-autocrypt-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let p = Peers::open(&path).unwrap();
        assert_eq!((p.own_key().unwrap(), p.prefer_encrypt().unwrap()), (None, None));
        p.set_own_key("ABCD").unwrap();
        p.set_prefer_encrypt(true).unwrap();
        drop(p);
        let p = Peers::open(&path).unwrap();
        assert_eq!((p.own_key().unwrap().as_deref(), p.prefer_encrypt().unwrap()), (Some("ABCD"), Some(true)));
        p.conn().pragma_update(None, "user_version", 99).unwrap();
        drop(p);
        assert!(matches!(Peers::open(&path), Err(Error::Newer)));
        std::fs::remove_file(&path).unwrap();
    }
}
