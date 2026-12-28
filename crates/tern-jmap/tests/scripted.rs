//! Against a scripted server: what the real one can't be made to do.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tern_core::backend::{BackendError, BackendResult, MailBackend, TokenSource};
use tern_jmap::{JmapBackend, JmapClient, JmapSettings, Login};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Answers one request per connection; returns the port and the request heads.
async fn server(answers: Vec<(&'static str, String)>) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        for (head, body) in answers {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                assert!(s.read_buf(&mut request).await.unwrap() > 0);
            }
            log.lock().unwrap().push(String::from_utf8_lossy(&request).to_lowercase());
            let head = head.replace('\n', "\r\n");
            let answer =
                format!("HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            s.write_all(answer.as_bytes()).await.unwrap();
            s.shutdown().await.unwrap();
        }
    });
    (port, seen)
}

struct Tokens;

#[async_trait]
impl TokenSource for Tokens {
    async fn token(&self, rejected: Option<&str>) -> BackendResult<String> {
        Ok(if rejected == Some("old") { "new" } else { "old" }.into())
    }
}

async fn list(port: u16, login: Login) -> BackendError {
    let t = tempfile::tempdir().unwrap();
    let settings = JmapSettings { url: format!("http://127.0.0.1:{port}"), login, tls: tern_imap::tls_config() };
    let mut b = JmapBackend::new(JmapClient::new(settings).unwrap(), &t.path().join("t.sqlite")).unwrap();
    b.list_folders().await.unwrap_err()
}

#[tokio::test]
async fn a_revoked_token_is_renewed_once() {
    let refused = || ("401 Unauthorized", String::new());
    let (port, seen) = server(vec![refused(), ("200 OK", "{}".into())]).await;
    let e = list(port, Login::OAuth(Arc::new(Tokens))).await;
    assert!(!matches!(e, BackendError::Auth(_)), "{e}");
    let bearer: Vec<bool> =
        seen.lock().unwrap().iter().zip(["old", "new"]).map(|(r, t)| r.contains(&format!("bearer {t}\r"))).collect();
    assert_eq!(bearer, [true, true]);

    let (port, seen) = server(vec![refused(), refused(), refused()]).await;
    let e = list(port, Login::OAuth(Arc::new(Tokens))).await;
    assert!(matches!(e, BackendError::Auth(_)), "{e}");
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn the_login_only_follows_safe_redirects() {
    let (port, seen) = server(vec![("302 Found\nLocation: http://mail.example.org/jmap", String::new())]).await;
    let e = list(port, Login::Token("secret".into())).await;
    assert!(e.to_string().contains("without encryption"), "{e}");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn temporary_and_final_errors() {
    for (head, body, transient) in [
        ("503 Service Unavailable", "", true),
        ("429 Too Many Requests", "", true),
        ("404 Not Found", "", false),
        ("200 OK", "<html>", false),
        ("200 OK", r#"{"accounts": {}, "primaryAccounts": {}}"#, false),
    ] {
        let (port, _) = server(vec![(head, body.to_owned())]).await;
        let e = list(port, Login::Token("t".into())).await;
        assert_eq!(e.is_transient(), transient, "{head}: {e}");
    }
}
