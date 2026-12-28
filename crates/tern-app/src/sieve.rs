//! Filters on the mail server (Sieve scripts through ManageSieve). Every
//! action uses a connection of its own: they are rare, and a script may stay
//! open in the editor for hours.

use std::sync::{Arc, LazyLock};

use regex::Regex;
use tern_config::SieveConfig;
use tern_core::backend::{BackendError, BackendResult};
use tern_imap::Credentials;
use tern_imap::sieve::{SieveClient, SieveSettings};

use crate::account::{AccountRt, security};
use crate::oauth::Source;
use crate::types::{SieveAction, SieveOutcome, SieveReply, SieveScript};

pub async fn run(acc: &AccountRt, action: SieveAction) -> SieveReply {
    let mut reply = SieveReply::default();
    if let Err(e) = perform(acc, action, &mut reply).await {
        if matches!(e, BackendError::Auth(_)) {
            acc.forget_passwords().await;
        }
        (reply.outcome, reply.message) = match e {
            BackendError::Refused(m) => (SieveOutcome::Refused, m),
            BackendError::Connection(m) | BackendError::Protocol(m) => (SieveOutcome::Failed, m),
            e => (SieveOutcome::Failed, e.to_string()),
        };
        reply.line = error_line(&reply.message);
    }
    reply
}

async fn settings(acc: &AccountRt, c: &SieveConfig) -> BackendResult<SieveSettings> {
    let account = &acc.config.config;
    let password = match (&account.imap, &account.jmap) {
        (Some(i), _) => i.password.as_ref(),
        (None, j) => j.as_ref().and_then(|j| j.password.as_ref()),
    };
    let credentials = match (c.password.as_ref().or(password), &acc.oauth) {
        (Some(source), _) => {
            Credentials::Password(acc.password(source).await.map_err(|e| BackendError::Auth(format!("password: {e}")))?)
        }
        (None, Some(oauth)) => Credentials::OAuth(Arc::new(Source(oauth.clone()))),
        (None, None) => return Err(BackendError::Auth("no password configured".into())),
    };
    Ok(SieveSettings {
        host: c.host.clone().or(account.imap.as_ref().map(|i| i.host.clone())).unwrap_or_default(),
        port: c.effective_port(),
        security: security(c.effective_tls()).0,
        username: c.username.clone().unwrap_or_else(|| account.login_name().to_owned()),
        credentials,
    })
}

async fn perform(acc: &AccountRt, action: SieveAction, reply: &mut SieveReply) -> BackendResult<()> {
    let Some(config) = &acc.config.config.sieve else {
        return Err(BackendError::Protocol("this account has no [sieve] in its configuration".into()));
    };
    let mut c = SieveClient::connect(&settings(acc, config).await?).await.map_err(|e| match e {
        // Not about a script.
        BackendError::Refused(m) => BackendError::Protocol(m),
        e => e,
    })?;
    reply.extensions = c.extensions();
    let result = act(&mut c, action, reply).await;
    // Also after an error: a refused script changes nothing, and the list is
    // what the server has now.
    if !matches!(result, Err(BackendError::Connection(_))) {
        reply.scripts = c.list().await?.into_iter().map(|s| SieveScript { name: s.name, active: s.active }).collect();
    }
    c.logout().await;
    result
}

async fn act(c: &mut SieveClient, action: SieveAction, reply: &mut SieveReply) -> BackendResult<()> {
    match action {
        SieveAction::List => {}
        SieveAction::Open { name } => match c.get(&name).await? {
            Some(text) => reply.script = from_wire(&text),
            None => return Err(BackendError::Refused(format!("there is no script {name:?} any more"))),
        },
        SieveAction::Check { script } => reply.message = c.check(&to_wire(&script)).await?,
        SieveAction::Save { name, script, original, overwrite } => {
            // The protocol can't detect that another client changed it.
            if !overwrite {
                let current = c.get(&name).await?.map(|t| from_wire(&t));
                // The same text: an earlier attempt whose answer got lost.
                if current != original && current.as_deref() != Some(from_wire(&script).as_str()) {
                    reply.outcome = SieveOutcome::Conflict;
                    return Ok(());
                }
            }
            reply.message = c.put(&name, &to_wire(&script)).await?;
        }
        SieveAction::Activate { name } => c.set_active(name.as_deref()).await?,
        SieveAction::Delete { name } => c.delete(&name).await?,
    }
    Ok(())
}

fn from_wire(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn to_wire(text: &str) -> String {
    from_wire(text).replace('\n', "\r\n")
}

/// Servers write "line 3: error: …", each a bit differently. 0: none.
fn error_line(message: &str) -> u32 {
    static LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bline:?\s+(\d+)").expect("valid"));
    LINE.captures(message).and_then(|c| c[1].parse().ok()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        assert_eq!(to_wire("a\nb\r\nc"), "a\r\nb\r\nc");
        assert_eq!(error_line("main script: line 12: error: unknown command"), 12);
        assert_eq!(error_line("Line: 3 is wrong"), 3);
        assert_eq!(error_line("quota exceeded; try 5 lines"), 0);
    }
}
