//! What the test server can't do: XOAUTH2, and servers that refuse what they
//! announced. A scripted server answers instead.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine;
use tern_core::backend::{BackendError, BackendResult, MailBackend};
use tern_imap::{Credentials, ImapBackend, ImapSettings, Security, TokenSource};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// Accepts the token "good"; returns its port and the commands it got.
async fn serve(caps: &'static str) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let commands = log.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let commands = commands.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut lines = BufReader::new(r).lines();
                w.write_all(b"* OK ready\r\n").await.unwrap();
                while let Ok(Some(line)) = lines.next_line().await {
                    let (tag, cmd) = line.split_once(' ').unwrap();
                    commands.lock().unwrap().push(cmd.to_owned());
                    let answer = if cmd == "AUTHENTICATE XOAUTH2" {
                        w.write_all(b"+ \r\n").await.unwrap();
                        let line = lines.next_line().await.unwrap().unwrap();
                        let line = base64::engine::general_purpose::STANDARD.decode(line).unwrap();
                        if line == b"user=me@example.org\x01auth=Bearer good\x01\x01" {
                            format!("{tag} OK done\r\n")
                        } else {
                            // Google: details first, then an empty answer.
                            w.write_all(b"+ eyJzdGF0dXMiOiI0MDAifQ==\r\n").await.unwrap();
                            assert_eq!(lines.next_line().await.unwrap().unwrap(), "");
                            format!("{tag} NO Invalid credentials\r\n")
                        }
                    } else if cmd == "CAPABILITY" {
                        format!("* CAPABILITY IMAP4rev1 {caps}\r\n{tag} OK done\r\n")
                    } else if cmd.starts_with("LIST") && !cmd.contains("RETURN") {
                        format!("* LIST (\\Noselect) \"/\" x\r\n* LIST () \"/\" inbox\r\n{tag} OK done\r\n")
                    } else {
                        format!("{tag} BAD unknown command\r\n")
                    };
                    if w.write_all(answer.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (port, log)
}

/// Gives out these tokens in turn, and notes which were refused.
#[derive(Default)]
struct Tokens {
    next: Mutex<Vec<&'static str>>,
    rejected: Mutex<Vec<String>>,
}

#[async_trait]
impl TokenSource for Tokens {
    async fn token(&self, rejected: Option<&str>) -> BackendResult<String> {
        self.rejected.lock().unwrap().extend(rejected.map(str::to_owned));
        self.next.lock().unwrap().pop().map(str::to_owned).ok_or(BackendError::Auth("not signed in".into()))
    }
}

fn backend(port: u16, tokens: &Arc<Tokens>) -> ImapBackend {
    ImapBackend::new(ImapSettings {
        host: "127.0.0.1".into(),
        port,
        security: Security::Plaintext,
        username: "me@example.org".into(),
        credentials: Credentials::OAuth(tokens.clone()),
        compress: true,
    })
}

#[tokio::test]
async fn refused_token_is_renewed_once() {
    let (port, _) = serve("").await;
    let tokens = Arc::new(Tokens { next: Mutex::new(vec!["good", "old"]), ..Default::default() });
    backend(port, &tokens).connect().await.unwrap();
    assert_eq!(*tokens.rejected.lock().unwrap(), ["old"]);

    let tokens = Arc::new(Tokens { next: Mutex::new(vec!["good", "older", "old"]), ..Default::default() });
    let e = backend(port, &tokens).connect().await.unwrap_err();
    assert!(matches!(&e, BackendError::Auth(m) if m.contains("Invalid credentials")), "{e:?}");
    let e = backend(port, &Arc::default()).connect().await.unwrap_err();
    assert!(matches!(&e, BackendError::Auth(m) if m == "not signed in"), "{e:?}");
}

#[tokio::test]
async fn refused_extensions_are_not_used_again() {
    let (port, log) = serve("COMPRESS=DEFLATE LIST-STATUS").await;
    let tokens = Arc::new(Tokens { next: Mutex::new(vec!["good"; 9]), ..Default::default() });
    let mut b = backend(port, &tokens);
    for _ in 0..2 {
        let folders = b.list_folders().await.unwrap();
        assert_eq!(folders.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["INBOX", "x"]);
        assert!(!folders[1].selectable && folders[0].status.is_none());
    }
    let log = log.lock().unwrap();
    let count = |s: &str| log.iter().filter(|c| c.contains(s)).count();
    assert_eq!((count("COMPRESS"), count("RETURN"), count("LIST")), (1, 1, 3), "{log:?}");
}
