//! Immutable, content-addressed message blobs (ARCHITECTURE.md §8).
//!
//! `blobs/<hh>/<blake3-hex>.eml.zst` (or `.eml` when compression is off). The
//! hash is over the *uncompressed* bytes, so the same message in two folders
//! is stored once regardless of compression settings.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone)]
pub struct BlobStore {
    root: PathBuf,
    /// zstd level, or `None` to store plain `.eml`.
    compression: Option<i32>,
    /// Held while a blob is either renewed ([`Self::put`]) or checked and
    /// deleted ([`Self::gc`]), so one can't happen in the middle of the other.
    renew: Arc<Mutex<()>>,
}

/// Result of [`BlobStore::gc`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    pub deleted: usize,
    /// Referenced blobs without a file.
    pub missing: Vec<BlobHash>,
}

/// BLAKE3 of the uncompressed bytes, lowercase hex.
pub type BlobHash = String;

pub fn hash(raw: &[u8]) -> BlobHash {
    blake3::hash(raw).to_hex().to_string()
}

/// Short key of a blob for the search index: the first 64 bits of its hash.
pub fn short_key(h: &str) -> Option<u64> {
    u64::from_str_radix(h.get(..16)?, 16).ok()
}

fn valid_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

impl BlobStore {
    pub fn open(root: impl Into<PathBuf>, compression: Option<i32>) -> io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("tmp"))?;
        Ok(Self { root, compression, renew: Arc::default() })
    }

    fn dir(&self, h: &str) -> PathBuf {
        self.root.join(&h[..2])
    }

    fn path_zst(&self, h: &str) -> PathBuf {
        self.dir(h).join(format!("{h}.eml.zst"))
    }

    fn path_plain(&self, h: &str) -> PathBuf {
        self.dir(h).join(format!("{h}.eml"))
    }

    pub fn contains(&self, h: &str) -> bool {
        valid_hash(h) && (self.path_zst(h).exists() || self.path_plain(h).exists())
    }

    fn renew_lock(&self) -> MutexGuard<'_, ()> {
        self.renew.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Set an existing blob's modification time to now: its grace period
    /// starts again. False if there is no such blob.
    fn renew(&self, h: &str) -> io::Result<bool> {
        let _guard = self.renew_lock();
        for path in [self.path_zst(h), self.path_plain(h)] {
            match File::open(path) {
                Ok(f) => {
                    f.set_modified(SystemTime::now())?;
                    return Ok(true);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }

    /// Store `raw` and return its hash. Not durable until [`Self::sync`] is
    /// called: callers write a batch of blobs, sync once, then commit the
    /// SQLite transaction that references them. A blob that is stored already
    /// may be old and unreferenced, so it is renewed: [`Self::gc`] then leaves
    /// the caller time to reference it.
    pub fn put(&self, raw: &[u8]) -> io::Result<BlobHash> {
        let h = hash(raw);
        if self.renew(&h)? {
            return Ok(h);
        }
        let (final_path, data): (PathBuf, std::borrow::Cow<'_, [u8]>) = match self.compression {
            Some(level) => (self.path_zst(&h), zstd::bulk::compress(raw, level)?.into()),
            None => (self.path_plain(&h), raw.into()),
        };
        fs::create_dir_all(self.dir(&h))?;
        let tmp = self.root.join("tmp").join(format!("{h}.{}", std::process::id()));
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&data)?;
        }
        fs::rename(&tmp, &final_path)?;
        Ok(h)
    }

    /// Flush all written blobs to disk with a single `syncfs`.
    pub fn sync(&self) -> io::Result<()> {
        let dir = File::open(&self.root)?;
        rustix::fs::syncfs(&dir).map_err(io::Error::from)
    }

    /// Read and decompress a blob.
    pub fn get(&self, h: &str) -> io::Result<Vec<u8>> {
        if !valid_hash(h) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid blob hash"));
        }
        match File::open(self.path_zst(h)) {
            Ok(f) => {
                let mut out = Vec::new();
                zstd::stream::read::Decoder::new(f)?.read_to_end(&mut out)?;
                Ok(out)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => fs::read(self.path_plain(h)),
            Err(e) => Err(e),
        }
    }

    /// Delete blobs not in `referenced` whose files are older than `grace`.
    /// `referenced` may be slightly out of date, as long as `grace` is longer
    /// than it takes to reference a blob after [`Self::put`].
    pub fn gc(&self, referenced: &HashSet<String>, grace: Duration) -> io::Result<GcReport> {
        let cutoff = SystemTime::now() - grace;
        let mut deleted = 0;
        let mut found: HashSet<String> = HashSet::with_capacity(referenced.len());
        for shard in fs::read_dir(&self.root)?.flatten() {
            let name = shard.file_name();
            let name = name.to_string_lossy();
            if name.len() != 2 || !shard.path().is_dir() {
                continue;
            }
            for entry in fs::read_dir(shard.path())?.flatten() {
                let path = entry.path();
                let Some(h) = blob_hash_of(&path) else { continue };
                if referenced.contains(h) {
                    found.insert(h.to_owned());
                    continue;
                }
                let _guard = self.renew_lock();
                let old = entry.metadata()?.modified().map(|m| m < cutoff).unwrap_or(false);
                if old {
                    fs::remove_file(&path)?;
                    deleted += 1;
                }
            }
        }
        // Leftovers from crashed writes.
        for entry in fs::read_dir(self.root.join("tmp"))?.flatten() {
            if entry.metadata()?.modified().map(|m| m < cutoff).unwrap_or(false) {
                let _ = fs::remove_file(entry.path());
            }
        }
        let missing = referenced.difference(&found).filter(|h| !self.contains(h)).cloned().collect();
        Ok(GcReport { deleted, missing })
    }
}

fn blob_hash_of(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let h = name.strip_suffix(".eml.zst").or_else(|| name.strip_suffix(".eml"))?;
    valid_hash(h).then_some(h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_get_dedup_and_mixed_formats() {
        let t = tempfile::tempdir().unwrap();
        let zst = BlobStore::open(t.path(), Some(3)).unwrap();
        let raw = b"Subject: hi\r\n\r\nhello hello hello hello\r\n".repeat(20);
        let h = zst.put(&raw).unwrap();
        assert_eq!(zst.put(&raw).unwrap(), h);
        assert_eq!(zst.get(&h).unwrap(), raw);
        zst.sync().unwrap();

        // A store with compression off still reads compressed blobs, and
        // doesn't rewrite them.
        let plain = BlobStore::open(t.path(), None).unwrap();
        assert_eq!(plain.get(&h).unwrap(), raw);
        let h2 = plain.put(b"other").unwrap();
        assert!(plain.path_plain(&h2).exists());
        assert_eq!(zst.get(&h2).unwrap(), b"other");
    }

    #[test]
    fn gc_respects_references_and_grace() {
        let t = tempfile::tempdir().unwrap();
        let s = BlobStore::open(t.path(), Some(1)).unwrap();
        let keep = s.put(b"keep").unwrap();
        let drop = s.put(b"drop").unwrap();
        let refs: HashSet<String> = [keep.clone()].into();
        assert_eq!(s.gc(&refs, Duration::from_secs(3600)).unwrap(), GcReport::default());
        assert_eq!(s.gc(&refs, Duration::ZERO).unwrap(), GcReport { deleted: 1, missing: vec![] });
        assert!(s.contains(&keep));
        assert!(!s.contains(&drop));
        assert!(s.get("../../etc/passwd").is_err());
    }

    #[test]
    fn storing_an_old_blob_again_protects_it_from_gc() {
        let week = Duration::from_secs(7 * 24 * 3600);
        for compression in [Some(1), None] {
            let t = tempfile::tempdir().unwrap();
            let s = BlobStore::open(t.path(), compression).unwrap();
            let age = |h: &str| {
                let path = if compression.is_some() { s.path_zst(h) } else { s.path_plain(h) };
                File::open(path).unwrap().set_modified(SystemTime::now() - 2 * week).unwrap();
            };
            let moved = s.put(b"moved by another client").unwrap();
            let gone = s.put(b"deleted").unwrap();
            age(&moved);
            age(&gone);
            // GC has read the references (none); the moved message is then
            // downloaded again, before its new row is committed.
            let stale = HashSet::new();
            assert_eq!(s.put(b"moved by another client").unwrap(), moved);
            assert_eq!(s.gc(&stale, week).unwrap().deleted, 1);
            assert!(s.contains(&moved) && !s.contains(&gone));
        }
    }

    #[test]
    fn gc_reports_missing_blobs() {
        let t = tempfile::tempdir().unwrap();
        let s = BlobStore::open(t.path(), Some(1)).unwrap();
        let here = s.put(b"here").unwrap();
        let lost = hash(b"lost");
        let refs: HashSet<String> = [here, lost.clone()].into();
        assert_eq!(s.gc(&refs, Duration::ZERO).unwrap(), GcReport { deleted: 0, missing: vec![lost] });
    }
}
