//! Sync engine and offline replay against an in-memory fake server.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tern_core::backend::{BackendResult, WaitOutcome};
use tern_core::blobs::BlobStore;
use tern_core::store::Store;
use tern_core::sync::{SyncContext, SyncEvent};
use tern_core::*;

#[derive(Clone)]
struct Msg {
    raw: Vec<u8>,
    flags: Flags,
    modseq: u64,
}

#[derive(Default)]
struct FakeFolder {
    uidvalidity: u32,
    uidnext: u32,
    msgs: BTreeMap<u32, Msg>,
}

impl FakeFolder {
    fn status(&self) -> FolderStatus {
        FolderStatus {
            uidvalidity: self.uidvalidity,
            uidnext: Some(self.uidnext),
            exists: self.msgs.len() as u32,
            highestmodseq: self.msgs.values().map(|m| m.modseq).max().or(Some(1)),
        }
    }
}

#[derive(Default)]
struct Server {
    folders: BTreeMap<String, FakeFolder>,
    modseq: u64,
    offline: bool,
    /// Refuse every APPEND (e.g. over quota).
    refuse_append: bool,
    /// APPEND doesn't report the new UID.
    no_uidplus: bool,
    /// LIST comes with the folders' state.
    list_status: bool,
    selects: Vec<String>,
    /// Runs during the next APPEND (the user acting meanwhile).
    during_append: Option<Box<dyn FnOnce() + Send>>,
}

impl Server {
    fn add(&mut self, folder: &str, subject: &str, mid: &str) -> u32 {
        self.modseq += 1;
        let f = self.folders.entry(folder.into()).or_insert_with(|| FakeFolder {
            uidvalidity: 1,
            uidnext: 1,
            ..Default::default()
        });
        let uid = f.uidnext;
        f.uidnext += 1;
        let raw = format!(
            "From: a@example.org\r\nSubject: {subject}\r\nMessage-ID: <{mid}>\r\nDate: Sat, 04 Oct 2026 10:00:{:02} +0000\r\n\r\nbody {subject}\r\n",
            uid % 60
        );
        f.msgs.insert(uid, Msg { raw: raw.into_bytes(), flags: Flags::empty(), modseq: self.modseq });
        uid
    }
}

struct Fake(Arc<Mutex<Server>>);

impl Fake {
    fn srv(&self) -> BackendResult<std::sync::MutexGuard<'_, Server>> {
        let s = self.0.lock().unwrap();
        if s.offline {
            return Err(BackendError::Connection("offline".into()));
        }
        Ok(s)
    }
}

fn header_of(raw: &[u8]) -> Vec<u8> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4).unwrap_or(raw.len());
    raw[..end].to_vec()
}

#[async_trait]
impl MailBackend for Fake {
    fn caps(&self) -> BackendCaps {
        BackendCaps { condstore: true, uidplus: true, move_: true, ..Default::default() }
    }
    async fn list_folders(&mut self) -> BackendResult<Vec<RemoteFolder>> {
        let s = self.srv()?;
        Ok(s.folders
            .iter()
            .map(|(n, f)| RemoteFolder {
                name: n.clone(),
                delimiter: Some("/".into()),
                role: None,
                selectable: true,
                status: s.list_status.then(|| f.status()),
            })
            .collect())
    }
    async fn select(&mut self, folder: &str) -> BackendResult<FolderStatus> {
        let mut s = self.srv()?;
        s.selects.push(folder.into());
        let f = s.folders.get(folder).ok_or_else(|| BackendError::Refused("no such folder".into()))?;
        Ok(f.status())
    }
    async fn uids(&mut self, folder: &str) -> BackendResult<Vec<u32>> {
        Ok(self.srv()?.folders[folder].msgs.keys().copied().collect())
    }
    async fn fetch_headers(&mut self, folder: &str, uids: &[u32]) -> BackendResult<Vec<RemoteHeader>> {
        let s = self.srv()?;
        let f = &s.folders[folder];
        Ok(uids
            .iter()
            .filter_map(|u| f.msgs.get(u).map(|m| (u, m)))
            .map(|(u, m)| RemoteHeader {
                uid: *u,
                flags: m.flags,
                keywords: vec![],
                size: m.raw.len() as u32,
                modseq: Some(m.modseq),
                internal_date: None,
                header: header_of(&m.raw),
            })
            .collect())
    }
    async fn fetch_flags(&mut self, folder: &str, since: Option<u64>) -> BackendResult<Vec<RemoteFlags>> {
        let s = self.srv()?;
        Ok(s.folders[folder]
            .msgs
            .iter()
            .filter(|(_, m)| since.is_none_or(|s| m.modseq > s))
            .map(|(u, m)| RemoteFlags { uid: *u, flags: m.flags, keywords: vec![], modseq: Some(m.modseq) })
            .collect())
    }
    async fn fetch_bodies(&mut self, folder: &str, uids: &[u32]) -> BackendResult<Vec<(u32, Vec<u8>)>> {
        let s = self.srv()?;
        let f = &s.folders[folder];
        Ok(uids.iter().filter_map(|u| f.msgs.get(u).map(|m| (*u, m.raw.clone()))).collect())
    }
    async fn store_flags(&mut self, folder: &str, uids: &[u32], add: Flags, remove: Flags) -> BackendResult<()> {
        let mut s = self.srv()?;
        s.modseq += 1;
        let ms = s.modseq;
        for u in uids {
            if let Some(m) = s.folders.get_mut(folder).unwrap().msgs.get_mut(u) {
                m.flags = m.flags.union(add).difference(remove);
                m.modseq = ms;
            }
        }
        Ok(())
    }
    async fn move_messages(&mut self, from: &str, uids: &[u32], to: &str) -> BackendResult<Vec<Option<u32>>> {
        let mut s = self.srv()?;
        if !s.folders.contains_key(to) {
            return Err(BackendError::Refused("[TRYCREATE] no such mailbox".into()));
        }
        let mut out = Vec::new();
        for u in uids {
            let m = s.folders.get_mut(from).unwrap().msgs.remove(u);
            out.push(m.map(|m| {
                let t = s.folders.get_mut(to).unwrap();
                let nu = t.uidnext;
                t.uidnext += 1;
                t.msgs.insert(nu, m);
                nu
            }));
        }
        Ok(out)
    }
    async fn expunge(&mut self, folder: &str, uids: &[u32]) -> BackendResult<()> {
        let mut s = self.srv()?;
        for u in uids {
            s.folders.get_mut(folder).unwrap().msgs.remove(u);
        }
        Ok(())
    }
    async fn create_folder(&mut self, name: &str) -> BackendResult<()> {
        let mut s = self.srv()?;
        s.folders.entry(name.into()).or_insert_with(|| FakeFolder { uidvalidity: 1, uidnext: 1, ..Default::default() });
        Ok(())
    }
    async fn append(&mut self, folder: &str, flags: Flags, raw: &[u8]) -> BackendResult<Option<u32>> {
        let mut s = self.srv()?;
        if s.refuse_append {
            return Err(BackendError::Refused("[OVERQUOTA] mailbox full".into()));
        }
        s.modseq += 1;
        let ms = s.modseq;
        let f = s.folders.get_mut(folder).unwrap();
        let u = f.uidnext;
        f.uidnext += 1;
        f.msgs.insert(u, Msg { raw: raw.to_vec(), flags, modseq: ms });
        if let Some(act) = s.during_append.take() {
            act();
        }
        Ok((!s.no_uidplus).then_some(u))
    }
    async fn wait_for_changes(&mut self, _: &str, _: Duration) -> BackendResult<WaitOutcome> {
        Ok(WaitOutcome::Timeout)
    }
    async fn logout(&mut self) {}
}

struct Env {
    _dir: tempfile::TempDir,
    store: Store,
    blobs: BlobStore,
    events: Arc<Mutex<Vec<SyncEvent>>>,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store.sqlite")).unwrap();
        let blobs = BlobStore::open(dir.path().join("blobs"), Some(3)).unwrap();
        Self { _dir: dir, store, blobs, events: Default::default() }
    }

    async fn sync(&self, backend: &mut dyn MailBackend) -> Result<ops::ReplayReport> {
        let ev = self.events.clone();
        let sink = move |e: SyncEvent| ev.lock().unwrap().push(e);
        let ctx = SyncContext { store: &self.store, blobs: &self.blobs, events: &sink, exclude: &|_| false };
        ctx.sync_account(backend).await
    }

    fn folder(&self, name: &str) -> Folder {
        self.store.folder_by_name(name).unwrap().unwrap()
    }
}

fn server() -> Arc<Mutex<Server>> {
    let mut s = Server::default();
    s.add("INBOX", "first", "1@x");
    s.add("INBOX", "second", "2@x");
    s.add("Archive", "old", "3@x");
    s.folders.entry("Trash".into()).or_insert_with(|| FakeFolder { uidvalidity: 1, uidnext: 1, ..Default::default() });
    Arc::new(Mutex::new(s))
}

#[tokio::test]
async fn initial_sync_downloads_everything() {
    let srv = server();
    let env = Env::new();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    let inbox = env.folder("INBOX");
    assert_eq!(inbox.role, Some(FolderRole::Inbox));
    assert_eq!(inbox.total, 2);
    assert_eq!(env.folder("Trash").role, Some(FolderRole::Trash));
    let ids = env.store.ids_by_date(inbox.id).unwrap();
    let m = env.store.message(ids[0]).unwrap().unwrap();
    assert_eq!(m.envelope.subject, "second");
    let raw = env.blobs.get(m.blob.as_deref().unwrap()).unwrap();
    assert!(raw.ends_with(b"body second\r\n"));
    assert!(env.events.lock().unwrap().contains(&SyncEvent::FolderListChanged));
}

#[tokio::test]
async fn unchanged_folders_are_not_selected() {
    let srv = server();
    srv.lock().unwrap().list_status = true;
    let env = Env::new();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    let selects = |srv: &Arc<Mutex<Server>>| std::mem::take(&mut srv.lock().unwrap().selects);
    assert!(!selects(&srv).is_empty());
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    assert!(selects(&srv).is_empty());

    // Another client reads a message: only MODSEQ tells.
    {
        let mut s = srv.lock().unwrap();
        s.modseq += 1;
        let ms = s.modseq;
        let m = s.folders.get_mut("Archive").unwrap().msgs.get_mut(&1).unwrap();
        m.flags = Flags::SEEN;
        m.modseq = ms;
    }
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    assert_eq!(selects(&srv), ["Archive"]);
    assert_eq!(env.folder("Archive").unread, 0);

    // A removed message, and a folder made anew under the same name.
    srv.lock().unwrap().folders.get_mut("INBOX").unwrap().msgs.remove(&1);
    srv.lock().unwrap().folders.get_mut("Archive").unwrap().uidvalidity = 9;
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    assert!(selects(&srv).starts_with(&["INBOX".to_owned(), "Archive".to_owned()]));
    assert_eq!((env.folder("INBOX").total, env.folder("Archive").uidvalidity), (1, Some(9)));
}

#[tokio::test]
async fn incremental_new_expunged_and_flags() {
    let srv = server();
    let env = Env::new();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    {
        let mut s = srv.lock().unwrap();
        s.add("INBOX", "third", "4@x");
        s.folders.get_mut("INBOX").unwrap().msgs.remove(&1);
        s.modseq += 1;
        let ms = s.modseq;
        let m = s.folders.get_mut("INBOX").unwrap().msgs.get_mut(&2).unwrap();
        m.flags = Flags::SEEN;
        m.modseq = ms;
    }
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    let inbox = env.folder("INBOX");
    assert_eq!(env.store.uids(inbox.id).unwrap(), vec![2, 3]);
    assert_eq!(inbox.unread, 1);
}

#[tokio::test]
async fn uidvalidity_change_resets_folder() {
    let srv = server();
    let env = Env::new();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    {
        let mut s = srv.lock().unwrap();
        let f = s.folders.get_mut("INBOX").unwrap();
        f.uidvalidity = 2;
        let msgs = std::mem::take(&mut f.msgs);
        f.msgs = msgs.into_values().enumerate().map(|(i, m)| (100 + i as u32, m)).collect();
        f.uidnext = 200;
    }
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    assert_eq!(env.store.uids(env.folder("INBOX").id).unwrap(), vec![100, 101]);
}

#[tokio::test]
async fn offline_changes_are_replayed() {
    let srv = server();
    let env = Env::new();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    let inbox = env.folder("INBOX");
    let archive = env.folder("Archive");
    let ids = env.store.ids_by_date(inbox.id).unwrap(); // [second, first]

    srv.lock().unwrap().offline = true;
    ops::set_flags(&env.store, &[ids[0]], Flags::SEEN | Flags::FLAGGED, Flags::empty()).unwrap();
    ops::move_messages(&env.store, &[ids[1]], archive.id).unwrap();
    // Locally visible right away.
    assert_eq!(env.folder("INBOX").total, 1);
    assert_eq!(env.folder("Archive").total, 2);
    // Sync fails while offline and keeps the queue.
    assert!(env.sync(&mut Fake(srv.clone())).await.is_err());
    assert_eq!(env.store.pending_ops().unwrap().len(), 2);

    srv.lock().unwrap().offline = false;
    let report = env.sync(&mut Fake(srv.clone())).await.unwrap();
    assert_eq!(report.done, 2);
    assert!(env.store.pending_ops().unwrap().is_empty());
    {
        let s = srv.lock().unwrap();
        assert_eq!(s.folders["INBOX"].msgs[&2].flags, Flags::SEEN | Flags::FLAGGED);
        assert!(!s.folders["INBOX"].msgs.contains_key(&1));
        assert_eq!(s.folders["Archive"].msgs.len(), 2);
    }
    // The moved message got its new UID from the move and wasn't duplicated.
    let archive = env.folder("Archive");
    assert_eq!(archive.total, 2);
    assert_eq!(env.store.message(ids[1]).unwrap().unwrap().uid, Some(2));
    let m = env.store.message(ids[0]).unwrap().unwrap();
    assert!(m.flags.contains(Flags::FLAGGED));
}

#[tokio::test]
async fn delete_goes_to_trash_then_expunges() {
    let srv = server();
    let env = Env::new();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    let inbox = env.folder("INBOX");
    let id = env.store.ids_by_date(inbox.id).unwrap()[0];
    ops::delete(&env.store, &[id]).unwrap();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    assert_eq!(srv.lock().unwrap().folders["Trash"].msgs.len(), 1);
    let trash = env.folder("Trash");
    assert_eq!(trash.total, 1);
    ops::delete(&env.store, &[id]).unwrap();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    assert!(srv.lock().unwrap().folders["Trash"].msgs.is_empty());
    assert_eq!(env.folder("Trash").total, 0);
}

#[tokio::test]
async fn append_is_adopted() {
    let srv = server();
    let env = Env::new();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    let archive = env.folder("Archive");
    let raw = b"From: me@example.org\r\nSubject: sent\r\nMessage-ID: <s@x>\r\n\r\nhi\r\n";
    ops::append(&env.store, &env.blobs, archive.id, raw, Flags::SEEN).unwrap();
    assert_eq!(env.folder("Archive").total, 2);
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    assert_eq!(env.folder("Archive").total, 2);
    assert_eq!(env.store.uids(archive.id).unwrap(), vec![1, 2]);
}

#[tokio::test]
async fn queued_ops_are_dropped_after_uidvalidity_change() {
    let srv = server();
    let env = Env::new();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    let inbox = env.folder("INBOX");
    let newest = env.store.ids_by_date(inbox.id).unwrap()[0]; // UID 2
    srv.lock().unwrap().offline = true;
    ops::set_flags(&env.store, &[newest], Flags::FLAGGED, Flags::empty()).unwrap();
    // Meanwhile the server rebuilds INBOX: the same UIDs now mean other mail.
    {
        let mut s = srv.lock().unwrap();
        s.offline = false;
        let f = s.folders.get_mut("INBOX").unwrap();
        f.uidvalidity = 9;
        f.msgs.clear();
        f.uidnext = 1;
        s.add("INBOX", "innocent", "i@x");
        s.add("INBOX", "bystander", "b@x");
    }
    let report = env.sync(&mut Fake(srv.clone())).await.unwrap();
    assert_eq!(report.dropped.len(), 1, "{report:?}");
    assert_eq!(srv.lock().unwrap().folders["INBOX"].msgs[&2].flags, Flags::empty());
    assert!(env.store.pending_ops().unwrap().is_empty());
    assert_eq!(env.folder("INBOX").total, 2);
}

#[tokio::test]
async fn refused_move_leaves_no_ghost() {
    let srv = server();
    let env = Env::new();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    let inbox = env.folder("INBOX");
    let archive = env.folder("Archive");
    let id = env.store.ids_by_date(inbox.id).unwrap()[0];
    ops::move_messages(&env.store, &[id], archive.id).unwrap();
    // The target disappears on the server before the move is replayed.
    srv.lock().unwrap().folders.remove("Archive");
    let report = env.sync(&mut Fake(srv.clone())).await.unwrap();
    assert_eq!(report.dropped.len(), 1, "{report:?}");
    // The message is back where the server has it, exactly once.
    let inbox = env.folder("INBOX");
    assert_eq!(inbox.total, 2);
    assert_eq!(env.store.uids(inbox.id).unwrap(), vec![1, 2]);
    assert!(env.store.message(id).unwrap().is_none());
}

#[tokio::test]
async fn offline_folder_creation_and_move() {
    let srv = server();
    let env = Env::new();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    let inbox = env.folder("INBOX");
    let id = env.store.ids_by_date(inbox.id).unwrap()[0];
    srv.lock().unwrap().offline = true;
    let target = ops::ensure_folder(&env.store, "Archive/2026", Some("/")).unwrap();
    assert_eq!(ops::ensure_folder(&env.store, "Archive/2026", Some("/")).unwrap(), target);
    ops::move_messages(&env.store, &[id], target).unwrap();
    assert_eq!(env.folder("Archive/2026").total, 1);
    srv.lock().unwrap().offline = false;
    let report = env.sync(&mut Fake(srv.clone())).await.unwrap();
    assert_eq!(report.done, 2, "{report:?}");
    assert_eq!(srv.lock().unwrap().folders["Archive/2026"].msgs.len(), 1);
    assert_eq!(env.folder("Archive/2026").total, 1);
    assert_eq!(env.folder("INBOX").total, 1);
}

#[tokio::test]
async fn lost_blob_is_downloaded_again() {
    let srv = server();
    let env = Env::new();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    let id = env.store.ids_by_date(env.folder("INBOX").id).unwrap()[0];
    let blob = env.store.message(id).unwrap().unwrap().blob.unwrap();
    std::fs::remove_file(env._dir.path().join("blobs").join(&blob[..2]).join(format!("{blob}.eml.zst"))).unwrap();

    let refs = env.store.referenced_blobs().unwrap();
    let missing = env.blobs.gc(&refs, Duration::from_secs(3600)).unwrap().missing;
    assert_eq!(missing, vec![blob.clone()]);
    assert_eq!(env.store.forget_blobs(&missing).unwrap(), 1);
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    assert_eq!(env.store.message(id).unwrap().unwrap().blob, Some(blob.clone()));
    assert!(env.blobs.get(&blob).unwrap().ends_with(b"body second\r\n"));
}

fn draft(n: u32) -> Vec<u8> {
    format!("From: me@example.org\r\nSubject: draft {n}\r\nMessage-ID: <d{n}@x>\r\n\r\nv{n}\r\n").into_bytes()
}

const DRAFT: Flags = Flags::DRAFT.union(Flags::SEEN);

#[tokio::test]
async fn replaced_drafts_leave_one_version() {
    let srv = server();
    let env = Env::new();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    let folder = ops::ensure_folder(&env.store, "Drafts", Some("/")).unwrap();
    // Saved twice while offline: the first version is never uploaded.
    let v1 = ops::append(&env.store, &env.blobs, folder, &draft(1), DRAFT).unwrap();
    let v2 = ops::append(&env.store, &env.blobs, folder, &draft(2), DRAFT).unwrap();
    ops::remove_permanently(&env.store, &[v1]).unwrap();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    assert_eq!(
        srv.lock().unwrap().folders["Drafts"].msgs.values().map(|m| m.raw.clone()).collect::<Vec<_>>(),
        [draft(2)]
    );
    // Replaced once uploaded: expunged, not moved to Trash.
    let v3 = ops::append(&env.store, &env.blobs, folder, &draft(3), DRAFT).unwrap();
    ops::remove_permanently(&env.store, &[v2]).unwrap();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    {
        let s = srv.lock().unwrap();
        assert_eq!(s.folders["Drafts"].msgs.values().map(|m| m.raw.clone()).collect::<Vec<_>>(), [draft(3)]);
        assert!(s.folders["Trash"].msgs.is_empty());
    }
    assert_eq!(env.store.ids_by_date(folder).unwrap(), vec![v3]);
}

#[tokio::test]
async fn deleting_a_draft_before_its_upload() {
    let srv = server();
    let env = Env::new();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    let folder = ops::ensure_folder(&env.store, "Drafts", Some("/")).unwrap();
    let id = ops::append(&env.store, &env.blobs, folder, &draft(1), DRAFT).unwrap();
    ops::delete(&env.store, &[id]).unwrap();
    let report = env.sync(&mut Fake(srv.clone())).await.unwrap();
    assert!(report.dropped.is_empty(), "{report:?}");
    assert!(srv.lock().unwrap().folders["Drafts"].msgs.is_empty());
    assert_eq!(env.folder("Drafts").total, 0);
}

#[tokio::test]
async fn refused_draft_is_handed_back() {
    let srv = server();
    let env = Env::new();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    let archive = env.folder("Archive").id;
    srv.lock().unwrap().refuse_append = true;
    ops::append(&env.store, &env.blobs, archive, &draft(1), DRAFT).unwrap();
    // A sent copy isn't a draft: reported, but nothing to hand back.
    ops::append(&env.store, &env.blobs, archive, &draft(2), Flags::SEEN).unwrap();
    let report = env.sync(&mut Fake(srv.clone())).await.unwrap();
    assert_eq!(report.dropped.len(), 2, "{report:?}");
    assert_eq!(report.refused_drafts.len(), 1);
    assert_eq!(env.blobs.get(&report.refused_drafts[0]).unwrap(), draft(1));
}

#[tokio::test]
async fn draft_replaced_without_uidplus() {
    let srv = server();
    srv.lock().unwrap().no_uidplus = true;
    let env = Env::new();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    let folder = ops::ensure_folder(&env.store, "Drafts", Some("/")).unwrap();
    let v1 = ops::append(&env.store, &env.blobs, folder, &draft(1), DRAFT).unwrap();
    // Uploaded, but Drafts isn't synced yet: the UID is unknown.
    ops::replay(&env.store, &env.blobs, &mut Fake(srv.clone()), &mut Default::default()).await.unwrap();
    assert_eq!(env.store.message(v1).unwrap().unwrap().uid, None);
    ops::append(&env.store, &env.blobs, folder, &draft(2), DRAFT).unwrap();
    ops::remove_permanently(&env.store, &[v1]).unwrap();
    env.sync(&mut Fake(srv.clone())).await.unwrap();
    let left: Vec<_> = srv.lock().unwrap().folders["Drafts"].msgs.values().map(|m| m.raw.clone()).collect();
    assert_eq!(left, [draft(2)]);
    assert_eq!(env.folder("Drafts").total, 1);
}

#[tokio::test]
async fn draft_sent_while_it_is_uploaded() {
    for no_uidplus in [false, true] {
        let srv = server();
        let env = Env::new();
        env.sync(&mut Fake(srv.clone())).await.unwrap();
        let inbox_msg = env.store.ids_by_date(env.folder("INBOX").id).unwrap()[0];
        let folder = ops::ensure_folder(&env.store, "Drafts", Some("/")).unwrap();
        let id = ops::append(&env.store, &env.blobs, folder, &draft(1), DRAFT).unwrap();
        let store = Arc::new(Store::open(&env._dir.path().join("store.sqlite")).unwrap());
        // The same store object the replay uses, as in the app.
        let env_store = store.clone();
        {
            let mut s = srv.lock().unwrap();
            s.no_uidplus = no_uidplus;
            s.during_append = Some(Box::new(move || {
                ops::remove_permanently(&env_store, &[id]).unwrap();
                ops::set_flags(&env_store, &[inbox_msg], Flags::FLAGGED, Flags::empty()).unwrap();
            }));
        }
        ops::replay(&store, &env.blobs, &mut Fake(srv.clone()), &mut Default::default()).await.unwrap();
        assert!(srv.lock().unwrap().folders["Drafts"].msgs.is_empty(), "no_uidplus={no_uidplus}");
        // What the user did meanwhile is still queued, and carried out.
        ops::replay(&store, &env.blobs, &mut Fake(srv.clone()), &mut Default::default()).await.unwrap();
        assert_eq!(srv.lock().unwrap().folders["INBOX"].msgs[&2].flags, Flags::FLAGGED);
    }
}
