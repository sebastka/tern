//! A throwaway certificate authority, made with gpgsm itself.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use tern_pgp::smime::Gpgsm;

/// Someone with their own keyring.
pub struct Party {
    pub home: tempfile::TempDir,
}

impl Party {
    /// `None` if gpgsm isn't installed; an error if `TERN_TEST_GPGSM` is set.
    pub fn new() -> Option<Self> {
        if Command::new("gpgsm").arg("--version").output().is_err() {
            assert!(std::env::var_os("TERN_TEST_GPGSM").is_none(), "gpgsm is not installed");
            return None;
        }
        let party = Self { home: tempfile::Builder::new().prefix("tm").tempdir_in("/tmp").ok()? };
        // Answers every question: an empty passphrase, or yes. GnuPG 2.4 needs
        // it to create keys, as it ignores `%no-protection` here.
        let pinentry = party.path().join("pinentry");
        let script = format!(
            "#!/bin/sh\ntouch '{}'\necho OK\nwhile read -r line; do echo OK; [ \"$line\" = BYE ] && exit; done\n",
            party.asked().display()
        );
        std::fs::write(&pinentry, script).unwrap();
        std::fs::set_permissions(&pinentry, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        std::fs::write(party.path().join("gpg-agent.conf"), format!("pinentry-program {}\n", pinentry.display()))
            .unwrap();
        Some(party)
    }

    /// Exists once the user was asked something.
    pub fn asked(&self) -> std::path::PathBuf {
        self.path().join("asked")
    }

    pub fn path(&self) -> &Path {
        self.home.path()
    }

    pub fn gpgsm(&self) -> Gpgsm {
        Gpgsm::new("gpgsm").with_homedir(self.path())
    }

    pub fn run(&self, args: &[&str], input: &[u8]) -> Output {
        let mut child = Command::new("gpgsm")
            .arg("--homedir")
            .arg(self.path())
            .args(["--batch", "--no-tty", "--disable-dirmngr"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), input).unwrap();
        child.wait_with_output().unwrap()
    }

    /// Create a key and its certificate, import it, and return the
    /// certificate and its fingerprint. Issued by `issuer` (name, keygrip),
    /// else self-signed.
    pub fn certify(&self, name: &str, email: Option<&str>, issuer: Option<(&str, &str)>) -> (Vec<u8>, String) {
        let mut p = format!(
            "%no-protection\nKey-Type: RSA\nKey-Length: 2048\nSerial: random\nName-DN: CN={name}\n\
             Not-After: 2040-01-01\nHash-Algo: SHA256\n"
        );
        match email {
            Some(e) => p.push_str(&format!("Key-Usage: sign, encrypt\nName-Email: {e}\n")),
            None => p.push_str("Key-Usage: cert\nExtension: 2.5.29.19 c 30030101ff\n"),
        }
        if let Some((issuer, grip)) = issuer {
            p.push_str(&format!("Issuer-DN: CN={issuer}\nSigning-Key: {grip}\n"));
        }
        let out = self.run(&["--generate-key"], p.as_bytes());
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        self.import(&out.stdout);
        let field = |kind: &str, listing: &str| {
            let line = listing.lines().rfind(|l| l.starts_with(kind)).unwrap().to_owned();
            line.split(':').nth(9).unwrap().to_owned()
        };
        let listing = self.run(&["--with-colons", "--list-keys", &format!("/CN={name}")], b"");
        (out.stdout, field("fpr:", &String::from_utf8_lossy(&listing.stdout)))
    }

    pub fn import(&self, cert: &[u8]) {
        assert!(self.run(&["--import"], cert).status.success());
    }

    pub fn keygrip(&self, fingerprint: &str) -> String {
        let out = self.run(&["--with-colons", "--list-keys", fingerprint], b"");
        let text = String::from_utf8(out.stdout).unwrap();
        text.lines().find(|l| l.starts_with("grp:")).unwrap().split(':').nth(9).unwrap().to_owned()
    }

    /// Mark a root certificate as trusted.
    pub fn trust(&self, fingerprint: &str) {
        std::fs::write(self.path().join("trustlist.txt"), format!("{fingerprint} S relax\n")).unwrap();
        self.gpgconf("--reload");
    }

    fn gpgconf(&self, action: &str) {
        let _ = Command::new("gpgconf").arg("--homedir").arg(self.path()).args([action, "all"]).output();
    }
}

impl Drop for Party {
    fn drop(&mut self) {
        self.gpgconf("--kill");
    }
}

/// A CA and the people it issued certificates for, in one keyring.
#[allow(dead_code)]
pub struct Ca {
    pub ca: Vec<u8>,
    pub ca_fpr: String,
    /// Certificate and fingerprint, as given to [`ca_with`].
    pub people: Vec<(Vec<u8>, String)>,
}

#[allow(dead_code)]
pub fn ca_with(party: &Party, people: &[(&str, &str)]) -> Ca {
    let (ca, ca_fpr) = party.certify("Test CA", None, None);
    let grip = party.keygrip(&ca_fpr);
    let people = people.iter().map(|(n, e)| party.certify(n, Some(e), Some(("Test CA", &grip)))).collect();
    Ca { ca, ca_fpr, people }
}
