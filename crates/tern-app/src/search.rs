//! Full-text index of message bodies (ARCHITECTURE.md §13), one per account,
//! in the cache directory: it can be deleted at any time and is built again.
//!
//! Documents are blobs, not messages: a blob never changes, and moving a
//! message or changing its flags doesn't touch the index. The store turns the
//! blobs found into messages. Encrypted text is never indexed (§11).

use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};

use mail_parser::decoders::html::html_to_text;
use mail_parser::{Message, MessageParser, MimeHeaders, PartType};
use regex::Regex;
use tantivy::collector::DocSetCollector;
use tantivy::directory::MmapDirectory;
use tantivy::query::{BooleanQuery, Occur, PhrasePrefixQuery, Query, RegexQuery};
use tantivy::schema::{FAST, Field, INDEXED, IndexRecordOption, Schema, TextFieldIndexing, TextOptions};
use tantivy::tokenizer::{AsciiFoldingFilter, LowerCaser, RemoveLongFilter, SimpleTokenizer, TextAnalyzer};
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, TantivyDocument, Term};
use tern_core::blobs::{BlobStore, short_key};
use tern_core::store::Store;
use tracing::{debug, warn};

/// Part of the path: raise it when the schema or the indexed text changes.
const VERSION: &str = "v1";
const TOKENIZER: &str = "mail";
/// Longer "words" are encoded data.
const MAX_WORD_BYTES: usize = 80;
/// Text indexed per message at most.
const MAX_TEXT_BYTES: usize = 1024 * 1024;
const COMMIT_EVERY: usize = 1000;
const WRITER_MEMORY: usize = 32 * 1024 * 1024;

pub struct BodyIndex {
    index: Index,
    reader: IndexReader,
    key: Field,
    text: Field,
    /// Short keys of the blobs in the index.
    indexed: Mutex<HashSet<u64>>,
}

fn schema() -> (Schema, Field, Field) {
    let mut b = Schema::builder();
    let key = b.add_u64_field("key", INDEXED | FAST);
    let indexing = TextFieldIndexing::default()
        .set_tokenizer(TOKENIZER)
        .set_fieldnorms(false)
        .set_index_option(IndexRecordOption::WithFreqsAndPositions);
    let text = b.add_text_field("text", TextOptions::default().set_indexing_options(indexing));
    (b.build(), key, text)
}

fn analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(RemoveLongFilter::limit(MAX_WORD_BYTES))
        .filter(LowerCaser)
        .filter(AsciiFoldingFilter)
        .build()
}

impl BodyIndex {
    /// Open or create the index in `dir`. One that can't be read is replaced.
    pub fn open(dir: &Path) -> tantivy::Result<Self> {
        let dir = dir.join(VERSION);
        Self::try_open(&dir).or_else(|e| {
            warn!("search index {} is unusable, building it again: {e}", dir.display());
            std::fs::remove_dir_all(&dir)?;
            Self::try_open(&dir)
        })
    }

    fn try_open(dir: &Path) -> tantivy::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let (schema, key, text) = schema();
        let index = Index::open_or_create(MmapDirectory::open(dir)?, schema)?;
        index.tokenizers().register(TOKENIZER, analyzer());
        let reader = index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into()?;
        let mut indexed = HashSet::new();
        for segment in reader.searcher().segment_readers() {
            let keys = segment.fast_fields().u64("key")?;
            indexed.extend(segment.doc_ids_alive().filter_map(|doc| keys.first(doc)));
        }
        Ok(Self { index, reader, key, text, indexed: Mutex::new(indexed) })
    }

    /// Bring the index in line with the store: add downloaded messages and
    /// drop deleted ones. Gives up early when `stop` is set. Returns the
    /// number of changes.
    pub fn update(&self, store: &Store, blobs: &BlobStore, stop: &AtomicBool) -> tern_core::Result<usize> {
        let err = |e: tantivy::TantivyError| tern_core::Error::Other(format!("search index: {e}"));
        let wanted = store.referenced_blobs()?;
        let wanted_keys: HashSet<u64> = wanted.iter().filter_map(|h| short_key(h)).collect();
        let (gone, missing) = {
            let indexed = self.indexed.lock().unwrap_or_else(PoisonError::into_inner);
            let gone: Vec<u64> = indexed.difference(&wanted_keys).copied().collect();
            let missing: Vec<(u64, &String)> =
                wanted.iter().filter_map(|h| Some((short_key(h)?, h))).filter(|(k, _)| !indexed.contains(k)).collect();
            (gone, missing)
        };
        if gone.is_empty() && missing.is_empty() {
            return Ok(0);
        }
        // Held only while there is something to write: it locks the index.
        let mut writer: IndexWriter = self.index.writer_with_num_threads(1, WRITER_MEMORY).map_err(err)?;
        for k in &gone {
            writer.delete_term(Term::from_field_u64(self.key, *k));
        }
        let mut changes = gone.len();
        let mut added = Vec::new();
        for (k, hash) in missing {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            // Missing files are downloaded again, and indexed then.
            let Ok(raw) = blobs.get(hash) else { continue };
            // One message the parser can't handle must not stop the others.
            let text = catch_unwind(AssertUnwindSafe(|| indexed_text(&raw))).unwrap_or_else(|_| {
                warn!(blob = hash, "message text can't be indexed");
                String::new()
            });
            let mut doc = TantivyDocument::default();
            doc.add_u64(self.key, k);
            doc.add_text(self.text, text);
            writer.add_document(doc).map_err(err)?;
            added.push(k);
            if added.len() == COMMIT_EVERY {
                changes += added.len();
                self.commit(&mut writer, &gone, &mut added).map_err(err)?;
            }
        }
        changes += added.len();
        self.commit(&mut writer, &gone, &mut added).map_err(err)?;
        writer.wait_merging_threads().map_err(err)?;
        debug!(changes, "search index updated");
        Ok(changes)
    }

    fn commit(&self, writer: &mut IndexWriter, gone: &[u64], added: &mut Vec<u64>) -> tantivy::Result<()> {
        writer.commit()?;
        self.reader.reload()?;
        let mut indexed = self.indexed.lock().unwrap_or_else(PoisonError::into_inner);
        for k in gone {
            indexed.remove(k);
        }
        indexed.extend(added.drain(..));
        Ok(())
    }

    /// Short keys of the blobs containing every word of `query` (as the
    /// beginning of a word).
    pub fn search(&self, query: &str) -> HashSet<u64> {
        self.try_search(query).unwrap_or_else(|e| {
            warn!("full-text search: {e}");
            HashSet::new()
        })
    }

    fn try_search(&self, query: &str) -> tantivy::Result<HashSet<u64>> {
        let mut analyzer = analyzer();
        let mut words: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for word in query.split_whitespace() {
            let mut tokens = Vec::new();
            analyzer.token_stream(word).process(&mut |t| tokens.push(t.text.clone()));
            let q: Box<dyn Query> = match tokens.as_slice() {
                // Only punctuation: no condition. Too long: not in the index.
                [] if !word.contains(char::is_alphanumeric) => continue,
                [] => return Ok(HashSet::new()),
                [t] => Box::new(RegexQuery::from_pattern(&format!("{}.*", regex::escape(t)), self.text)?),
                // "ann@example.org", "2026-12": the parts in this order.
                _ => {
                    let mut q =
                        PhrasePrefixQuery::new(tokens.iter().map(|t| Term::from_field_text(self.text, t)).collect());
                    q.set_max_expansions(10_000);
                    Box::new(q)
                }
            };
            words.push((Occur::Must, q));
        }
        if words.is_empty() {
            return Ok(HashSet::new());
        }
        let searcher = self.reader.searcher();
        let keys = searcher
            .segment_readers()
            .iter()
            .map(|s| s.fast_fields().u64("key"))
            .collect::<tantivy::Result<Vec<_>>>()?;
        let docs = searcher.search(&BooleanQuery::new(words), &DocSetCollector)?;
        Ok(docs.into_iter().filter_map(|d| keys[d.segment_ord as usize].first(d.doc_id)).collect())
    }
}

/// PGP/MIME or S/MIME, at any level.
pub(crate) fn is_encrypted(msg: &Message<'_>) -> bool {
    msg.parts.iter().any(|p| {
        p.content_type().is_some_and(|c| {
            (c.ctype().eq_ignore_ascii_case("multipart")
                && c.subtype().is_some_and(|s| s.eq_ignore_ascii_case("encrypted")))
                || tern_core::headers::is_smime_encrypted(c)
        })
    })
}

/// What is searched in a message: subject, people and text, so that the words
/// of a query may be spread over them. For encrypted mail only the headers.
fn indexed_text(raw: &[u8]) -> String {
    let Some(msg) = MessageParser::default().parse(raw) else { return String::new() };
    let mut out = msg.subject().unwrap_or_default().to_owned();
    for a in [msg.from(), msg.to(), msg.cc()].into_iter().flatten().flat_map(|a| a.iter()) {
        for s in [a.name(), a.address()].into_iter().flatten() {
            out.push('\n');
            out.push_str(s);
        }
    }
    if is_encrypted(&msg) {
        return out;
    }
    let mut parts: Vec<_> = msg.text_body.iter().chain(&msg.html_body).copied().collect();
    parts.sort_unstable();
    parts.dedup();
    for part in parts.into_iter().filter_map(|i| msg.parts.get(i as usize)) {
        let text = match &part.body {
            PartType::Text(t) => t.to_string(),
            PartType::Html(h) => html_words(h),
            _ => continue,
        };
        if text.contains("-----BEGIN PGP MESSAGE-----") {
            continue;
        }
        out.push('\n');
        out.push_str(&text);
    }
    if out.len() > MAX_TEXT_BYTES {
        let end = (0..=MAX_TEXT_BYTES).rev().find(|&i| out.is_char_boundary(i)).unwrap_or(0);
        out.truncate(end);
    }
    out
}

/// The text of an HTML part. Layout doesn't matter here, but words in
/// neighboring blocks and table cells must not run together.
pub(crate) fn html_words(html: &str) -> String {
    static BLOCK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)</?(?:td|th|tr|div|p|li|h[1-6]|table|blockquote|br|hr)\b").expect("valid"));
    // The end of the head may be left out; its text isn't shown.
    static BODY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<body\b").expect("valid"));
    let html = BLOCK.replace_all(html, " $0");
    html_to_text(&BODY.replace(&html, "</head>$0"))
}

#[cfg(test)]
mod tests {
    use tern_core::Flags;
    use tern_core::headers::parse_envelope;

    use super::*;

    fn mail(subject: &str, content_type: &str, body: &str) -> Vec<u8> {
        format!(
            "From: Bjørn <bjorn@example.org>\r\nTo: me@example.org\r\nSubject: {subject}\r\n\
             MIME-Version: 1.0\r\nContent-Type: {content_type}\r\n\r\n{body}\r\n"
        )
        .into_bytes()
    }

    #[test]
    fn finds_words_in_bodies() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let blobs = BlobStore::open(dir.path().join("blobs"), None).unwrap();
        let folder = store.create_folder_local("INBOX", None).unwrap();
        let add = |raw: &[u8]| {
            let blob = blobs.put(raw).unwrap();
            let id = store.insert_local(folder, &blob, Flags::empty(), 1, &parse_envelope(raw, None)).unwrap();
            (id, short_key(&blob).unwrap())
        };
        let (plain_id, plain) = add(&mail("Minutes", "text/plain; charset=utf-8", "The Zeppelin landed. Smørbrød!"));
        let (_, html) = add(&mail(
            "Table",
            "text/html; charset=utf-8",
            "<html><head><title>Hidden</title><style>.zebra{}</style></head><body><table><tr><td>first</td>\
             <td>second</td></tr></table><p>see 2026-12-27</p></body></html>",
        ));
        let (_, armored) = add(&mail(
            "Secret",
            "text/plain",
            "-----BEGIN PGP MESSAGE-----\r\n\r\nzeppelin\r\n-----END PGP MESSAGE-----",
        ));

        let index_dir = dir.path().join("index");
        let index = BodyIndex::open(&index_dir).unwrap();
        let run = AtomicBool::new(false);
        assert_eq!(index.update(&store, &blobs, &run).unwrap(), 3);
        assert_eq!(index.update(&store, &blobs, &run).unwrap(), 0);

        let found = |index: &BodyIndex, q: &str| {
            let mut v: Vec<u64> = index.search(q).into_iter().collect();
            v.sort_unstable();
            v
        };
        assert_eq!(found(&index, "zepp"), [plain], "prefix; not the encrypted one");
        assert_eq!(found(&index, "SMORBROD minutes bjørn"), [plain], "accents; body, subject and sender");
        assert_eq!(found(&index, "second"), [html]);
        assert_eq!(found(&index, "see 2026-12"), [html]);
        assert!(found(&index, "2026-27").is_empty(), "in order");
        assert!(found(&index, "landed first").is_empty(), "every word");
        assert!(found(&index, "hidden").is_empty());
        assert!(found(&index, "zebra").is_empty());
        assert_eq!(found(&index, "secret -"), [armored]);
        assert!(found(&index, " .* ").is_empty());

        // Deleted messages leave the index, also after opening it again.
        store.delete_local(&[plain_id]).unwrap();
        drop(index);
        let index = BodyIndex::open(&index_dir).unwrap();
        assert_eq!(found(&index, "zepp"), [plain]);
        assert_eq!(index.update(&store, &blobs, &run).unwrap(), 1);
        assert!(found(&index, "zepp").is_empty());
        drop(index);
        let index = BodyIndex::open(&index_dir).unwrap();
        assert_eq!(index.update(&store, &blobs, &run).unwrap(), 0);

        // A damaged index is built again.
        drop(index);
        std::fs::write(index_dir.join(VERSION).join("meta.json"), "garbage").unwrap();
        let index = BodyIndex::open(&index_dir).unwrap();
        assert_eq!(index.update(&store, &blobs, &run).unwrap(), 2);
        assert_eq!(found(&index, "second"), [html]);
    }

    #[test]
    fn pgp_mime_is_not_indexed() {
        let raw = mail(
            "Plan",
            "multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=b",
            "--b\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n--b\r\n\
             Content-Type: text/plain\r\n\r\nciphertext\r\n--b--",
        );
        let text = indexed_text(&raw);
        assert!(text.contains("Plan") && !text.contains("ciphertext") && !text.contains("Version"));
    }
}
