//! JMAP backend for Tern (RFC 8620, RFC 8621).
//!
//! The sync engine works with folders and numbered messages; [`mirror`] gives
//! it those. One request tells what changed in the whole account, so the
//! engine finds out at once which folders it can skip.

mod client;
mod mirror;
mod send;
mod sse;

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::{StreamExt, TryStreamExt};
use serde_json::{Map, Value, json};
use tern_core::backend::{BackendError, BackendResult, MailBackend, WaitOutcome};
use tern_core::model::*;
use tracing::{debug, info};

use crate::client::{Answers, CallError, result_of, set_error};
pub use crate::client::{JmapClient, JmapSettings, Login, Watcher};
use crate::mirror::{Email, Entry, Mailbox, Mirror};
pub use crate::send::Outgoing;

/// JMAP keywords of the flags. There is no \Deleted: a message is deleted, or
/// it isn't.
const KEYWORDS: [(Flags, &str); 5] = [
    (Flags::SEEN, "$seen"),
    (Flags::ANSWERED, "$answered"),
    (Flags::FLAGGED, "$flagged"),
    (Flags::DRAFT, "$draft"),
    (Flags::FORWARDED, "$forwarded"),
];

/// Header fields the message index is made from.
const HEADERS: [&str; 9] =
    ["From", "To", "Cc", "Subject", "Date", "Message-ID", "In-Reply-To", "References", "Content-Type"];

const PROPERTIES: [&str; 6] = ["id", "blobId", "mailboxIds", "keywords", "size", "receivedAt"];

/// After asking for changes, don't ask again for this long when the engine
/// goes from folder to folder.
const FRESH: Duration = Duration::from_secs(5);

/// Attempts when others change the same things at the same time.
const TRIES: usize = 5;

pub struct JmapBackend {
    client: JmapClient,
    mirror: Mirror,
    refreshed: Option<Instant>,
    mailboxes: Vec<Mailbox>,
    push: bool,
    watcher: Watcher,
    page: usize,
}

impl JmapBackend {
    /// `table`: where the message numbers are kept.
    pub fn new(client: JmapClient, table: &Path) -> BackendResult<Self> {
        Ok(Self {
            mirror: Mirror::open(table)?,
            watcher: Watcher::new(client.clone()),
            client,
            refreshed: None,
            mailboxes: Vec::new(),
            push: false,
            page: usize::MAX,
        })
    }

    /// Ask for at most `n` messages at a time (for tests).
    pub fn with_page_size(mut self, n: usize) -> Self {
        self.page = n;
        self
    }

    /// Bring the mirror up to date.
    async fn refresh(&mut self) -> BackendResult<()> {
        let session = self.client.session().await?;
        self.push = session.has_events();
        let page = session.max_get.min(self.page);
        self.mirror.bind(&session.identity())?;
        match self.mirror.state()? {
            None => self.list_all(page).await?,
            Some(state) => match self.changes(state, page).await {
                Err(e) if e.is("cannotCalculateChanges") || e.is("invalidArguments") => {
                    info!("the server doesn't know what changed; listing all messages");
                    self.list_all(page).await?;
                }
                r => r?,
            },
        }
        self.refreshed = Some(Instant::now());
        Ok(())
    }

    async fn changes(&mut self, mut state: String, max: usize) -> Result<(), CallError> {
        let mut first = true;
        loop {
            let get = |path: &str| {
                ("Email/get", json!({"#ids": result_of(0, "Email/changes", path), "properties": PROPERTIES}))
            };
            let mut calls = vec![
                ("Email/changes", json!({"sinceState": state, "maxChanges": max})),
                get("/created"),
                get("/updated"),
            ];
            if first {
                calls.push(mailbox_get());
            }
            let answers = self.client.call(calls).await?;
            if first {
                // Before the messages, which may be in new ones.
                self.take_mailboxes(answers.get(3)?)?;
                first = false;
            }
            let changes = answers.get(0)?;
            let new_state = text(changes, "newState")?;
            let mut created = emails(answers.get(1)?)?;
            created.sort_by_key(|e| e.received);
            self.mirror.apply(&created)?;
            self.mirror.apply(&emails(answers.get(2)?)?)?;
            self.mirror.remove(&ids(&changes["destroyed"]))?;
            self.mirror.set_state(&new_state)?;
            if changes["hasMoreChanges"].as_bool() != Some(true) {
                return Ok(());
            }
            if new_state == state {
                return Err(BackendError::Protocol("the server's changes never end".into()).into());
            }
            state = new_state;
        }
    }

    /// Take over the complete list of messages, oldest first.
    async fn list_all(&mut self, max: usize) -> BackendResult<()> {
        for _ in 0..TRIES {
            match self.try_list_all(max).await {
                // The message to go on from was deleted meanwhile.
                Err(e) if e.is("anchorNotFound") => debug!("listing the messages again"),
                r => return Ok(r?),
            }
        }
        Err(BackendError::Connection("the messages change too quickly to list them".into()))
    }

    async fn try_list_all(&mut self, max: usize) -> Result<(), CallError> {
        // The state first: what happens from here on is reported as changes.
        let answers = self.client.call(vec![("Email/get", json!({"ids": []})), mailbox_get()]).await?;
        let state = text(answers.get(0)?, "state")?;
        self.take_mailboxes(answers.get(1)?)?;
        let mut listed: HashSet<String> = HashSet::new();
        let mut existing: HashSet<String> = HashSet::new();
        let mut last: Option<String> = None;
        loop {
            let mut query = json!({"sort": [{"property": "receivedAt", "isAscending": true}], "limit": max});
            if let Some(last) = &last {
                query["anchor"] = last.as_str().into();
                query["anchorOffset"] = 1.into();
            }
            let get = json!({"#ids": result_of(0, "Email/query", "/ids"), "properties": PROPERTIES});
            let answers = self.client.call(vec![("Email/query", query), ("Email/get", get)]).await?;
            let page = ids(&answers.get(0)?["ids"]);
            let Some(end) = page.last().cloned() else { break };
            let mut found = emails(answers.get(1)?)?;
            found.sort_by_key(|e| e.received);
            self.mirror.apply(&found)?;
            // The list may lag behind and name messages that were just deleted.
            existing.extend(found.into_iter().map(|e| e.id));
            let before = listed.len();
            listed.extend(page);
            if listed.len() == before {
                return Err(BackendError::Protocol("the server's message list never ends".into()).into());
            }
            last = Some(end);
        }
        self.mirror.retain(&existing)?;
        self.mirror.set_state(&state)?;
        Ok(())
    }

    fn take_mailboxes(&mut self, answer: &Value) -> BackendResult<()> {
        self.mailboxes = mailboxes(answer)?;
        self.mirror.set_mailboxes(&self.mailboxes)
    }

    /// Id of a mailbox; looks for a new one on the server if needed.
    async fn mailbox(&mut self, name: &str) -> BackendResult<String> {
        if self.refreshed.is_none() {
            self.refresh().await?;
        }
        if let Some(id) = self.mirror.mailbox(name)? {
            return Ok(id);
        }
        self.refresh().await?;
        self.mirror.mailbox(name)?.ok_or_else(|| BackendError::Refused(format!("there is no folder {name}")))
    }

    /// `Email/set` with the same patch for many messages. Returns the ids of
    /// those that don't exist any more.
    async fn patch(&mut self, entries: &[Entry], patch: &Value) -> BackendResult<HashSet<String>> {
        let max = self.client.session().await?.max_set;
        let mut gone = HashSet::new();
        for chunk in entries.chunks(max) {
            let update: Map<String, Value> = chunk.iter().map(|e| (e.id.clone(), patch.clone())).collect();
            // The mirror learns the rest from the server.
            self.refreshed = None;
            let answers = self.client.call(vec![("Email/set", json!({"update": update}))]).await?;
            for (id, e) in answers.get(0)?["notUpdated"].as_object().into_iter().flatten() {
                if e["type"] == "notFound" {
                    gone.insert(id.clone());
                } else {
                    return Err(set_error(e));
                }
            }
        }
        Ok(gone)
    }
}

/// Take messages out of a mailbox, and destroy those that are in no other.
async fn take_out(client: &JmapClient, ids: &[String], mailbox: &str) -> Result<(), CallError> {
    let get = json!({"ids": ids, "properties": ["id", "mailboxIds"]});
    let answers: Answers = client.call(vec![("Email/get", get)]).await?;
    let answer = answers.get(0)?;
    let mut update = Map::new();
    let mut destroy = Vec::new();
    for e in answer["list"].as_array().into_iter().flatten() {
        let id = text(e, "id")?;
        let mut mailboxes: Vec<&String> = set_of(&e["mailboxIds"]).collect();
        let all = mailboxes.len();
        mailboxes.retain(|m| *m != mailbox);
        if mailboxes.len() == all {
            continue; // no longer there
        }
        if mailboxes.is_empty() {
            destroy.push(id);
        } else {
            update.insert(id, json!({format!("mailboxIds/{mailbox}"): null}));
        }
    }
    if update.is_empty() && destroy.is_empty() {
        return Ok(());
    }
    let set = json!({"ifInState": text(answer, "state")?, "update": update, "destroy": destroy});
    let answers = client.call(vec![("Email/set", set)]).await?;
    let answer = answers.get(0)?;
    for list in ["notUpdated", "notDestroyed"] {
        if let Some((_, e)) = answer[list].as_object().into_iter().flatten().find(|(_, e)| e["type"] != "notFound") {
            return Err(set_error(e).into());
        }
    }
    Ok(())
}

fn mailbox_get() -> (&'static str, Value) {
    ("Mailbox/get", json!({"ids": null, "properties": ["id", "name", "parentId", "role", "myRights"]}))
}

fn text(v: &Value, key: &str) -> BackendResult<String> {
    v[key].as_str().map(str::to_owned).ok_or_else(|| BackendError::Protocol(format!("no {key} in the answer")))
}

fn ids(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|i| i.as_str().map(str::to_owned)).collect()
}

/// The keys whose value is `true`.
fn set_of(v: &Value) -> impl Iterator<Item = &String> {
    v.as_object().into_iter().flatten().filter(|(_, v)| **v == Value::Bool(true)).map(|(k, _)| k)
}

fn keywords_of(flags: Flags) -> impl Iterator<Item = &'static str> {
    KEYWORDS.iter().filter(move |(f, _)| flags.contains(*f)).map(|(_, k)| *k)
}

fn received(v: &Value) -> Option<i64> {
    v["receivedAt"].as_str()?.parse::<jiff::Timestamp>().ok().map(|t| t.as_second())
}

/// The messages in an `Email/get` answer.
fn emails(answer: &Value) -> BackendResult<Vec<Email>> {
    let list = answer["list"].as_array().ok_or_else(|| BackendError::Protocol("no messages in the answer".into()))?;
    list.iter()
        .map(|e| {
            let mut flags = Flags::empty();
            let mut keywords = Vec::new();
            for k in set_of(&e["keywords"]) {
                match KEYWORDS.iter().find(|(_, name)| name.eq_ignore_ascii_case(k)) {
                    Some((f, _)) => flags = flags | *f,
                    None => keywords.push(k.clone()),
                }
            }
            keywords.sort();
            Ok(Email {
                id: text(e, "id")?,
                blob: text(e, "blobId")?,
                mailboxes: set_of(&e["mailboxIds"]).cloned().collect(),
                flags,
                keywords,
                size: e["size"].as_u64().unwrap_or(0).min(u64::from(u32::MAX)) as u32,
                received: received(e),
            })
        })
        .collect()
}

/// The mailboxes in a `Mailbox/get` answer.
fn mailboxes(answer: &Value) -> BackendResult<Vec<Mailbox>> {
    // What isn't listed is deleted here: only believe a real list.
    let list = answer["list"]
        .as_array()
        .ok_or_else(|| BackendError::Protocol("the server's answer has no list of mailboxes".into()))?;
    let string = |v: &Value| v.as_str().map(str::to_owned);
    let plain: Vec<(String, String, Option<String>)> =
        list.iter().filter_map(|m| Some((string(&m["id"])?, string(&m["name"])?, string(&m["parentId"])))).collect();
    let mut names = mirror::full_names(&plain);
    Ok(list
        .iter()
        .filter_map(|m| {
            let id = string(&m["id"])?;
            Some(Mailbox {
                name: names.remove(&id)?,
                id,
                role: m["role"].as_str().and_then(FolderRole::parse),
                readable: m["myRights"]["mayReadItems"].as_bool() != Some(false),
            })
        })
        .collect())
}

/// Header block made of the fields in an `Email/get` answer.
fn header_block(e: &Value) -> Vec<u8> {
    let mut block = String::new();
    for name in HEADERS {
        if let Some(value) = e[format!("header:{name}")].as_str() {
            block.push_str(&format!("{name}:{}\r\n", value.trim_end()));
        }
    }
    block.push_str("\r\n");
    block.into_bytes()
}

#[async_trait]
impl MailBackend for JmapBackend {
    fn caps(&self) -> BackendCaps {
        // The mirror counts changes and knows the numbers after a move.
        BackendCaps { condstore: true, qresync: false, idle: self.push, move_: true, uidplus: true }
    }

    async fn list_folders(&mut self) -> BackendResult<Vec<RemoteFolder>> {
        self.refresh().await?;
        self.mailboxes
            .iter()
            .map(|m| {
                Ok(RemoteFolder {
                    name: m.name.clone(),
                    delimiter: Some("/".into()),
                    role: m.role,
                    selectable: m.readable,
                    status: Some(self.mirror.status(&m.id)?),
                })
            })
            .collect()
    }

    async fn select(&mut self, folder: &str) -> BackendResult<FolderStatus> {
        if self.refreshed.is_none_or(|t| t.elapsed() > FRESH) {
            self.refresh().await?;
        }
        let id = self.mailbox(folder).await?;
        self.mirror.status(&id)
    }

    async fn uids(&mut self, folder: &str) -> BackendResult<Vec<u32>> {
        let id = self.mailbox(folder).await?;
        self.mirror.uids(&id)
    }

    async fn fetch_headers(&mut self, folder: &str, uids: &[u32]) -> BackendResult<Vec<RemoteHeader>> {
        let mailbox = self.mailbox(folder).await?;
        let entries = self.mirror.entries(&mailbox, uids)?;
        let max = self.client.session().await?.max_get;
        let properties: Vec<String> =
            ["id".to_owned()].into_iter().chain(HEADERS.iter().map(|h| format!("header:{h}"))).collect();
        let mut headers = Vec::with_capacity(entries.len());
        for chunk in entries.chunks(max) {
            let ids: Vec<&str> = chunk.iter().map(|e| e.id.as_str()).collect();
            let get = json!({"ids": ids, "properties": properties});
            let answers = self.client.call(vec![("Email/get", get)]).await?;
            let list = answers.get(0)?["list"].as_array().cloned().unwrap_or_default();
            let blocks: std::collections::HashMap<&str, Vec<u8>> =
                list.iter().filter_map(|e| Some((e["id"].as_str()?, header_block(e)))).collect();
            headers.extend(chunk.iter().filter_map(|e| {
                Some(RemoteHeader {
                    uid: e.uid,
                    flags: e.flags,
                    keywords: e.keywords.clone(),
                    size: e.size,
                    modseq: Some(e.modseq),
                    internal_date: e.received,
                    header: blocks.get(e.id.as_str())?.clone(),
                })
            }));
        }
        Ok(headers)
    }

    async fn fetch_flags(&mut self, folder: &str, changed_since: Option<u64>) -> BackendResult<Vec<RemoteFlags>> {
        let mailbox = self.mailbox(folder).await?;
        let changed = self.mirror.changed_since(&mailbox, changed_since.unwrap_or(0))?;
        Ok(changed
            .into_iter()
            .map(|e| RemoteFlags { uid: e.uid, flags: e.flags, keywords: e.keywords, modseq: Some(e.modseq) })
            .collect())
    }

    async fn fetch_bodies(&mut self, folder: &str, uids: &[u32]) -> BackendResult<Vec<(u32, Vec<u8>)>> {
        let mailbox = self.mailbox(folder).await?;
        let entries = self.mirror.entries(&mailbox, uids)?;
        let parallel = self.client.session().await?.max_requests;
        let client = &self.client;
        let bodies: Vec<Option<(u32, Vec<u8>)>> = futures::stream::iter(
            entries
                .into_iter()
                .map(|e| async move { BackendResult::Ok(client.download(&e.blob).await?.map(|raw| (e.uid, raw))) }),
        )
        .buffered(parallel)
        .try_collect()
        .await?;
        Ok(bodies.into_iter().flatten().collect())
    }

    async fn store_flags(&mut self, folder: &str, uids: &[u32], add: Flags, remove: Flags) -> BackendResult<()> {
        let mailbox = self.mailbox(folder).await?;
        let entries = self.mirror.entries(&mailbox, uids)?;
        let on = keywords_of(add).map(|k| (format!("keywords/{k}"), Value::Bool(true)));
        let off = keywords_of(remove).map(|k| (format!("keywords/{k}"), Value::Null));
        let patch: Map<String, Value> = on.chain(off).collect();
        if !patch.is_empty() {
            self.patch(&entries, &patch.into()).await?;
        }
        Ok(())
    }

    async fn move_messages(&mut self, from: &str, uids: &[u32], to: &str) -> BackendResult<Vec<Option<u32>>> {
        let source = self.mailbox(from).await?;
        let target = self.mailbox(to).await?;
        let entries = self.mirror.entries(&source, uids)?;
        let mut patch = Map::new();
        patch.insert(format!("mailboxIds/{source}"), Value::Null);
        patch.insert(format!("mailboxIds/{target}"), true.into());
        let gone = self.patch(&entries, &patch.into()).await?;
        let moved: Vec<&Entry> = entries.iter().filter(|e| !gone.contains(&e.id)).collect();
        if moved.is_empty() && !uids.is_empty() {
            return Err(BackendError::Refused("the messages don't exist any more".into()));
        }
        let ids: Vec<String> = moved.iter().map(|e| e.id.clone()).collect();
        let new = self.mirror.moved(&ids, &source, &target)?;
        let by_uid: std::collections::HashMap<u32, Option<u32>> = moved.iter().map(|e| e.uid).zip(new).collect();
        Ok(uids.iter().map(|u| by_uid.get(u).copied().flatten()).collect())
    }

    /// Takes the messages out of the folder; those in no other are destroyed.
    async fn expunge(&mut self, folder: &str, uids: &[u32]) -> BackendResult<()> {
        let mailbox = self.mailbox(folder).await?;
        let entries = self.mirror.entries(&mailbox, uids)?;
        let session = self.client.session().await?;
        for chunk in entries.chunks(session.max_set.min(session.max_get)) {
            let ids: Vec<String> = chunk.iter().map(|e| e.id.clone()).collect();
            let mut tries = 0;
            loop {
                self.refreshed = None;
                match take_out(&self.client, &ids, &mailbox).await {
                    Ok(()) => break,
                    // Something changed since we looked; it may have been moved.
                    Err(e) if e.is("stateMismatch") && tries < TRIES => tries += 1,
                    Err(e) if e.is("stateMismatch") => {
                        return Err(BackendError::Connection("the mailbox is changing too quickly".into()));
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            self.mirror.left(&ids, &mailbox)?;
        }
        Ok(())
    }

    async fn create_folder(&mut self, name: &str) -> BackendResult<()> {
        self.refreshed = None;
        self.client.ensure_mailbox(name).await?;
        self.refresh().await
    }

    async fn append(&mut self, folder: &str, flags: Flags, raw: &[u8]) -> BackendResult<Option<u32>> {
        let mailbox = self.mailbox(folder).await?;
        let blob = self.client.upload(raw).await?;
        let keywords: Map<String, Value> = keywords_of(flags).map(|k| (k.to_owned(), true.into())).collect();
        self.refreshed = None;
        let import = json!({"emails": {"e": {
            "blobId": blob, "mailboxIds": {mailbox.as_str(): true}, "keywords": keywords,
        }}});
        let answers = self.client.call(vec![("Email/import", import)]).await?;
        let answer = answers.get(0)?;
        let refused = &answer["notCreated"]["e"];
        let id = if refused["type"] == "alreadyExists" {
            // The server keeps one copy: put that in the folder.
            let id = text(refused, "existingId")?;
            let mut patch: Map<String, Value> =
                keywords.into_iter().map(|(k, v)| (format!("keywords/{k}"), v)).collect();
            patch.insert(format!("mailboxIds/{mailbox}"), true.into());
            let set = json!({"update": {id.as_str(): patch}});
            let answers = self.client.call(vec![("Email/set", set)]).await?;
            if let Some(e) = answers.get(0)?["notUpdated"].get(&id) {
                return Err(set_error(e));
            }
            id
        } else if refused.is_object() {
            return Err(set_error(refused));
        } else {
            text(&answer["created"]["e"], "id")?
        };
        // Its number, for which the mirror must know it.
        self.refresh().await?;
        self.mirror.uid_of(&mailbox, &id)
    }

    async fn wait_for_changes(&mut self, _folder: &str, timeout: Duration) -> BackendResult<WaitOutcome> {
        self.watcher.wait(timeout).await
    }

    async fn logout(&mut self) {
        // There is no connection to speak of.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_messages() {
        let answer = json!({"list": [{
            "id": "e1", "blobId": "b1", "size": 7, "receivedAt": "2026-10-04T10:00:00Z",
            "mailboxIds": {"m1": true, "m2": true},
            "keywords": {"$seen": true, "$Forwarded": true, "work": true, "$flagged": false},
        }]});
        let e = &emails(&answer).unwrap()[0];
        assert_eq!(e.flags, Flags::SEEN | Flags::FORWARDED);
        assert_eq!((e.keywords.as_slice(), e.received), (&["work".to_owned()][..], Some(1_791_108_000)));
        assert_eq!(e.mailboxes, ["m1", "m2"]);
    }

    #[test]
    fn header_fields_make_an_envelope() {
        let block = header_block(&json!({
            "header:Subject": " =?utf-8?q?S=C3=A9b?=\r\n and more",
            "header:From": " Ann <ann@example.org>",
            "header:Cc": null,
            "header:Message-ID": " <1@example.org>\r\n",
        }));
        let env = tern_core::headers::parse_envelope(&block, Some(5));
        assert_eq!((env.subject.as_str(), env.date), ("Séb and more", 5));
        assert_eq!((env.from[0].email.as_str(), env.message_id.as_deref()), ("ann@example.org", Some("1@example.org")));
    }
}
