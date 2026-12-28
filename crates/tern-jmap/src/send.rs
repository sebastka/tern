//! Sending mail (RFC 8621 §7) and creating mailboxes, neither of which needs
//! the message table.

use serde_json::{Map, Value, json};
use tern_core::FolderRole;
use tern_core::backend::{BackendError, BackendResult};
use tracing::{info, warn};

use crate::client::{JmapClient, result_of, set_error};
use crate::mirror::Mailbox;
use crate::{ids, mailbox_get, mailboxes, text};

/// A message to send.
pub struct Outgoing<'a> {
    pub from: &'a str,
    pub recipients: &'a [String],
    pub raw: &'a [u8],
    /// Folder for the copy (created if missing). Default: the one with that role.
    pub sent_folder: Option<&'a str>,
    /// An earlier attempt may have worked, though its answer got lost.
    pub retry: bool,
}

impl JmapClient {
    /// Send a message and keep a copy on the server. [`BackendError::Refused`]
    /// is final. Returns the folder of the copy, if there is one.
    pub async fn submit(&self, m: Outgoing<'_>) -> BackendResult<Option<String>> {
        if !self.session().await?.can_submit {
            return Err(BackendError::Refused("this server doesn't send mail through JMAP; add [smtp]".into()));
        }
        let answers = self
            .call(vec![("Identity/get", json!({"ids": null, "properties": ["id", "email"]})), mailbox_get()])
            .await?;
        let identity = identity(answers.get(0)?, m.from)
            .ok_or_else(|| BackendError::Refused(format!("the server doesn't let you send as {}", m.from)))?;
        let folders = mailboxes(answers.get(1)?);
        let with_role = |role| folders.iter().find(|f: &&Mailbox| f.role == Some(role)).cloned();
        let sent = match m.sent_folder {
            Some(name) => Some(self.ensure_mailbox(name).await?),
            None => with_role(FolderRole::Sent),
        };
        let waiting = with_role(FolderRole::Drafts)
            .or_else(|| sent.clone())
            .or_else(|| with_role(FolderRole::Inbox))
            .ok_or_else(|| BackendError::Refused("the server has no folder for outgoing mail".into()))?;
        if m.retry && self.was_sent(m.raw, &waiting, sent.as_ref()).await? {
            info!("an earlier attempt had already sent this message");
            return Ok(sent.map(|s| s.name));
        }
        // It waits as a draft, so a copy never looks sent when it wasn't. Then
        // the server files or deletes it.
        let blob = self.upload(m.raw).await?;
        let import = json!({"emails": {"e": {
            "blobId": blob,
            "mailboxIds": {waiting.id.as_str(): true},
            "keywords": {"$draft": true, "$seen": true},
        }}});
        let recipients: Vec<Value> = m.recipients.iter().map(|r| json!({"email": r})).collect();
        let mut submission = json!({"create": {"s": {
            "identityId": identity,
            "emailId": "#e",
            "envelope": {"mailFrom": {"email": m.from}, "rcptTo": recipients},
        }}});
        match &sent {
            Some(sent) => {
                let mut patch = Map::new();
                patch.insert("keywords/$draft".into(), Value::Null);
                if sent.id != waiting.id {
                    patch.insert(format!("mailboxIds/{}", waiting.id), Value::Null);
                    patch.insert(format!("mailboxIds/{}", sent.id), true.into());
                }
                submission["onSuccessUpdateEmail"] = json!({"#s": patch});
            }
            None => submission["onSuccessDestroyEmail"] = json!(["#s"]),
        }
        let answers = self.call(vec![("Email/import", import), ("EmailSubmission/set", submission)]).await?;
        let imported = answers.get(0)?;
        if let Some(e) = imported["notCreated"].get("e") {
            return Err(set_error(e));
        }
        let email = text(&imported["created"]["e"], "id")?;
        let error = match answers.get(1) {
            Ok(a) if a["created"].get("s").is_some() => {
                let failed = |a: &Value| ["notUpdated", "notDestroyed"].iter().any(|k| a[k].get(&email).is_some());
                if answers.implied(1, "Email/set").is_some_and(failed) {
                    warn!("sent, but the server left the copy in {}", waiting.name);
                }
                return Ok(sent.map(|s| s.name));
            }
            Ok(a) => set_error(&a["notCreated"]["s"]),
            Err(e) => e.into(),
        };
        if let Err(e) = self.call(vec![("Email/set", json!({"destroy": [email]}))]).await {
            warn!("cannot remove the unsent message from {}: {e}", waiting.name);
        }
        Err(error)
    }

    /// Did an earlier attempt send this message? If not, what it left behind
    /// is removed.
    async fn was_sent(&self, raw: &[u8], waiting: &Mailbox, sent: Option<&Mailbox>) -> BackendResult<bool> {
        let Some(message_id) = tern_core::headers::parse_envelope(raw, None).message_id else { return Ok(false) };
        // Servers may ignore Message-IDs in searches without saying so
        // (Stalwart does): look at the newest messages instead.
        let mut calls = Vec::new();
        for mailbox in [Some(waiting), sent].into_iter().flatten() {
            let query = json!({
                "filter": {"inMailbox": mailbox.id},
                "sort": [{"property": "receivedAt", "isAscending": false}],
                "limit": 100,
            });
            let ids = result_of(calls.len(), "Email/query", "/ids");
            calls.push(("Email/query", query));
            calls.push(("Email/get", json!({"#ids": ids, "properties": ["id", "messageId", "keywords"]})));
        }
        let gets = (1..calls.len()).step_by(2);
        let answers = self.call(calls).await?;
        let mut copies: Vec<&Value> = Vec::new();
        for i in gets {
            let list = answers.get(i)?["list"].as_array().into_iter().flatten();
            copies.extend(list.filter(|e| ids(&e["messageId"]).contains(&message_id)));
        }
        if copies.is_empty() {
            return Ok(false);
        }
        if copies.iter().any(|e| e["keywords"].get("$draft").is_none()) {
            return Ok(true);
        }
        let left: Vec<&str> = copies.iter().filter_map(|e| e["id"].as_str()).collect();
        let answers = self.call(vec![("EmailSubmission/query", json!({"filter": {"emailIds": left}}))]).await?;
        if answers.get(0).is_ok_and(|a| !ids(&a["ids"]).is_empty()) {
            return Ok(true);
        }
        self.call(vec![("Email/set", json!({"destroy": left}))]).await?;
        Ok(false)
    }

    /// The mailbox with this complete name, created with its parents if missing.
    pub(crate) async fn ensure_mailbox(&self, name: &str) -> BackendResult<Mailbox> {
        let mut known = self.mailboxes().await?;
        let mut parent: Option<Mailbox> = None;
        for (end, _) in name.match_indices('/').chain([(name.len(), "")]) {
            let path = &name[..end];
            if let Some(m) = known.iter().find(|m| m.name == path) {
                parent = Some(m.clone());
                continue;
            }
            let level = path.rsplit('/').next().unwrap_or(path);
            let new = json!({"name": level, "parentId": parent.map(|p| p.id), "isSubscribed": true});
            let answers = self.call(vec![("Mailbox/set", json!({"create": {"m": new}}))]).await?;
            let refused = answers.get(0)?["notCreated"].get("m").cloned();
            known = self.mailboxes().await?;
            // Someone else may have been faster.
            parent = match (known.iter().find(|m| m.name == path), refused) {
                (Some(m), _) => Some(m.clone()),
                (None, Some(e)) => return Err(set_error(&e)),
                (None, None) => return Err(BackendError::Protocol(format!("{path} is missing after its creation"))),
            };
        }
        parent.ok_or_else(|| BackendError::Refused("the folder has no name".into()))
    }

    async fn mailboxes(&self) -> BackendResult<Vec<Mailbox>> {
        Ok(mailboxes(self.call(vec![mailbox_get()]).await?.get(0)?))
    }
}

/// The identity to send as `from` with: its own, or one for the whole domain.
fn identity(answer: &Value, from: &str) -> Option<String> {
    let find = |wanted: &str| {
        answer["list"]
            .as_array()?
            .iter()
            .find(|i| i["email"].as_str().is_some_and(|e| e.eq_ignore_ascii_case(wanted)))?["id"]
            .as_str()
            .map(str::to_owned)
    };
    find(from).or_else(|| find(&format!("*@{}", from.rsplit_once('@')?.1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identities() {
        let list = json!({"list": [
            {"id": "1", "email": "*@example.org"}, {"id": "2", "email": "Me@example.org"}, {"id": "3", "email": "x@y"},
        ]});
        assert_eq!(identity(&list, "me@example.org").as_deref(), Some("2"));
        assert_eq!(identity(&list, "other@example.org").as_deref(), Some("1"));
        assert_eq!(identity(&list, "me@example.com"), None);
    }
}
