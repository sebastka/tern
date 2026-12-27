//! ManageSieve against the test server (`testenv/compose.yaml`), with
//! `TERN_TEST_SIEVE=127.0.0.1:34190`, and against a scripted server for what
//! the test server can't do.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine;
use tern_core::backend::{BackendError, BackendResult};
use tern_imap::sieve::{SieveClient, SieveScript, SieveSettings};
use tern_imap::{Credentials, Security, TokenSource};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

fn settings(security: Security, password: &str) -> Option<SieveSettings> {
    let addr = std::env::var("TERN_TEST_SIEVE").ok()?;
    let (host, port) = addr.rsplit_once(':')?;
    Some(SieveSettings {
        host: host.into(),
        port: port.parse().ok()?,
        security,
        username: format!("sieve-{}", std::process::id()),
        credentials: Credentials::Password(password.into()),
    })
}

#[tokio::test]
async fn scripts() {
    let Some(s) = settings(Security::Plaintext, "pass") else { return };
    let mut c = SieveClient::connect(&s).await.unwrap();
    assert!(c.extensions().iter().any(|e| e == "fileinto"));
    assert!(c.list().await.unwrap().is_empty());
    assert_eq!(c.get("main").await.unwrap(), None);

    let script = "require \"fileinto\";\r\n# Grüße {3}\r\nif header :contains \"subject\" \"[rust]\" {\r\n  fileinto \"Lists\";\r\n}\r\n";
    assert_eq!(c.check(script).await.unwrap(), "");
    let Err(BackendError::Refused(m)) = c.check("keep;\r\nnonsense;\r\n").await else { panic!("accepted") };
    assert!(m.contains("line 2"), "{m}");

    let name = r#"my "main" \ filter"#;
    c.put(name, script).await.unwrap();
    assert_eq!(c.get(name).await.unwrap().as_deref(), Some(script));
    assert!(matches!(c.put(name, "nonsense;").await, Err(BackendError::Refused(_))));
    assert_eq!(c.get(name).await.unwrap().as_deref(), Some(script), "a refused script changes nothing");

    c.set_active(Some(name)).await.unwrap();
    assert_eq!(c.list().await.unwrap(), [SieveScript { name: name.into(), active: true }]);
    assert!(matches!(c.delete(name).await, Err(BackendError::Refused(_))), "active");
    c.set_active(None).await.unwrap();
    c.put("empty", "").await.unwrap();
    assert_eq!(c.get("empty").await.unwrap().as_deref(), Some(""));
    c.delete("empty").await.unwrap();
    c.delete(name).await.unwrap();
    assert!(c.list().await.unwrap().is_empty());
    c.logout().await;
}

#[tokio::test]
async fn refuses_bad_logins_and_certificates() {
    let Some(s) = settings(Security::Plaintext, "wrong") else { return };
    assert!(matches!(SieveClient::connect(&s).await, Err(BackendError::Auth(_))));
    // The test server's certificate is self-signed.
    let s = settings(Security::StartTls, "pass").unwrap();
    let e = SieveClient::connect(&s).await.unwrap_err();
    assert!(matches!(&e, BackendError::Connection(m) if m.contains("certificate")), "{e}");
}

/// Answers `STARTTLS` with extra data, and accepts the token "good".
async fn serve(greeting: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut r = BufReader::new(r);
                w.write_all(greeting.as_bytes()).await.unwrap();
                let mut line = String::new();
                while r.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let answer = if line == "STARTTLS\r\n" {
                        "OK\r\n\"SASL\" \"PLAIN\"\r\nOK\r\n".to_owned()
                    } else {
                        let len =
                            line.strip_prefix("AUTHENTICATE \"XOAUTH2\" {").unwrap().trim_end().trim_end_matches("+}");
                        let mut data = vec![0; len.parse::<usize>().unwrap() + 2];
                        r.read_exact(&mut data).await.unwrap();
                        let data = base64::engine::general_purpose::STANDARD.decode(data.trim_ascii_end()).unwrap();
                        if data == b"user=me\x01auth=Bearer good\x01\x01" {
                            "OK\r\n".to_owned()
                        } else {
                            w.write_all(b"\"eyJzdGF0dXMiOiI0MDEifQ==\"\r\n").await.unwrap();
                            line.clear();
                            r.read_line(&mut line).await.unwrap();
                            assert_eq!(line, "\"\"\r\n");
                            "NO \"expired\"\r\n".to_owned()
                        }
                    };
                    w.write_all(answer.as_bytes()).await.unwrap();
                    line.clear();
                }
            });
        }
    });
    port
}

struct Tokens(&'static [&'static str], Mutex<Vec<Option<String>>>);

#[async_trait]
impl TokenSource for Tokens {
    async fn token(&self, rejected: Option<&str>) -> BackendResult<String> {
        let mut asked = self.1.lock().unwrap();
        asked.push(rejected.map(str::to_owned));
        Ok(self.0[asked.len() - 1].to_owned())
    }
}

fn scripted(port: u16, security: Security, credentials: Credentials) -> SieveSettings {
    SieveSettings { host: "127.0.0.1".into(), port, security, username: "me".into(), credentials }
}

#[tokio::test]
async fn oauth_renews_a_refused_token_once() {
    let port = serve("\"SASL\" \"PLAIN XOAUTH2\"\r\n\"SIEVE\" {8+}\r\nfileinto\r\nOK \"ready\"\r\n").await;
    let tokens = Arc::new(Tokens(&["old", "good"], Mutex::default()));
    let c =
        SieveClient::connect(&scripted(port, Security::Plaintext, Credentials::OAuth(tokens.clone()))).await.unwrap();
    assert_eq!(c.extensions(), ["fileinto"]);
    assert_eq!(*tokens.1.lock().unwrap(), [None, Some("old".to_owned())]);

    let tokens = Arc::new(Tokens(&["old", "older"], Mutex::default()));
    let r = SieveClient::connect(&scripted(port, Security::Plaintext, Credentials::OAuth(tokens))).await;
    assert!(matches!(r, Err(BackendError::Auth(m)) if m == "expired"));
}

#[tokio::test]
async fn no_password_without_a_matching_mechanism_or_clean_tls() {
    let port = serve("\"SASL\" \"\"\r\n\"STARTTLS\"\r\nOK\r\n").await;
    let password = || Credentials::Password("secret".into());
    let r = SieveClient::connect(&scripted(port, Security::Plaintext, password())).await;
    assert!(matches!(r, Err(BackendError::Auth(m)) if m.contains("PLAIN")));
    let r = SieveClient::connect(&scripted(port, Security::StartTls, password())).await;
    assert!(matches!(r, Err(BackendError::Protocol(m)) if m.contains("before TLS")));
}
