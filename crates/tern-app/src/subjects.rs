//! Real subjects of encrypted messages for the message list, without opening
//! them: decrypted in the background, one after the other, and kept in memory
//! only (§11).
//!
//! The key may need a passphrase or a smartcard. It is asked for once: if that
//! fails, nothing more is tried until the user opens an encrypted message.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tern_smtp::mime::HIDDEN_SUBJECT;
use tracing::{debug, info, warn};

use crate::types::CryptoMethod;
use crate::{Inner, lock, render};

/// What mail programs write instead of a protected subject.
const PLACEHOLDERS: [&str; 4] = [HIDDEN_SUBJECT, "...", "Encrypted Message", "[Encrypted Message]"];

#[derive(Default)]
pub struct Work {
    running: bool,
    /// More messages arrived while running.
    again: bool,
    /// Keys that couldn't be used: ask no more.
    refused: HashSet<CryptoMethod>,
    /// Blobs without a protected subject, or for a key that isn't here.
    done: HashSet<String>,
}

impl Work {
    /// The profile was closed.
    pub fn forget(&mut self) {
        self.refused.clear();
        self.done.clear();
    }
}

impl Inner {
    fn wants_subjects(&self) -> bool {
        self.global_config().ui.message_list.decrypt_subjects
    }

    /// Learn the subjects of messages that have a placeholder.
    pub(crate) fn learn_subjects(self: &Arc<Self>) {
        if !self.wants_subjects() {
            return;
        }
        {
            let mut work = lock(&self.subject_work);
            if work.running {
                work.again = true;
                return;
            }
            work.running = true;
        }
        let inner = self.clone();
        self.rt.spawn(async move {
            loop {
                inner.learn_all_subjects().await;
                let mut work = lock(&inner.subject_work);
                if !std::mem::take(&mut work.again) {
                    work.running = false;
                    return;
                }
            }
        });
    }

    /// The user's key worked: go on if it was refused before.
    pub(crate) fn key_works(self: &Arc<Self>, method: Option<CryptoMethod>) {
        if method.is_some_and(|m| lock(&self.subject_work).refused.remove(&m)) {
            self.learn_subjects();
        }
    }

    async fn learn_all_subjects(&self) {
        for acc in self.accounts() {
            let (a, placeholders) = (acc.clone(), PLACEHOLDERS);
            let found = tokio::task::spawn_blocking(move || a.store.encrypted_with_subject(&placeholders)).await;
            let found = match found {
                Ok(Ok(found)) => found,
                Ok(Err(e)) => {
                    warn!(account = %acc.id, "encrypted messages: {e}");
                    continue;
                }
                Err(_) => continue,
            };
            let mut learnt = 0;
            for blob in found {
                if acc.stopped.load(Ordering::Relaxed) || !self.wants_subjects() {
                    break;
                }
                if lock(&self.subject_work).done.contains(&blob) || lock(&self.subjects).contains_key(&blob) {
                    continue;
                }
                // A missing file is downloaded again when the message is opened.
                let Ok(raw) = acc.blobs.get(&blob) else { continue };
                let Some(method) = render::encryption(&raw) else {
                    lock(&self.subject_work).done.insert(blob);
                    continue;
                };
                if lock(&self.subject_work).refused.contains(&method) {
                    continue;
                }
                let subject = render::hidden_subject(&raw, &self.crypto()).await;
                // The profile was closed meanwhile.
                if acc.stopped.load(Ordering::Relaxed) {
                    break;
                }
                match subject {
                    Ok(Some(subject)) => {
                        lock(&self.subjects).insert(blob, subject);
                        self.hub.rows_dirty(&acc.id);
                        learnt += 1;
                    }
                    Ok(None) => {
                        lock(&self.subject_work).done.insert(blob);
                    }
                    Err(render::KeyRefused) => {
                        info!(account = %acc.id, "subjects stay hidden: the key can't be used now");
                        lock(&self.subject_work).refused.insert(method);
                    }
                }
            }
            if learnt > 0 {
                debug!(account = %acc.id, learnt, "subjects decrypted");
            }
        }
    }
}
