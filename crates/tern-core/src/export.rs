//! Copy an account's mail into Maildir or mbox (ARCHITECTURE.md §8), so that
//! other programs can read it. Only reads the store: it can run while Tern
//! has the account open.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::blobs::BlobStore;
use crate::store::{ExportRow, Store};
use crate::{Flags, Folder, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    /// One Maildir per folder, nested like the folders.
    Maildir,
    /// One mboxrd file per folder.
    Mbox,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExportReport {
    pub folders: usize,
    pub messages: usize,
    /// Messages Tern knows only by their headers: not downloaded yet, or the
    /// file is gone.
    pub missing: usize,
}

/// Write all folders below `target`. `progress` gets each folder's name and
/// number of messages before it is written.
pub fn export(
    store: &Store,
    blobs: &BlobStore,
    format: ExportFormat,
    target: &Path,
    mut progress: impl FnMut(&str, usize),
) -> Result<ExportReport> {
    let mut report = ExportReport::default();
    create_dir(target)?;
    let mut used = HashSet::new();
    for (folder, rows) in store.export_index()? {
        // Pure parents of other folders.
        if !folder.selectable && rows.is_empty() {
            continue;
        }
        progress(&folder.name, rows.len());
        let mut path = target.join(relative_path(&folder, format));
        // Only possible with strange delimiters, but nothing may be mixed up.
        while !used.insert(path.clone()) {
            path.as_mut_os_string().push("_");
        }
        match format {
            ExportFormat::Maildir => maildir(blobs, &path, &rows, &mut report)?,
            ExportFormat::Mbox => mbox(blobs, &path, &rows, &mut report)?,
        }
        report.folders += 1;
    }
    Ok(report)
}

/// Mail is private: directories and files are only for the user.
fn create_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}

fn create_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
}

fn relative_path(folder: &Folder, format: ExportFormat) -> PathBuf {
    let levels: Vec<&str> = match folder.delimiter.as_deref().filter(|d| !d.is_empty()) {
        Some(d) => folder.name.split(d).collect(),
        None => vec![&folder.name],
    };
    let mut path: PathBuf = levels.iter().map(|l| file_name(l)).collect();
    if format == ExportFormat::Mbox {
        path.as_mut_os_string().push(".mbox");
    }
    path
}

/// A folder name as a file name. What can't be one (or is a directory of a
/// Maildir) is percent-encoded, and so is `%`.
fn file_name(level: &str) -> String {
    let mut out = String::new();
    let encode_first = level.starts_with('.') || matches!(level, "cur" | "new" | "tmp");
    for (i, c) in level.chars().enumerate() {
        if (i == 0 && encode_first) || matches!(c, '/' | '%') || c.is_control() {
            let mut buf = [0; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        } else {
            out.push(c);
        }
    }
    // An empty level, e.g. "a//b".
    if out.is_empty() { "%".into() } else { out }
}

fn maildir(blobs: &BlobStore, dir: &Path, rows: &[ExportRow], report: &mut ExportReport) -> Result<()> {
    for sub in ["cur", "new", "tmp"] {
        create_dir(&dir.join(sub))?;
    }
    for r in rows {
        let Some(raw) = read(blobs, r, report)? else { continue };
        let name = format!("{}.{}.tern:2,{}", r.date.max(0), r.id, maildir_flags(r.flags));
        let mut f = create_file(&dir.join("cur").join(name))?;
        f.write_all(&unix_lines(&raw))?;
        // Mail programs take it for the time of arrival.
        if let Some(t) =
            u64::try_from(r.date).ok().and_then(|d| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(d)))
        {
            let _ = f.set_modified(t);
        }
        report.messages += 1;
    }
    Ok(())
}

fn mbox(blobs: &BlobStore, path: &Path, rows: &[ExportRow], report: &mut ExportReport) -> Result<()> {
    if let Some(dir) = path.parent() {
        create_dir(dir)?;
    }
    let mut out = BufWriter::new(create_file(path)?);
    for r in rows {
        let Some(raw) = read(blobs, r, report)? else { continue };
        write_mbox_message(&mut out, r, &unix_lines(&raw))?;
        report.messages += 1;
    }
    out.flush()?;
    Ok(())
}

fn read(blobs: &BlobStore, r: &ExportRow, report: &mut ExportReport) -> Result<Option<Vec<u8>>> {
    let raw = match r.blob.as_deref().map(|b| blobs.get(b)) {
        Some(Ok(raw)) => Some(raw),
        Some(Err(e)) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => None,
    };
    report.missing += usize::from(raw.is_none());
    Ok(raw)
}

/// Info letters, in ASCII order as Maildir requires.
fn maildir_flags(f: Flags) -> String {
    [
        (Flags::DRAFT, 'D'),
        (Flags::FLAGGED, 'F'),
        (Flags::FORWARDED, 'P'),
        (Flags::ANSWERED, 'R'),
        (Flags::SEEN, 'S'),
        (Flags::DELETED, 'T'),
    ]
    .into_iter()
    .filter(|(flag, _)| f.contains(*flag))
    .map(|(_, c)| c)
    .collect()
}

/// Both formats are local files with the local line ending.
fn unix_lines(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    for (i, &b) in raw.iter().enumerate() {
        if b != b'\r' || raw.get(i + 1) != Some(&b'\n') {
            out.push(b);
        }
    }
    out
}

/// mboxrd: lines that look like a separator (`From `, also quoted) get one
/// more `>`, so the original can be restored exactly. The flags go into the
/// header fields other mail programs use for them.
fn write_mbox_message(out: &mut impl Write, r: &ExportRow, raw: &[u8]) -> io::Result<()> {
    let sender =
        r.sender.as_deref().filter(|s| !s.is_empty() && !s.contains(|c: char| c.is_whitespace() || c.is_control()));
    writeln!(out, "From {} {}", sender.unwrap_or("MAILER-DAEMON"), asctime(r.date))?;
    let mut in_header = true;
    let mut skipping = false;
    let mut ends_with_newline = true;
    for line in raw.split_inclusive(|&b| b == b'\n') {
        if in_header && line == b"\n" {
            write_status(out, r)?;
            in_header = false;
        }
        if in_header {
            // Left over from another mailbox; ours follow. Content-Length
            // would be wrong now.
            let folded = line.starts_with(b" ") || line.starts_with(b"\t");
            if !folded {
                let name = line.split(|&b| b == b':').next().unwrap_or_default().trim_ascii_end();
                skipping = [&b"Status"[..], b"X-Status", b"X-Keywords", b"Content-Length"]
                    .iter()
                    .any(|n| name.eq_ignore_ascii_case(n));
            }
            if skipping {
                continue;
            }
        }
        let quotes = line.iter().take_while(|b| **b == b'>').count();
        if line[quotes..].starts_with(b"From ") {
            out.write_all(b">")?;
        }
        out.write_all(line)?;
        ends_with_newline = line.ends_with(b"\n");
    }
    if !ends_with_newline {
        out.write_all(b"\n")?;
    }
    if in_header {
        write_status(out, r)?;
        out.write_all(b"\n")?;
    }
    out.write_all(b"\n")
}

fn write_status(out: &mut impl Write, r: &ExportRow) -> io::Result<()> {
    writeln!(out, "Status: {}O", if r.flags.contains(Flags::SEEN) { "R" } else { "" })?;
    let x: String = [(Flags::ANSWERED, 'A'), (Flags::FLAGGED, 'F'), (Flags::DRAFT, 'T'), (Flags::DELETED, 'D')]
        .into_iter()
        .filter(|(flag, _)| r.flags.contains(*flag))
        .map(|(_, c)| c)
        .collect();
    if !x.is_empty() {
        writeln!(out, "X-Status: {x}")?;
    }
    let forwarded = r.flags.contains(Flags::FORWARDED).then_some("$Forwarded");
    let keywords: Vec<&str> = forwarded.into_iter().chain(r.keywords.split_whitespace()).collect();
    if !keywords.is_empty() {
        writeln!(out, "X-Keywords: {}", keywords.join(" "))?;
    }
    Ok(())
}

/// `Thu Jan  1 00:00:00 1970`, UTC.
fn asctime(unix: i64) -> String {
    // Four-digit years only: 1970 to 9999.
    let t = unix.clamp(0, 253_402_300_799);
    let (days, secs) = (t / 86400, t % 86400);
    let weekday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][(days % 7) as usize];
    // Days to date (Howard Hinnant's civil_from_days, for days >= 0).
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let name = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][month as usize - 1];
    format!("{weekday} {name} {day:2} {:02}:{:02}:{:02} {year}", secs / 3600, secs / 60 % 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headers::parse_envelope;
    use crate::{FolderRole, RemoteFolder, RemoteHeader};

    fn row(flags: Flags, keywords: &str) -> ExportRow {
        ExportRow {
            id: 1,
            blob: None,
            flags,
            keywords: keywords.into(),
            date: 1_791_374_400,
            sender: Some("ann@example.org".into()),
        }
    }

    #[test]
    fn dates() {
        assert_eq!(asctime(0), "Thu Jan  1 00:00:00 1970");
        assert_eq!(asctime(1_791_374_400), "Wed Oct  7 12:00:00 2026");
        assert_eq!(asctime(951_782_400), "Tue Feb 29 00:00:00 2000");
        assert_eq!(asctime(-5), asctime(0));
        assert!(asctime(i64::MAX).ends_with("Dec 31 23:59:59 9999"));
    }

    #[test]
    fn folder_names_become_file_names() {
        assert_eq!(file_name("Sent Items"), "Sent Items");
        assert_eq!(file_name("Åre"), "Åre");
        assert_eq!(file_name("a/b 100%"), "a%2Fb 100%25");
        assert_eq!(file_name(".."), "%2E.");
        assert_eq!(file_name("cur"), "%63ur");
        assert_eq!(file_name(""), "%");
    }

    #[test]
    fn mbox_quoting_and_flags() {
        let raw = b"Subject: x\nStatus: RO\n\tfolded\nX-Keywords: old\n\nHi\nFrom here\n>From there\nEnd";
        let mut out = Vec::new();
        write_mbox_message(&mut out, &row(Flags::SEEN | Flags::FLAGGED | Flags::FORWARDED, "$label1"), raw).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "From ann@example.org Wed Oct  7 12:00:00 2026\nSubject: x\nStatus: RO\nX-Status: F\n\
             X-Keywords: $Forwarded $label1\n\nHi\n>From here\n>>From there\nEnd\n\n"
        );
        // No body at all.
        let mut out = Vec::new();
        write_mbox_message(&mut out, &row(Flags::empty(), ""), b"Subject: x\n").unwrap();
        assert!(out.ends_with(b"\nSubject: x\nStatus: O\n\n\n"));
    }

    #[test]
    fn whole_account() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store.sqlite")).unwrap();
        let blobs = BlobStore::open(dir.path().join("blobs"), Some(3)).unwrap();
        let folder = |name: &str, selectable| RemoteFolder {
            name: name.into(),
            delimiter: Some(".".into()),
            role: (name == "INBOX").then_some(FolderRole::Inbox),
            selectable,
            status: None,
        };
        store.sync_folder_list(&[folder("INBOX", true), folder("Lists", false), folder("Lists.a/b", true)]).unwrap();
        let inbox = store.folder_by_name("INBOX").unwrap().unwrap().id;
        let raw = b"From: ann@example.org\r\nSubject: Hi\r\nDate: Wed, 7 Oct 2026 12:00:00 +0000\r\n\r\nHello\r\n";
        let header = |uid, flags| {
            (
                RemoteHeader {
                    uid,
                    flags,
                    keywords: vec![],
                    size: 1,
                    modseq: None,
                    internal_date: None,
                    header: vec![],
                },
                parse_envelope(raw, None),
            )
        };
        store.insert_headers(inbox, &[header(1, Flags::SEEN | Flags::ANSWERED), header(2, Flags::empty())]).unwrap();
        store.set_blobs(inbox, &[(1, blobs.put(raw).unwrap())]).unwrap();

        // Read while the account is open.
        let reader = Store::open_read_only(&dir.path().join("store.sqlite")).unwrap();
        for format in [ExportFormat::Maildir, ExportFormat::Mbox] {
            let target = dir.path().join(format!("{format:?}"));
            let report = export(&reader, &blobs, format, &target, |_, _| {}).unwrap();
            assert_eq!(report, ExportReport { folders: 2, messages: 1, missing: 1 });
        }
        let maildir = dir.path().join("Maildir");
        assert!(maildir.join("Lists/a%2Fb/new").is_dir());
        let files: Vec<_> = fs::read_dir(maildir.join("INBOX/cur")).unwrap().map(|e| e.unwrap()).collect();
        assert_eq!(files.len(), 1);
        assert!(files[0].file_name().to_str().unwrap().ends_with(".tern:2,RS"));
        assert!(fs::read(files[0].path()).unwrap().ends_with(b"+0000\n\nHello\n"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(files[0].metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert!(dir.path().join("Mbox/Lists/a%2Fb.mbox").is_file());
        assert!(
            fs::read_to_string(dir.path().join("Mbox/INBOX.mbox")).unwrap().contains("\nStatus: RO\nX-Status: A\n")
        );
    }
}
