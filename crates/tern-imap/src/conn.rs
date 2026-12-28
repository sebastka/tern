//! Transport: TCP with implicit TLS, STARTTLS, or (loopback only) plaintext.
//! TLS is rustls with the system certificate store (ARCHITECTURE.md §4).

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use async_imap::DeflateStream;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

#[derive(Debug)]
enum Stream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
    /// Any of the above after COMPRESS=DEFLATE (RFC 4978).
    Deflate(Box<DeflateStream<Conn>>),
}

/// How much was transferred, to tell slow from dead.
#[derive(Debug, Clone, Default)]
pub struct Progress(Arc<AtomicU64>);

impl Progress {
    fn add(&self, n: usize) {
        self.0.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// Run `fut` as long as data flows in either direction; `None` if there
    /// was silence for (at least) `limit`.
    pub async fn watch<T>(&self, limit: Duration, fut: impl Future<Output = T>) -> Option<T> {
        let mut fut = std::pin::pin!(fut);
        loop {
            let before = self.0.load(Ordering::Relaxed);
            match tokio::time::timeout(limit, &mut fut).await {
                Ok(r) => return Some(r),
                Err(_) if self.0.load(Ordering::Relaxed) == before => return None,
                Err(_) => {}
            }
        }
    }
}

/// Refuses what would overflow the stack of the recursive IMAP parser. Tern
/// never asks for anything nested deeply, but a server (or, before STARTTLS,
/// anybody on the network) can send it anyway.
#[derive(Debug, Default)]
struct Nesting {
    /// Opening parentheses in the current response.
    open: usize,
    /// The beginning of the current response.
    head: Vec<u8>,
    /// A literal's length, while in its `{123}`.
    digits: Option<u64>,
    /// `{123}` was just read.
    announced: Option<u64>,
    /// Bytes of a literal still to come.
    literal: u64,
}

impl Nesting {
    const MAX: usize = 200;

    fn check(&mut self, mut data: &[u8]) -> io::Result<()> {
        while let Some((&b, rest)) = data.split_first() {
            if self.literal > 0 {
                let n = usize::try_from(self.literal).unwrap_or(usize::MAX).min(data.len());
                self.literal -= n as u64;
                data = &data[n..];
                continue;
            }
            data = rest;
            if self.head.len() < 32 {
                self.head.push(b);
            }
            match b {
                b'(' => {
                    self.open += 1;
                    if self.open > Self::MAX {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "too many parentheses in an answer"));
                    }
                }
                b'\r' => continue,
                // Only here are literals certain: elsewhere, the same text
                // may just end a line.
                b'\n' => match self.announced.take().filter(|_| self.is_fetch()) {
                    Some(n) => self.literal = n,
                    None => *self = Self::default(),
                },
                _ => {}
            }
            self.announced = None;
            self.digits = match (b, self.digits) {
                (b'{', _) => Some(0),
                (b'0'..=b'9', Some(n)) => Some(n.saturating_mul(10).saturating_add(u64::from(b - b'0'))),
                (b'}', Some(n)) => {
                    self.announced = Some(n);
                    None
                }
                _ => None,
            };
        }
        Ok(())
    }

    /// `* 12 FETCH `
    fn is_fetch(&self) -> bool {
        let mut words = self.head.split(|b| *b == b' ');
        words.next() == Some(b"*")
            && words.next().is_some_and(|w| w.iter().all(u8::is_ascii_digit))
            && words.next().is_some_and(|w| w.eq_ignore_ascii_case(b"FETCH"))
    }
}

#[derive(Debug)]
pub struct Conn {
    stream: Stream,
    progress: Progress,
    nesting: Option<Nesting>,
    /// Another one reads the decompressed data.
    compressed: Arc<AtomicBool>,
}

impl Conn {
    fn new(stream: Stream) -> Self {
        Self { stream, progress: Progress::default(), nesting: None, compressed: Arc::default() }
    }

    pub fn plain(tcp: TcpStream) -> Self {
        Self::new(Stream::Plain(tcp))
    }

    /// Check the answers for what the IMAP parser can't take.
    pub fn for_imap(mut self) -> Self {
        self.nesting = Some(Nesting::default());
        self
    }

    pub fn progress(&self) -> Progress {
        self.progress.clone()
    }

    /// Makes the connection that decompresses this one.
    pub fn deflate(&self) -> impl FnOnce(DeflateStream<Conn>) -> Conn + use<> {
        let (progress, compressed) = (self.progress(), self.compressed.clone());
        move |s| {
            compressed.store(true, Ordering::Relaxed);
            Self { progress, ..Self::new(Stream::Deflate(Box::new(s))) }.for_imap()
        }
    }

    /// For STARTTLS.
    pub fn into_tcp(self) -> Option<TcpStream> {
        match self.stream {
            Stream::Plain(s) => Some(s),
            _ => None,
        }
    }
}

impl AsyncRead for Conn {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        ready!(match &mut this.stream {
            Stream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            Stream::Deflate(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        })?;
        let new = &buf.filled()[before..];
        this.progress.add(new.len());
        match &mut this.nesting {
            Some(n) if !this.compressed.load(Ordering::Relaxed) => Poll::Ready(n.check(new)),
            _ => Poll::Ready(Ok(())),
        }
    }
}

impl AsyncWrite for Conn {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let n = ready!(match &mut this.stream {
            Stream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
            Stream::Deflate(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        })?;
        this.progress.add(n);
        Poll::Ready(Ok(n))
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().stream {
            Stream::Plain(s) => Pin::new(s).poll_flush(cx),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
            Stream::Deflate(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().stream {
            Stream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            Stream::Deflate(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// The cryptography behind TLS, everywhere: AWS-LC, with post-quantum key
/// exchange (X25519MLKEM768) preferred.
pub fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// Shared TLS client config with the platform trust store.
pub fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            let found = rustls_native_certs::load_native_certs();
            for e in &found.errors {
                tracing::warn!("loading system certificates: {e}");
            }
            let (added, ignored) = roots.add_parsable_certificates(found.certs);
            tracing::debug!(added, ignored, "system trust store loaded");
            let config = rustls::ClientConfig::builder_with_provider(crypto_provider())
                .with_safe_default_protocol_versions()
                .expect("AWS-LC supports the default protocol versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
            Arc::new(config)
        })
        .clone()
}

pub async fn tcp(host: &str, port: u16) -> io::Result<TcpStream> {
    let s = TcpStream::connect((host, port)).await?;
    s.set_nodelay(true)?;
    Ok(s)
}

pub async fn tls_wrap(host: &str, tcp: TcpStream) -> io::Result<Conn> {
    let name = ServerName::try_from(host.to_owned()).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let tls = TlsConnector::from(tls_config()).connect(name, tcp).await?;
    Ok(Conn::new(Stream::Tls(Box::new(tls))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_quantum_key_exchange_comes_first() {
        assert_eq!(tls_config().crypto_provider().kx_groups[0].name(), rustls::NamedGroup::X25519MLKEM768);
    }

    #[test]
    fn deep_nesting_is_refused() {
        let feed = |parts: &[&str]| {
            let mut n = Nesting::default();
            parts.iter().try_for_each(|p| n.check(p.as_bytes()))
        };
        let deep = "(".repeat(Nesting::MAX + 1);
        assert!(feed(&[&deep]).is_err());
        assert!(feed(&["* 1 FETCH (BODYSTRUCTURE ", &deep]).is_err());
        // In many responses, or inside a message.
        let line = format!("* LIST ({}) x\r\n", "(".repeat(50));
        assert!(feed(&[&line.repeat(50)]).is_ok());
        let len = deep.len();
        assert!(feed(&[&format!("* 1 FETCH (UID 1 BODY[] {{{len}}}\r\n{deep} FLAGS ())\r\n")]).is_ok());
        // In pieces.
        assert!(feed(&["* 1 FET", "CH (BODY[] {2", &format!("{}}}\r", &len.to_string()[1..]), "\n", &deep]).is_ok());
        // Not really literals.
        for head in ["* OK x", "* 1 EXISTS", "* 1 FETCH ({5}"] {
            assert!(feed(&[head, " {9999}x\r\n", &deep]).is_err(), "{head}");
        }
        assert!(feed(&["* OK {9999}\r\n", &deep]).is_err());
    }
}
