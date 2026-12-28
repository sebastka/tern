//! Hot reload: watch the config directory and call back after changes settle.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use notify::{RecursiveMode, Watcher};

/// Keeps the watcher alive; dropping it stops watching.
pub struct ConfigWatcher {
    _watcher: notify::RecommendedWatcher,
}

const DEBOUNCE: Duration = Duration::from_millis(400);

impl ConfigWatcher {
    /// Watch `config_dir` recursively. `on_change` runs on a background thread
    /// once no further events arrived for a short while (editors often write a
    /// file in several steps).
    pub fn spawn(config_dir: &Path, on_change: impl Fn() + Send + 'static) -> notify::Result<Self> {
        std::fs::create_dir_all(config_dir).ok();
        let (tx, rx) = mpsc::channel::<()>();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res
                && relevant(&ev.paths)
                && !matches!(ev.kind, notify::EventKind::Access(_))
            {
                let _ = tx.send(());
            }
        })?;
        watcher.watch(config_dir, RecursiveMode::Recursive)?;
        std::thread::Builder::new()
            .name("tern-config-watch".into())
            .spawn(move || {
                while rx.recv().is_ok() {
                    // Swallow the burst.
                    while rx.recv_timeout(DEBOUNCE).is_ok() {}
                    on_change();
                }
            })
            .expect("spawn config watcher thread");
        Ok(Self { _watcher: watcher })
    }
}

fn relevant(paths: &[PathBuf]) -> bool {
    // Ignore editor swap/backup files; directories (profile added) count.
    paths.iter().any(|p| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        !(name.starts_with('.') || name.ends_with('~') || name.ends_with(".swp"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (config, elsewhere) = (dir.path().join("tern"), dir.path().join("new.toml"));
        let (tx, rx) = mpsc::channel();
        let _watcher = ConfigWatcher::spawn(&config, move || tx.send(()).unwrap()).unwrap();
        let changed = || rx.recv_timeout(Duration::from_secs(10)).is_ok();
        let file = config.join("config.toml");

        std::fs::write(&file, "a").unwrap();
        assert!(changed(), "written");
        std::fs::write(&elsewhere, "b").unwrap();
        std::fs::rename(&elsewhere, &file).unwrap();
        assert!(changed(), "replaced, as many editors do");
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink("/dev/null", &file).unwrap();
        assert!(changed(), "a link, as NixOS modules make");
        std::fs::create_dir(config.join("work")).unwrap();
        assert!(changed(), "a new profile");
        std::fs::write(config.join("work/config.toml"), "c").unwrap();
        assert!(changed(), "a file in it");

        std::fs::read(config.join("work/config.toml")).unwrap();
        std::fs::write(config.join(".config.toml.swp"), "d").unwrap();
        assert!(rx.recv_timeout(DEBOUNCE * 3).is_err(), "reading and swap files don't count");
    }
}
