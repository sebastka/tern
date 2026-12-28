//! Offline operation queue (ARCHITECTURE.md §9).
//!
//! Every user action is applied to the local store first, recorded as a
//! [`PendingOp`] and replayed against the server when online. Ops reference
//! folders by server name so they survive folder table changes.
//!
//! Conflict policy: flags are server-wins (a failed flag op is dropped after
//! a few attempts and the next sync restores the server state); moves the
//! user made are local-wins (retried until the server accepts them, unless
//! the source message is gone).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::backend::{BackendError, MailBackend};
use crate::blobs::{BlobHash, BlobStore};
use crate::model::*;
use crate::store::Store;
use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PendingOp {
    SetFlags {
        folder: String,
        uids: Vec<u32>,
        messages: Vec<MessageId>,
        add: Flags,
        remove: Flags,
        /// UIDVALIDITY the UIDs belong to; the op is dropped if it changed.
        #[serde(default)]
        uidvalidity: Option<u32>,
    },
    Move {
        from: String,
        to: String,
        uids: Vec<u32>,
        messages: Vec<MessageId>,
        #[serde(default)]
        uidvalidity: Option<u32>,
    },
    Expunge {
        folder: String,
        uids: Vec<u32>,
        #[serde(default)]
        uidvalidity: Option<u32>,
    },
    /// Expunge an uploaded message whose UID the server didn't tell (no
    /// UIDPLUS).
    ExpungeCopy {
        folder: String,
        message_id: String,
    },
    Append {
        folder: String,
        blob: String,
        flags: Flags,
        message: Option<MessageId>,
    },
    CreateFolder {
        name: String,
    },
}

/// Permanent failures before an op is dropped.
const MAX_ATTEMPTS: u32 = 5;

/// Group messages by folder, keeping only those that exist.
fn by_folder(store: &Store, ids: &[MessageId]) -> Result<BTreeMap<FolderId, Vec<MessageSummary>>> {
    let mut map: BTreeMap<FolderId, Vec<MessageSummary>> = BTreeMap::new();
    for m in store.messages(ids)? {
        map.entry(m.folder_id).or_default().push(m);
    }
    Ok(map)
}

fn folder_name(store: &Store, id: FolderId) -> Result<String> {
    Ok(folder_info(store, id)?.0)
}

/// Name and UIDVALIDITY of a folder.
fn folder_info(store: &Store, id: FolderId) -> Result<(String, Option<u32>)> {
    store.folder(id)?.map(|f| (f.name, f.uidvalidity)).ok_or_else(|| Error::Other(format!("folder {id} not found")))
}

/// Change flags locally and queue the change.
pub fn set_flags(store: &Store, ids: &[MessageId], add: Flags, remove: Flags) -> Result<()> {
    for (folder, msgs) in by_folder(store, ids)? {
        let ids: Vec<_> = msgs.iter().map(|m| m.id).collect();
        store.set_flags_local(&ids, add, remove)?;
        // Messages without a UID only exist locally so far; the flags travel
        // with their Append op or are lost to server-wins on adoption.
        let (uids, messages): (Vec<u32>, Vec<MessageId>) = msgs.iter().filter_map(|m| m.uid.map(|u| (u, m.id))).unzip();
        if !uids.is_empty() {
            let (folder, uidvalidity) = folder_info(store, folder)?;
            store.push_op(&PendingOp::SetFlags { folder, uids, messages, add, remove, uidvalidity })?;
        }
    }
    Ok(())
}

/// Move messages locally and queue the move.
pub fn move_messages(store: &Store, ids: &[MessageId], to: FolderId) -> Result<()> {
    let to_name = folder_name(store, to)?;
    for (folder, msgs) in by_folder(store, ids)? {
        if folder == to {
            continue;
        }
        if msgs.iter().any(|m| m.uid.is_none()) {
            return Err(Error::Other("a selected message is not on the server yet; try again after sync".into()));
        }
        let uids: Vec<u32> = msgs.iter().filter_map(|m| m.uid).collect();
        let messages: Vec<MessageId> = msgs.iter().map(|m| m.id).collect();
        let (from, uidvalidity) = folder_info(store, folder)?;
        store.move_local(&messages, to)?;
        store.push_op(&PendingOp::Move { from, to: to_name.clone(), uids, messages, uidvalidity })?;
    }
    Ok(())
}

/// Remove messages for good, without going through Trash (a draft that was
/// sent or replaced by a newer version). Uploads still queued are cancelled.
pub fn remove_permanently(store: &Store, ids: &[MessageId]) -> Result<()> {
    for (folder, msgs) in by_folder(store, ids)? {
        let mut cancelled = Vec::new();
        for (op_id, op) in store.pending_ops()? {
            if let PendingOp::Append { message: Some(m), .. } = op
                && msgs.iter().any(|s| s.id == m && s.uid.is_none())
            {
                store.remove_op(op_id)?;
                cancelled.push(m);
            }
        }
        // Read again: a running upload may just have got its UID.
        let ids: Vec<MessageId> = msgs.iter().map(|m| m.id).collect();
        let now = store.messages(&ids)?;
        let uids: Vec<u32> = now.iter().filter_map(|m| m.uid).collect();
        let (name, uidvalidity) = folder_info(store, folder)?;
        store.delete_local(&ids)?;
        // Uploaded, but its UID isn't known yet.
        for m in now.into_iter().filter(|m| m.uid.is_none() && !cancelled.contains(&m.id)) {
            if let Some(message_id) = m.envelope.message_id {
                store.push_op(&PendingOp::ExpungeCopy { folder: name.clone(), message_id })?;
            }
        }
        if !uids.is_empty() {
            store.push_op(&PendingOp::Expunge { folder: name, uids, uidvalidity })?;
        }
    }
    Ok(())
}

/// Delete: move to Trash, or remove permanently when already in Trash (or
/// when the account has no Trash folder). Drafts not uploaded yet are only
/// known here, so they are removed at once.
pub fn delete(store: &Store, ids: &[MessageId]) -> Result<()> {
    let (unsent, ids): (Vec<_>, Vec<_>) =
        store.messages(ids)?.into_iter().partition(|m| m.uid.is_none() && m.flags.contains(Flags::DRAFT));
    remove_permanently(store, &unsent.iter().map(|m| m.id).collect::<Vec<_>>())?;
    let ids = &ids.iter().map(|m| m.id).collect::<Vec<_>>()[..];
    let trash = store.folder_by_role(FolderRole::Trash)?;
    for (folder, msgs) in by_folder(store, ids)? {
        let ids: Vec<_> = msgs.iter().map(|m| m.id).collect();
        match &trash {
            Some(t) if t.id != folder => move_messages(store, &ids, t.id)?,
            _ => {
                let uids: Vec<u32> = msgs.iter().filter_map(|m| m.uid).collect();
                let (name, uidvalidity) = folder_info(store, folder)?;
                store.delete_local(&ids)?;
                if !uids.is_empty() {
                    store.push_op(&PendingOp::Expunge { folder: name, uids, uidvalidity })?;
                }
            }
        }
    }
    Ok(())
}

/// The folder named `name`, created locally and queued for creation on the
/// server if it doesn't exist yet. Messages can be moved into it right away;
/// the queue keeps the order (create first, then move).
pub fn ensure_folder(store: &Store, name: &str, delimiter: Option<&str>) -> Result<FolderId> {
    if let Some(f) = store.folder_by_name(name)? {
        return Ok(f.id);
    }
    let id = store.create_folder_local(name, delimiter)?;
    store.push_op(&PendingOp::CreateFolder { name: name.to_owned() })?;
    Ok(id)
}

/// Store a message locally in `folder` and queue its upload (sent copies,
/// drafts).
pub fn append(store: &Store, blobs: &BlobStore, folder: FolderId, raw: &[u8], flags: Flags) -> Result<MessageId> {
    let blob = blobs.put(raw)?;
    blobs.sync()?;
    let env = crate::headers::parse_envelope(raw, Some(now()));
    let id = store.insert_local(folder, &blob, flags, raw.len() as u32, &env)?;
    store.push_op(&PendingOp::Append { folder: folder_name(store, folder)?, blob, flags, message: Some(id) })?;
    Ok(id)
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Outcome of a replay run.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReplayReport {
    pub done: usize,
    /// Ops dropped after repeated permanent failures, with the last error.
    pub dropped: Vec<String>,
    /// Drafts the server refused to store. Their blobs are the only copy, so
    /// the caller must hand them back to the user.
    pub refused_drafts: Vec<BlobHash>,
    /// Ops still queued (we went offline).
    pub remaining: usize,
}

/// Replay queued ops in order. Stops at the first transient (network) error
/// so ordering is preserved; the rest waits for the next run. `report` is
/// filled in either way: ops may have been dropped before the error.
pub async fn replay(
    store: &Store,
    blobs: &BlobStore,
    backend: &mut dyn MailBackend,
    report: &mut ReplayReport,
) -> Result<()> {
    let ops = store.pending_ops()?;
    for (i, (id, op)) in ops.iter().enumerate() {
        // Cancelled since the list was read (a draft was sent or replaced).
        if !store.has_op(*id)? {
            continue;
        }
        debug!(?op, "replaying");
        match run_op(store, blobs, backend, *id, op).await {
            Ok(()) => {
                store.remove_op(*id)?;
                report.done += 1;
            }
            // Also with a wrong password: that isn't the op's fault, and each
            // further one would only be another failed login.
            Err(Error::Backend(e)) if e.is_transient() || matches!(e, BackendError::Auth(_)) => {
                report.remaining = ops.len() - i;
                return Err(Error::Backend(e));
            }
            Err(e) => {
                let attempts = store.op_failed(*id, &e.to_string())?;
                warn!(%e, attempts, "pending op failed");
                if attempts >= MAX_ATTEMPTS || matches!(e, Error::Backend(BackendError::Refused(_))) {
                    store.remove_op(*id)?;
                    let mut kept = "";
                    match op {
                        PendingOp::Append { blob, flags, .. } if flags.contains(Flags::DRAFT) => {
                            release(store, op)?;
                            report.refused_drafts.push(blob.clone());
                        }
                        // The only copy of a sent message, e.g. with a full
                        // mailbox: it stays in the folder, on this computer.
                        PendingOp::Append { .. } => kept = " (the message is only kept on this computer)",
                        _ => release(store, op)?,
                    }
                    report.dropped.push(format!("{}: {e}{kept}", describe(op)));
                }
            }
        }
    }
    Ok(())
}

/// Undo the local side of a dropped op so the next sync shows the server
/// state again (server wins).
fn release(store: &Store, op: &PendingOp) -> Result<()> {
    match op {
        PendingOp::SetFlags { folder, messages, .. } => {
            for &m in messages {
                store.confirm_local(m, None)?;
            }
            // Flag changes skipped meanwhile are older than the folder's
            // HIGHESTMODSEQ now: force a full flag fetch.
            store.forget_modseq(folder)?;
        }
        // The server still has the originals in the source folder; the next
        // sync brings them back there. Drop the placeholders in the target.
        PendingOp::Move { messages, .. } => store.delete_placeholders(messages)?,
        // Handed back to the user.
        PendingOp::Append { message: Some(m), .. } => store.delete_placeholders(std::slice::from_ref(m))?,
        _ => {}
    }
    Ok(())
}

fn describe(op: &PendingOp) -> String {
    match op {
        PendingOp::SetFlags { folder, uids, .. } => format!("flag change of {} message(s) in {folder}", uids.len()),
        PendingOp::Move { from, to, uids, .. } => format!("move of {} message(s) from {from} to {to}", uids.len()),
        PendingOp::Expunge { folder, uids, .. } => format!("deletion of {} message(s) in {folder}", uids.len()),
        PendingOp::ExpungeCopy { folder, .. } => format!("deletion of a message in {folder}"),
        PendingOp::Append { folder, .. } => format!("upload to {folder}"),
        PendingOp::CreateFolder { name } => format!("creation of folder {name}"),
    }
}

/// Select `folder` and make sure its UIDs still mean what they meant when
/// the op was queued.
async fn select_checked(backend: &mut dyn MailBackend, folder: &str, uidvalidity: Option<u32>) -> Result<()> {
    let st = backend.select(folder).await?;
    match uidvalidity {
        Some(v) if v != st.uidvalidity => Err(Error::Backend(BackendError::Refused(format!(
            "{folder} was reset on the server (UIDVALIDITY changed)"
        )))),
        _ => Ok(()),
    }
}

/// A recently uploaded message, found by its Message-ID.
async fn find_copy(backend: &mut dyn MailBackend, folder: &str, message_id: &str) -> Result<Vec<u32>> {
    backend.select(folder).await?;
    let mut uids = backend.uids(folder).await?;
    uids.sort_unstable();
    let recent = &uids[uids.len().saturating_sub(100)..];
    if recent.is_empty() {
        return Ok(Vec::new());
    }
    let headers = backend.fetch_headers(folder, recent).await?;
    let is_it =
        |h: &&RemoteHeader| crate::headers::parse_envelope(&h.header, None).message_id.as_deref() == Some(message_id);
    Ok(headers.iter().filter(is_it).map(|h| h.uid).collect())
}

async fn expunge_copy(backend: &mut dyn MailBackend, folder: &str, message_id: &str) -> Result<()> {
    let found = find_copy(backend, folder, message_id).await?;
    if !found.is_empty() {
        backend.expunge(folder, &found).await?;
    }
    Ok(())
}

async fn run_op(
    store: &Store,
    blobs: &BlobStore,
    backend: &mut dyn MailBackend,
    op_id: i64,
    op: &PendingOp,
) -> Result<()> {
    match op {
        PendingOp::SetFlags { folder, uids, messages, add, remove, uidvalidity } => {
            select_checked(backend, folder, *uidvalidity).await?;
            backend.store_flags(folder, uids, *add, *remove).await?;
            for &m in messages {
                store.confirm_local(m, None)?;
            }
        }
        PendingOp::Move { from, to, uids, messages, uidvalidity } => {
            select_checked(backend, from, *uidvalidity).await?;
            let new = backend.move_messages(from, uids, to).await?;
            for (i, &m) in messages.iter().enumerate() {
                let uid = new.get(i).copied().flatten();
                // Without a UID from the server and without a Message-ID the
                // copy can never be matched up: let the next sync bring the
                // server's copy instead of keeping a duplicate.
                if uid.is_none() && store.message(m)?.is_some_and(|s| s.envelope.message_id.is_none()) {
                    store.delete_placeholders(&[m])?;
                } else {
                    store.confirm_local(m, uid)?;
                }
            }
        }
        PendingOp::Expunge { folder, uids, uidvalidity } => {
            select_checked(backend, folder, *uidvalidity).await?;
            backend.expunge(folder, uids).await?;
        }
        PendingOp::ExpungeCopy { folder, message_id } => expunge_copy(backend, folder, message_id).await?,
        PendingOp::CreateFolder { name } => backend.create_folder(name).await?,
        PendingOp::Append { folder, blob, flags, message } => {
            let raw = blobs.get(blob)?;
            let message_id = crate::headers::parse_envelope(&raw, None).message_id;
            // An earlier attempt may have worked, without us hearing of it.
            let earlier = match &message_id {
                Some(id) if store.op_started(op_id)? => find_copy(backend, folder, id).await?.last().copied(),
                _ => None,
            };
            let uid = match earlier {
                Some(uid) => Some(uid),
                None => backend.append(folder, *flags, &raw).await?,
            };
            // Cancelled during the upload: take the server's copy back.
            if !store.has_op(op_id)? {
                match (uid, message_id) {
                    (Some(uid), _) => backend.expunge(folder, &[uid]).await?,
                    (None, Some(id)) => expunge_copy(backend, folder, &id).await?,
                    (None, None) => {}
                }
                return Ok(());
            }
            if let Some(m) = message {
                store.confirm_local(*m, uid)?;
            }
        }
    }
    Ok(())
}
