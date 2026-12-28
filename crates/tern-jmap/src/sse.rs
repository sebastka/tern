//! Server-sent events, as far as JMAP uses them.

use tern_core::backend::{BackendError, BackendResult};

/// Far more than any event JMAP defines.
const MAX_EVENT: usize = 1024 * 1024;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Event {
    pub name: String,
    pub data: String,
}

#[derive(Default)]
pub struct Parser {
    buf: Vec<u8>,
    event: Event,
}

impl Parser {
    pub fn push(&mut self, data: &[u8]) -> BackendResult<()> {
        self.buf.extend_from_slice(data);
        if self.buf.len() + self.event.data.len() > MAX_EVENT {
            return Err(BackendError::Protocol("oversized event".into()));
        }
        Ok(())
    }

    /// The next complete event.
    pub fn next(&mut self) -> Option<Event> {
        while let Some(end) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                let event = std::mem::take(&mut self.event);
                if !event.data.is_empty() {
                    return Some(event);
                }
                continue;
            }
            // Without a field name, it's a comment.
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => self.event.name = value.to_owned(),
                "data" => {
                    if !self.event.data.is_empty() {
                        self.event.data.push('\n');
                    }
                    self.event.data.push_str(value);
                }
                _ => {}
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_in_pieces() {
        let mut p = Parser::default();
        let stream = b": hi\r\n\r\nevent: ping\r\ndata: {\"interval\": 30}\r\n\r\nid: 7\nevent:state\ndata: a\ndata: b\n\ndata: x";
        let mut got = Vec::new();
        for piece in stream.chunks(5) {
            p.push(piece).unwrap();
            while let Some(e) = p.next() {
                got.push((e.name, e.data));
            }
        }
        assert_eq!(
            got,
            [("ping".to_owned(), "{\"interval\": 30}".to_owned()), ("state".to_owned(), "a\nb".to_owned())]
        );
        assert!(p.push(&vec![b'x'; MAX_EVENT + 1]).is_err());
    }
}
