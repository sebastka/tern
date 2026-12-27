//! ManageSieve (RFC 5804): the filter scripts a mail server runs on incoming
//! mail. It shares the transport and the credentials with IMAP.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tern_core::backend::{BackendError, BackendResult};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tracing::debug;

use crate::conn::{self, Conn};
use crate::{Credentials, Security};

/// Checking a script or connecting takes a moment, never minutes.
const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LINE: u64 = 64 * 1024;
const MAX_LITERAL: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub struct SieveSettings {
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub username: String,
    pub credentials: Credentials,
}

impl fmt::Debug for SieveSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SieveSettings").field("host", &self.host).field("port", &self.port).finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SieveScript {
    pub name: String,
    /// The one the server runs; at most one is.
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Atom(String),
    Text(Vec<u8>),
    Open,
    Close,
}

type Line = Vec<Token>;

/// The final line of a response.
#[derive(Debug, Default)]
struct Status {
    /// `NONEXISTENT`, `QUOTA/MAXSIZE`..., upper case; may be empty.
    code: String,
    text: String,
}

#[derive(Debug)]
pub struct SieveClient {
    io: BufReader<Conn>,
    /// Upper-case names.
    caps: HashMap<String, String>,
}

impl SieveClient {
    /// Connect and log in.
    pub async fn connect(s: &SieveSettings) -> BackendResult<Self> {
        let source = match &s.credentials {
            Credentials::Password(password) => {
                return Self::dial(s).await?.login("PLAIN", &format!("\0{}\0{password}", s.username)).await;
            }
            Credentials::OAuth(source) => source,
        };
        let mut rejected: Option<String> = None;
        loop {
            let token = source.token(rejected.as_deref()).await?;
            let response = format!("user={}\x01auth=Bearer {token}\x01\x01", s.username);
            match Self::dial(s).await?.login("XOAUTH2", &response).await {
                // Tokens can be revoked before they expire: once more with a
                // new one.
                Err(BackendError::Auth(m)) if rejected.is_none() => {
                    debug!("access token refused: {m}");
                    rejected = Some(token);
                }
                r => return r,
            }
        }
    }

    async fn dial(s: &SieveSettings) -> BackendResult<Self> {
        let failed = |e: io::Error| BackendError::Connection(format!("{}:{}: {e}", s.host, s.port));
        let tcp = timed(conn::tcp(&s.host, s.port)).await.map_err(failed)?;
        let io = match s.security {
            Security::Implicit => timed(conn::tls_wrap(&s.host, tcp)).await.map_err(failed)?,
            Security::StartTls | Security::Plaintext => Conn::Plain(tcp),
        };
        let mut c = Self { io: BufReader::new(io), caps: HashMap::new() };
        c.read_capabilities().await?;
        if s.security == Security::StartTls {
            c.run(b"STARTTLS\r\n").await?;
            // Anything sent along in clear could come from an attacker.
            if !c.io.buffer().is_empty() {
                return Err(BackendError::Protocol("unexpected data before TLS".into()));
            }
            let Conn::Plain(tcp) = c.io.into_inner() else { unreachable!("STARTTLS on a plain connection") };
            let tls = timed(conn::tls_wrap(&s.host, tcp)).await.map_err(failed)?;
            c = Self { io: BufReader::new(tls), caps: HashMap::new() };
            // Sent again without being asked.
            c.read_capabilities().await?;
        }
        Ok(c)
    }

    async fn read_capabilities(&mut self) -> BackendResult<()> {
        let (lines, _) = self.response().await?;
        self.caps = lines
            .into_iter()
            .filter_map(|l| {
                let mut texts = l.into_iter().filter_map(|t| match t {
                    Token::Text(s) => Some(String::from_utf8_lossy(&s).into_owned()),
                    _ => None,
                });
                Some((texts.next()?.to_ascii_uppercase(), texts.next().unwrap_or_default()))
            })
            .collect();
        Ok(())
    }

    async fn login(mut self, mechanism: &str, response: &str) -> BackendResult<Self> {
        let offered = self.caps.get("SASL").map(String::as_str).unwrap_or_default();
        if !offered.split_whitespace().any(|m| m.eq_ignore_ascii_case(mechanism)) {
            return Err(BackendError::Auth(format!(
                "the ManageSieve server doesn't offer {mechanism} (only: {offered})"
            )));
        }
        // A literal: quoted strings end at 1024 bytes, tokens can be longer.
        let response = STANDARD.encode(response);
        self.send(format!("AUTHENTICATE \"{mechanism}\" {{{}+}}\r\n{response}\r\n", response.len()).as_bytes()).await?;
        loop {
            let line = timed_read(self.line()).await?;
            if let Some(result) = status(&line) {
                return match result {
                    Ok(_) => Ok(self),
                    Err(BackendError::Refused(m)) => Err(BackendError::Auth(m)),
                    Err(e) => Err(e),
                };
            }
            // XOAUTH2 describes an error and wants an empty answer.
            self.send(b"\"\"\r\n").await?;
        }
    }

    /// Sieve extensions the server knows (`fileinto`, `vacation`...).
    pub fn extensions(&self) -> Vec<String> {
        self.caps.get("SIEVE").map(|s| s.split_whitespace().map(str::to_owned).collect()).unwrap_or_default()
    }

    pub async fn list(&mut self) -> BackendResult<Vec<SieveScript>> {
        let (lines, _) = self.run(b"LISTSCRIPTS\r\n").await?;
        let mut out = Vec::new();
        for l in lines {
            let Some(Token::Text(name)) = l.first() else {
                return Err(BackendError::Protocol("unexpected answer to LISTSCRIPTS".into()));
            };
            let name = String::from_utf8(name.clone())
                .map_err(|_| BackendError::Protocol("a script name isn't UTF-8".into()))?;
            let active = matches!(l.get(1), Some(Token::Atom(a)) if a.eq_ignore_ascii_case("ACTIVE"));
            out.push(SieveScript { name, active });
        }
        Ok(out)
    }

    /// The text of a script; `None` if there is no such script.
    pub async fn get(&mut self, name: &str) -> BackendResult<Option<String>> {
        self.send(format!("GETSCRIPT {}\r\n", quote(name)?).as_bytes()).await?;
        let mut lines = Vec::new();
        let result = loop {
            let line = timed_read(self.line()).await?;
            match status(&line) {
                Some(r) => break r,
                None => lines.push(line),
            }
        };
        match result {
            Ok(_) => {}
            // Not every server gives a reason in a machine-readable way.
            Err(BackendError::Refused(m)) => {
                return if self.list().await?.iter().any(|s| s.name == name) {
                    Err(BackendError::Refused(m))
                } else {
                    Ok(None)
                };
            }
            Err(e) => return Err(e),
        }
        match lines.into_iter().next().and_then(|l| l.into_iter().next()) {
            // Saving it again would damage it.
            Some(Token::Text(t)) => String::from_utf8(t)
                .map(Some)
                .map_err(|_| BackendError::Protocol("the script isn't UTF-8 text, so it can't be edited here".into())),
            _ => Err(BackendError::Protocol("unexpected answer to GETSCRIPT".into())),
        }
    }

    /// Have the server check a script without storing it. Returns warnings
    /// (usually none); errors are [`BackendError::Refused`].
    pub async fn check(&mut self, script: &str) -> BackendResult<String> {
        if !self.caps.contains_key("VERSION") {
            return Err(BackendError::Protocol("this server can only check scripts when they are saved".into()));
        }
        self.run_with_script("CHECKSCRIPT ", script).await
    }

    /// Store a script, replacing one of the same name. The server refuses
    /// scripts with errors. Returns warnings.
    pub async fn put(&mut self, name: &str, script: &str) -> BackendResult<String> {
        self.run_with_script(&format!("PUTSCRIPT {} ", quote(name)?), script).await
    }

    /// Run this script from now on instead of the active one; `None` runs
    /// none.
    pub async fn set_active(&mut self, name: Option<&str>) -> BackendResult<()> {
        self.run(format!("SETACTIVE {}\r\n", quote(name.unwrap_or_default())?).as_bytes()).await.map(|_| ())
    }

    /// Servers refuse to delete the active script.
    pub async fn delete(&mut self, name: &str) -> BackendResult<()> {
        self.run(format!("DELETESCRIPT {}\r\n", quote(name)?).as_bytes()).await.map(|_| ())
    }

    pub async fn logout(mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.run(b"LOGOUT\r\n")).await;
    }

    async fn run_with_script(&mut self, command: &str, script: &str) -> BackendResult<String> {
        let mut out = format!("{command}{{{}+}}\r\n", script.len()).into_bytes();
        out.extend_from_slice(script.as_bytes());
        out.extend_from_slice(b"\r\n");
        let (_, status) = self.run(&out).await?;
        Ok(if status.code == "WARNINGS" { status.text } else { String::new() })
    }

    async fn run(&mut self, command: &[u8]) -> BackendResult<(Vec<Line>, Status)> {
        self.send(command).await?;
        self.response().await
    }

    async fn send(&mut self, data: &[u8]) -> BackendResult<()> {
        timed(async {
            self.io.write_all(data).await?;
            self.io.flush().await
        })
        .await
        .map_err(lost)
    }

    /// Lines up to the final OK. NO becomes [`BackendError::Refused`].
    async fn response(&mut self) -> BackendResult<(Vec<Line>, Status)> {
        let mut lines = Vec::new();
        loop {
            let line = timed_read(self.line()).await?;
            match status(&line) {
                Some(r) => return r.map(|s| (lines, s)),
                None => lines.push(line),
            }
        }
    }

    /// One line, with the literals in it.
    async fn line(&mut self) -> BackendResult<Line> {
        let mut tokens = Vec::new();
        loop {
            let mut buf = Vec::new();
            (&mut self.io).take(MAX_LINE).read_until(b'\n', &mut buf).await.map_err(lost)?;
            if !buf.ends_with(b"\n") {
                return Err(if buf.len() as u64 == MAX_LINE {
                    BackendError::Protocol("line too long".into())
                } else {
                    BackendError::Connection("connection lost".into())
                });
            }
            let Some(len) = tokenize(buf.trim_ascii_end(), &mut tokens)? else { return Ok(tokens) };
            if len > MAX_LITERAL {
                return Err(BackendError::Protocol("script too large".into()));
            }
            let mut text = vec![0; len];
            self.io.read_exact(&mut text).await.map_err(lost)?;
            tokens.push(Token::Text(text));
        }
    }
}

/// Split a line into tokens. Returns the length of the literal that follows
/// it, if it announces one.
fn tokenize(line: &[u8], out: &mut Line) -> BackendResult<Option<usize>> {
    let bad = || BackendError::Protocol(format!("can't read {:?}", String::from_utf8_lossy(line)));
    let mut i = 0;
    while i < line.len() {
        match line[i] {
            b' ' | b'\t' => i += 1,
            b'(' => {
                out.push(Token::Open);
                i += 1;
            }
            b')' => {
                out.push(Token::Close);
                i += 1;
            }
            b'"' => {
                let mut text = Vec::new();
                i += 1;
                loop {
                    match *line.get(i).ok_or_else(bad)? {
                        b'"' => break,
                        b'\\' => {
                            i += 1;
                            text.push(*line.get(i).ok_or_else(bad)?);
                        }
                        c => text.push(c),
                    }
                    i += 1;
                }
                i += 1;
                out.push(Token::Text(text));
            }
            b'{' => {
                let digits = line[i + 1..].strip_suffix(b"}").ok_or_else(bad)?;
                let digits = digits.strip_suffix(b"+").unwrap_or(digits);
                return std::str::from_utf8(digits).ok().and_then(|d| d.parse().ok()).map(Some).ok_or_else(bad);
            }
            _ => {
                let end = line[i..].iter().position(|c| b" \t()\"{".contains(c)).map_or(line.len(), |n| i + n);
                out.push(Token::Atom(String::from_utf8_lossy(&line[i..end]).into_owned()));
                i = end;
            }
        }
    }
    Ok(None)
}

/// The result, if this is the final line of a response.
fn status(line: &[Token]) -> Option<BackendResult<Status>> {
    let Token::Atom(kind) = line.first()? else { return None };
    let kind = kind.to_ascii_uppercase();
    if !matches!(kind.as_str(), "OK" | "NO" | "BYE") {
        return None;
    }
    let code = match line.get(1..3) {
        Some([Token::Open, Token::Atom(code)]) => code.to_ascii_uppercase(),
        _ => String::new(),
    };
    let text = match line.last() {
        Some(Token::Text(t)) => String::from_utf8_lossy(t).trim().replace("\r\n", "\n"),
        _ => String::new(),
    };
    let reason = || if text.is_empty() { code.clone() } else { text.clone() };
    Some(match kind.as_str() {
        "OK" => Ok(Status { code, text }),
        "NO" => Err(BackendError::Refused(reason())),
        _ => Err(BackendError::Connection(format!("the server closed the connection: {}", reason()))),
    })
}

fn quote(name: &str) -> BackendResult<String> {
    if name.contains(char::is_control) {
        return Err(BackendError::Protocol("a script name can't contain control characters".into()));
    }
    Ok(format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\"")))
}

fn lost(e: io::Error) -> BackendError {
    BackendError::Connection(e.to_string())
}

async fn timed<T>(f: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    tokio::time::timeout(TIMEOUT, f)
        .await
        .unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "server did not answer")))
}

async fn timed_read<T>(f: impl Future<Output = BackendResult<T>>) -> BackendResult<T> {
    tokio::time::timeout(TIMEOUT, f)
        .await
        .unwrap_or_else(|_| Err(BackendError::Connection("server did not answer".into())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(line: &str) -> Line {
        let mut out = Vec::new();
        assert_eq!(tokenize(line.as_bytes(), &mut out).unwrap(), None);
        out
    }

    #[test]
    fn lines() {
        let text = |s: &str| Token::Text(s.into());
        assert_eq!(tokens(r#""a \"b\" \\" ACTIVE"#), [text(r#"a "b" \"#), Token::Atom("ACTIVE".into())]);
        let mut out = Vec::new();
        assert_eq!(tokenize(b"NO (QUOTA/MAXSIZE) {12}", &mut out).unwrap(), Some(12));
        assert_eq!(out.len(), 4);
        assert_eq!(tokenize(b"{7+}", &mut out).unwrap(), Some(7));
        for bad in ["\"open", "\"end\\", "{x}", "{5} more", "{"] {
            assert!(tokenize(bad.as_bytes(), &mut Vec::new()).is_err(), "{bad}");
        }
    }

    #[test]
    fn results() {
        assert!(status(&tokens(r#""OK" "a script named OK""#)).is_none());
        assert_eq!(status(&tokens(r#"ok (WARNINGS) "line 1: hm""#)).unwrap().unwrap().code, "WARNINGS");
        assert!(status(&tokens("OK")).unwrap().unwrap().text.is_empty());
        assert!(
            matches!(status(&tokens("NO (NONEXISTENT)")), Some(Err(BackendError::Refused(m))) if m == "NONEXISTENT")
        );
        assert!(matches!(status(&tokens(r#"BYE "bye""#)), Some(Err(BackendError::Connection(_)))));
    }

    #[test]
    fn names() {
        assert_eq!(quote(r#"a"b\c"#).unwrap(), r#""a\"b\\c""#);
        assert!(quote("a\r\nLOGOUT").is_err());
    }
}
