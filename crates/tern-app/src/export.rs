//! `tern export`: write a profile's mail to Maildir or mbox, from the local
//! store alone. Needs neither the configuration nor the network, and works
//! while Tern is running.

use std::fs;
use std::path::Path;

use tern_config::Dirs;
use tern_core::blobs::BlobStore;
use tern_core::export::{ExportFormat, ExportReport, export};
use tern_core::store::Store;

/// What to export.
#[derive(Debug, Clone)]
pub struct ExportOptions {
    /// May be left out if there is only one.
    pub profile: Option<String>,
    /// Account ids; empty for all.
    pub accounts: Vec<String>,
    pub format: ExportFormat,
}

/// Export into `target/<account>/`. `target` must be empty or not exist yet.
/// `progress` gets a line of text per folder.
pub fn export_mail(
    options: &ExportOptions,
    target: &Path,
    progress: impl FnMut(String),
) -> Result<ExportReport, String> {
    export_from(&Dirs::from_env(), options, target, progress)
}

fn export_from(
    dirs: &Dirs,
    options: &ExportOptions,
    target: &Path,
    mut progress: impl FnMut(String),
) -> Result<ExportReport, String> {
    let profiles = stores(&dirs.data.join("profiles"), |p| !stores(p, has_store).is_empty());
    let list = |names: &[String]| names.join(", ");
    let profile = match &options.profile {
        Some(p) if profiles.contains(p) => p,
        Some(p) if profiles.is_empty() => return Err(format!("no mail stored for profile {p:?}")),
        Some(p) => return Err(format!("no mail stored for profile {p:?} (there is: {})", list(&profiles))),
        None => match profiles.as_slice() {
            [] => return Err("no mail stored yet".into()),
            [one] => one,
            _ => return Err(format!("choose a profile with --profile: {}", list(&profiles))),
        },
    };
    let data = dirs.profile_data(profile);
    let mut accounts = stores(&data, has_store);
    if let Some(unknown) = options.accounts.iter().find(|a| !accounts.contains(a)) {
        return Err(format!("no mail stored for account {unknown:?} (there is: {})", list(&accounts)));
    }
    if !options.accounts.is_empty() {
        accounts.retain(|a| options.accounts.contains(a));
    }

    match fs::read_dir(target).map(|mut entries| entries.next().is_none()) {
        Ok(true) => {}
        Ok(false) => return Err(format!("{} is not empty", target.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", target.display())),
    }

    let mut total = ExportReport::default();
    for account in &accounts {
        let dir = data.join(account);
        let failed = |e: tern_core::Error| format!("{account}: {e}");
        let store = Store::open_read_only(&dir.join("store.sqlite")).map_err(failed)?;
        let blobs = BlobStore::open(dir.join("blobs"), None).map_err(|e| failed(e.into()))?;
        let report = export(&store, &blobs, options.format, &target.join(account), |folder, messages| {
            progress(format!("{account}: {folder} ({messages})"));
        })
        .map_err(failed)?;
        total.folders += report.folders;
        total.messages += report.messages;
        total.missing += report.missing;
    }
    Ok(total)
}

fn has_store(account: &Path) -> bool {
    account.join("store.sqlite").is_file()
}

/// Names of the directories in `dir` for which `is_one` holds, sorted.
fn stores(dir: &Path, is_one: impl Fn(&Path) -> bool) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| is_one(&e.path()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooses_and_refuses() {
        let root = tempfile::tempdir().unwrap();
        let dirs = Dirs::rooted(root.path());
        let run = |profile: Option<&str>, accounts: &[&str], target: &str| {
            let o = ExportOptions {
                profile: profile.map(str::to_owned),
                accounts: accounts.iter().map(|a| (*a).to_owned()).collect(),
                format: ExportFormat::Maildir,
            };
            export_from(&dirs, &o, &root.path().join(target), |_| {})
        };
        assert!(run(None, &[], "a").unwrap_err().contains("no mail stored yet"));
        for (profile, account) in [("home", "one"), ("home", "two"), ("work", "one")] {
            let store = Store::open(&dirs.profile_data(profile).join(account).join("store.sqlite")).unwrap();
            store.create_folder_local("INBOX", None).unwrap();
        }
        assert!(run(None, &[], "a").unwrap_err().ends_with("--profile: home, work"));
        assert!(run(Some("../home"), &[], "a").is_err());
        assert!(run(Some("home"), &["three"], "a").unwrap_err().contains("one, two"));
        assert!(!root.path().join("a").exists());

        assert_eq!(run(Some("home"), &[], "a").unwrap().folders, 2);
        assert!(root.path().join("a/two/INBOX/cur").is_dir());
        assert!(run(Some("home"), &[], "a").unwrap_err().contains("not empty"));
        assert_eq!(run(Some("home"), &["two"], "b").unwrap().folders, 1);
        assert!(!root.path().join("b/one").exists());
    }
}
