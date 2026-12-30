# Tern — Implementation Decisions

Decisions taken while implementing [ARCHITECTURE.md](ARCHITECTURE.md). The
architecture document stays the source of truth for the big picture; this
file records the smaller choices made along the way, and the places where
the implementation deliberately does less than the architecture describes
(yet). Newest decisions are added at the end of each section.

---

## Build and toolchain

- **Rust edition 2024, MSRV 1.98**, which `mail-parser` 1 needs. *Changed:* first 1.89, for `std::fs::File::try_lock` (used for the profile lock instead of the `fs4` crate) and let-chains.
- **Workspace dependencies** are declared once in the root `Cargo.toml`.
- **TLS crypto provider: `aws-lc-rs`**, for rustls and lettre, chosen in one place (`tern_imap::crypto_provider`). It prefers the post-quantum key exchange X25519MLKEM768, so recorded traffic stays safe from later quantum computers when the server supports it too. *Changed:* first `ring`, because it builds without CMake; rustls deprecated that provider in 0.23.48 for having no post-quantum key exchange.
- **Development environment:** `nix develop` (the flake's dev shell) has Rust,
  CMake, Ninja, Corrosion, Qt and libcanberra; the CMake build and
  `cargo test` run in it.
- **Test servers**: `testenv/compose.yaml` runs Dovecot 2.4 (IMAP, with
  every extension we use), Stalwart (JMAP) and Mailpit (SMTP sink) on loopback. Integration
  tests are skipped unless `TERN_TEST_IMAP` / `TERN_TEST_JMAP` / `TERN_TEST_SMTP` /
  `TERN_TEST_SIEVE` / `TERN_TEST_MAILPIT_API` are set, so `cargo test` works anywhere.

- **GitHub (public repo, `sebastka/tern`):**
  - **CI** (`ci.yaml`) on every push to master and every PR:
    - fmt, clippy `-D warnings` and all tests, including the live
      Dovecot/Stalwart/Mailpit and gpg tests, natively on x86_64 and arm64 runners
    - an MSRV check (`cargo check` with `rust-version`)
    - the Qt build (Debug, warnings as errors) in the flake's dev shell
    - `nix build` and `nix flake check` on x86_64 and aarch64; on master
      pushes the same jobs export and attest the closure for `rc.yaml`
    - cargo-deny for advisories, bans, licenses and sources
    - yamllint (strict, `.yamllint.yaml`) on every YAML file, installed from `.github/yamllint/requirements.txt` with hashes; Renovate updates it from `requirements.in`
  - **Release candidates** (`rc.yaml`): after CI passes on a master push,
    the closures CI built and tested are published, without building again,
    as a pre-release `v<version>-rc-<UTC yyyymmdd.hhmm of the commit>-<short hash>`.
    Each carries Tern's whole runtime closure per architecture
    (`nix-store --export`, zstd, about 430 MiB), its store path, SHA256SUMS
    and a build provenance attestation. The 10 newest candidates are kept,
    plus the promoted one.
    - A closure, not a binary: a Nix-built Tern references its dependencies by
      store path. Importing it reuses everything; a configuration building
      Tern itself only reuses it with the same nixpkgs as `flake.lock`.
  - **Promotion** (`promote.yaml`, run by hand): copies a candidate's files
    to the `stable` release (fixed download URLs) and moves the `stable` tag
    to its commit (`github:sebastka/tern/stable`).
  - **Final releases** (`release.yaml`) on `v*` tags other than candidates:
    the flake is built for both architectures and a GitHub release with
    generated notes is published. The tag must match the version in
    Cargo.toml.
- **Workflow hygiene:** every action is pinned to a full commit SHA with the
  version in a comment (`@<sha> # v7.0.1`), which Renovate updates. x86
  jobs run on `ubuntu-latest`. arm64 jobs use `ubuntu-24.04-arm`, because
  GitHub has no "latest" label for arm64 runners. `dtolnay/rust-toolchain`
  has no releases, so it is pinned to a commit of `master` with an explicit
  `toolchain:` input.
- **Container images are pinned by digest**, with the tag kept for reading:
  the test servers in `testenv/compose.yaml` (Dovecot, Mailpit), updated by
  Renovate like the rest.
- **Renovate** (`renovate.json5`), not Dependabot: one tool for Cargo,
  GitHub Actions, container images and `flake.lock` (Dependabot has no Nix
  support). *Changed:* Dependabot plus a monthly `update-flake-lock` workflow
  came first.
  - Everything but majors merges itself once the required checks pass. *Changed:* that includes 0.x minor bumps in Cargo (0.40 -> 0.41), which may be breaking and first counted as majors. Each has its own pull request, and the checks decide.
  - Fresh releases wait 3 days; security fixes come at any time.
  - Cargo updates go to `Cargo.lock` with the exact version (`rangeStrategy: "update-lockfile"`). With `bump`, Cargo picked the newest release, which could be younger than 3 days, and Renovate then refused its own update.
  - Updates arrive at any time, grouped: Rust crates, Actions, container images, plus lock-file maintenance for `Cargo.lock` and `flake.lock`. *Changed:* first only at night, but the hosted app chooses when it runs and never did so in those hours: no update was proposed for a month.
- **Nix only:** Tern is built and distributed as a Nix flake. *Changed:*
  RPM (Fedora 44) and .deb (Debian 13) packages, with their CI builds, came
  first and were dropped: only the flake is used.
- **Nix:** `flake.nix` with `packaging/nix/package.nix` (Cargo deps via
  `importCargoLock`, Corrosion from nixpkgs, `wrapQtAppsHook`; gpg added to
  the wrapper's PATH).
  - It follows a **stable NixOS release** (`nixos-26.11`), not unstable:
    there are only fixes between lock updates, and it shares Qt/WebEngine
    with most NixOS systems. 26.11 has Rust 1.99 and Qt 6.12, well above
    the minimums.
  - Renovate's lock updates stay on that release branch; switching to the
    next release (27.05) is a manual one-line change.
  - **The third-party crates are a derivation of their own** (`tern.cargoArtifacts`): they are compiled from the manifests and `Cargo.lock` alone, through the same CMake and Corrosion call, and Tern's build starts from the result. A commit then compiles only Tern's own crates and the C++. It relies on both builds having the same environment and paths, so it is made with `overrideAttrs` from the package itself.
  - **CI keeps them between runs** in GitHub's cache, as a Nix binary cache with the vendored sources, under a key that is the derivation's output path: it changes exactly when they must be built again. The Qt job caches its cargo directory in the same way, keyed by the manifests and lock files.
- **Licenses of dependencies:** all permissive, except `cssparser` and
  `dtoa-short` (MPL-2.0, file-level copyleft, from ammonia). These are
  compatible with distributing Tern under MIT OR Apache-2.0.

## Configuration (`tern-config`)

- **Strict parsing:** every config struct uses `deny_unknown_fields`, so a typo
  is an error instead of a silently ignored setting. All problems in all
  files are reported together.
- **Account id = account file stem** (`accounts/posteo.toml` → `posteo`). It
  names the data directory, so ids are limited to `[A-Za-z0-9._-]`.
- **Password sources** are `password.command` or `password.keyring` (exactly
  one). A plaintext `password = "..."` fails to parse.
- **Keyring lookup syntax:** `password.keyring` is either `key=value` pairs
  separated by whitespace, the same as `secret-tool lookup`
  (`"service=mail account=work"`), or one bare word `x`, which is shorthand
  for `service=tern entry=x`. Locked items are unlocked through the Secret
  Service prompt.
- **`[oauth2]` replaces both passwords;** a mix is an error. No client id is shipped: Tern isn't registered with any provider, and borrowing another program's id would break their terms. Microsoft clients must not send a secret, Google's desktop clients get one, so `client_secret` is optional and given like a password. Addresses must be `https`, except on loopback.
- **Extra settings not in the architecture example:**
  - `tern.toml`: `[ui] prefer_plain_text`, `[ui] threaded`,
    `[gpg] program`, `[gpg] wkd_lookup`.
  - `profile.toml`: `display_name`, `[pgp]` (defaults for all accounts),
    `[store] compress` / `compression_level`,
    `[remote_content] allow_senders` (exact addresses or `@domain`).
  - account: `[smtp] save_to_sent` (default true), `[sync] idle_folders`,
    `[sync] poll_interval_secs` (default 300, minimum 30),
    `[sync] exclude_folders`.
  - Ports default to 993/143 (IMAP) and 465/587 (SMTP) depending on `tls`.
- **`tls = "insecure-plaintext"`** exists for local test servers only, and
  validation rejects it for any host other than localhost or a loopback IP.
- **Hot reload** watches the whole config directory with `notify`, debounced
  by 400 ms. Accounts whose configuration did not change keep running; changed
  accounts are restarted. If the new config is invalid, the old one stays
  active and the issues are sent to the UI.

## Storage (`tern-core`)

- **One SQLite file per account** (`store.sqlite`), WAL mode, one connection
  behind a mutex. Transactions are short (≤ 250 headers), so UI reads are
  never blocked for long. Schema versioning uses `PRAGMA user_version`.
- **Blob durability:** blobs are written without fsync, then one `syncfs(2)`
  per batch (25 bodies) flushes them, and only after that is the SQLite
  transaction that references them committed. This is the "fsync once per
  batch" of §8.
- **Local copies without a UID** (offline move, sent copy waiting for
  upload) have `uid = NULL`. When the server later reports a message with the
  same Message-ID in that folder, the row is *adopted* (it gets the UID)
  instead of being duplicated. COPYUID/APPENDUID set the UID directly when
  the server supports UIDPLUS.
- **`local_change` flag** on message rows: while a queued op touches a
  message, flag updates from the server are not applied to it. Server-wins
  takes over again after the op has been replayed or dropped.
- **FTS5** external-content table over subject / from / to, kept in sync by
  triggers. User input is turned into quoted prefix terms, so FTS syntax
  can't be injected.
- **Blob GC** runs 2 minutes after the profile opens and deletes unreferenced
  blobs older than 7 days.
  - Storing a blob that exists already sets its modification time to now, under a lock shared with GC's check-and-delete. Otherwise a message moved by another client could lose its file: its old blob is unreferenced until the new row is committed, and GC may have read the references just before.
  - A referenced blob without a file (found by GC or when opening the message) is marked as not downloaded, so the next sync fetches it again.

## Sync engine and offline queue

- **Membership check:** if UIDVALIDITY, EXISTS and UIDNEXT are all
  unchanged, nothing was added or expunged and the UID listing is skipped.
  Otherwise `UID SEARCH ALL` is diffed against the local UIDs.
- **QRESYNC is not used,** and not planned: flags use CONDSTORE `CHANGEDSINCE`, and
  expunges use the UID diff above. QRESYNC (`VANISHED`) would save the
  diff on very large folders; `async-imap` has no support for it.
- **`LIST-STATUS`:** the folder list brings UIDVALIDITY, UIDNEXT, MESSAGES and HIGHESTMODSEQ of every folder. If they all equal the local state, the folder isn't selected. Without `CONDSTORE` every folder is still selected, because flag changes wouldn't show. async-imap has no API for it; the answers are read with its lower-level functions.
- **`COMPRESS=DEFLATE`** is used on the sync connection, not on the IDLE ones, which are silent. Compression and encrypted connections together can leak secrets if an attacker can mix their text with a secret (CRIME); passwords and tokens are sent before compression starts.
- **An extension the server announces but refuses** isn't tried again by that connection's backend; the sync goes on without it.
- **Not used yet:** `ESEARCH`.
- **Headers first, newest first:** header batches go from the highest UID
  down, so the newest mail appears first. Bodies are downloaded after all
  folders are indexed.
- **Ops reference folders by name**, not by local id, so they survive
  folder-table changes.
- **Replay policy:** stop at the first network error so that ordering is kept.
  Any other failure is retried up to 5 times. A NO response drops the op
  immediately, and the UI is told what was given up.
- **Delete** = move to the Trash role folder. Inside Trash (or when there is
  none) it expunges with UID EXPUNGE.
- **Without MOVE or UIDPLUS** a move is UID COPY + `\Deleted`. A plain
  EXPUNGE would also remove messages that other clients have marked
  `\Deleted`, so it is not sent; the originals stay marked until something
  else expunges them. Messages flagged `\Deleted` are hidden from lists,
  counts and search. An explicit permanent delete (from Trash) on such
  a server does send a plain EXPUNGE.
- **Ops carry the folder's UIDVALIDITY** they were queued under. If it changed
  on the server before replay, the op is dropped instead of applied to the
  wrong messages (UIDs are reassigned on a reset).
- **Dropped ops are undone locally:** flag ops clear the folder's
  HIGHESTMODSEQ so the next sync fetches all flags (server wins). Moves and
  appends delete their local placeholder; the next sync brings back the
  server's copy.
- **`local_change` is a counter** of queued ops per message, so two pending
  ops on one message can't release each other's protection.
- **Known limitations:** flags changed on a message that was moved offline and
  has no UID yet are lost (server wins) once the moved copy is adopted. The
  local change and its queued op are two SQLite transactions, so a crash
  between them can leave a local-only change.
- **Threading limits:** only the last 50 References of a message are used, and
  the tree is walked iteratively, so hostile mail can neither slow nor crash
  the list.

## IMAP backend (`tern-imap`)

- **async-imap 0.12** (tokio) rather than imap-next: mature enough, and IDLE
  and CONDSTORE are supported. MOVE and APPEND are sent as raw commands so
  that the COPYUID/APPENDUID response codes can be read, because the
  library's helpers discard them.
- **Lazy connection with automatic reconnect:** any connection or protocol
  error drops the session, and the next call reconnects. Every command has a
  120 s timeout.
- **Modified UTF-7** mailbox names are converted only at the wire boundary;
  everything above uses UTF-8.
- **Folder-taking methods select the folder themselves** when needed
  (`ensure_selected`) instead of relying on the caller.
- **One IDLE connection per watched folder** (INBOX plus
  `sync.idle_folders`), separate from the "work" connection. IDLE only wakes
  the worker and is restarted every 25 minutes.

- **ManageSieve (`sieve.rs`)** lives here because it shares the transport and the credentials, not because it is IMAP. It is written by hand: the protocol is small.
  - Data the server sent before the TLS handshake ends the connection: it could come from an attacker.
  - Scripts and SASL answers are sent as literals. Quoted strings end at 1024 bytes, and access tokens can be longer.
  - A script that isn't UTF-8 can't be opened, because saving it would damage it.

## JMAP backend (`tern-jmap`)

- **Requests are written by hand** on top of `reqwest` and `serde_json`, instead of with the `jmap-client` crate: about ten methods are needed, several of them in one request with references between them, and the login must only go to addresses Tern has checked. HTTP/1.1 only; `ureq`, which fetches avatars, can't be interrupted while it waits for events.
- **Message numbers (`mirror.rs`):** `jmap.sqlite` maps message ids to UIDs per mailbox. It is a file of its own, not a part of `store.sqlite`, so the store stays the same for both protocols. A lost, damaged or foreign table (other server or account) gives the mailboxes new random UIDVALIDITYs, which makes the engine index them again.
- **One request per sync when nothing happened:** `Email/changes`, the messages it names and the mailbox list travel together. The answer updates the change counters of the mailboxes concerned, and the engine skips the others.
- **First sync:** the state is asked for before the list, so changes during the listing aren't missed. The list is paged by the last message (`anchor`), not by position, because positions shift when messages are deleted. When the server can't tell what changed since the last time, everything is listed and compared; the numbers stay. A known id with another size or arrival time is another message (a server that was set up anew starts its ids over) and gets a new number.
- **Deleting** looks at which mailboxes the message is in now and only then takes it out or destroys it, on the condition that nothing changed in between (`ifInState`). Otherwise a message just moved by another client could be destroyed.
- **Sending** imports the message as a draft and submits it in the same request; the server moves it to Sent once it accepted it. A copy therefore never looks sent when it wasn't. When an attempt fails without an answer, the next one first looks for the message among the newest in Sent and Drafts, so it isn't sent twice. (Stalwart doesn't find Message-IDs through searches and doesn't say so.)
- **Addresses from the server** (session, API, uploads, downloads, events, redirects) must be `https://`. `http://` is only accepted on loopback, and only if the configured address is, too.
- **Names:** `/` separates folder levels; a `/` inside a JMAP mailbox name is shown as `∕` (U+2215).
- **Not used:** server-side threads (Tern threads by itself, the same way for both protocols), WebSocket, Sieve over JMAP (RFC 9661), and other accounts shared with the user.
- **Limitation:** a server restored from a backup may accept a state it never gave out and answer that nothing changed. Deleting `jmap.sqlite` while Tern is closed makes it start over.

## Sending (`tern-smtp`)

- **Hand-written MIME writer** instead of `mail-builder`: PGP/MIME needs
  the exact bytes of the signed part, and all generated parts are 7-bit
  (quoted-printable text, base64 attachments) with CRLF line endings, so
  signatures survive any transport. Plain text is `format=flowed`. Headers
  use RFC 2047 and filenames RFC 2231.
- **Outbox:** `outbox/<id>.eml` plus a `<id>.json` sidecar holding the SMTP
  envelope (Bcc is only in the envelope) and the retry state. Both files are
  written atomically with fsync. Permanent failures (5xx, bad address) are
  not retried; the message opens in a composer again (see Drafts).
- **After sending:** the copy goes to the Sent role folder through the normal
  offline queue (an Append op), and the original of a reply gets
  `\Answered`.
- **Forward** attaches the original as `message/rfc822` and quotes its text
  inline.

## OpenPGP (`tern-pgp`)

- The signature files for `--verify` are written to a temp file (they aren't
  secret). Plaintext only ever goes through pipes.
- **Encrypting adds the sender's own key** as a normal recipient, so the
  Sent copy stays readable. **Bcc recipients are hidden recipients**
  (`--hidden-recipient`), so To/Cc can't see their key ids.
- **`--trust-model always` when encrypting:** the fingerprints come from
  `resolve_recipients` (exact address match in the user's own keyring, key
  usable for encryption). Without it, gpg in batch mode refuses every key the
  user hasn't certified, which is most of them. Signature *display* still
  uses the keyring's trust (see below).
- **Recipient keys** must be usable for encryption (`E` capability, not
  expired or revoked). With `gpg.wkd_lookup = true`, `--locate-keys` is used
  instead of `--list-keys`.
- **Trust:** a signature only shows as "good" with full or ultimate trust;
  otherwise it shows as a warning that names the fingerprint.
- **Replying to an encrypted message** pre-selects encryption, even for an
  account without `[pgp]` settings (the quoted text was decrypted).
- **Inline PGP** (read only) covers only the text part, so when a message
  uses it, the HTML alternative is not shown. Otherwise a "good signature"
  badge could appear over HTML that nobody signed.
- **Encrypted subject (RFC 9788, `hp="cipher"`):** the encrypted part repeats the header fields, and the subject outside is `[...]`. The older `protected-headers="v1"` is written and read too, for other clients.
  - Only the subject is read from inside, and only from an encrypted message that marks it as protected. Addresses shown are always those the servers saw, so an encrypted message can't show a different sender.
  - `encrypt_subject = false` doesn't apply to replies to encrypted mail, which would repeat a subject that was hidden, nor to encrypted drafts.
  - *Changed:* subjects are decrypted in the background, at start and when mail arrives, not only when a message is opened (`decrypt_subjects`, on by default). One message at a time, newest first, not in Junk. A key that can't be used (dialog cancelled, card missing) is not tried again until the user opens an encrypted message, so there is one dialog, not one per message. A message for somebody else's key is skipped. gpgsm doesn't tell the two apart, so any S/MIME failure counts as the first.
  - Learnt subjects are kept in memory by blob, never in SQLite. The outbox index is in clear too: it says "encrypted message".
  - No copy of the subject is added to the text for clients without support ("legacy display"): it would show twice elsewhere.

## S/MIME (`tern-pgp::smime`)

- **No questions and no network while reading.** `gpgsm --verify` asks through pinentry whether to trust an unknown root certificate, even with `--batch`, and fetches revocation lists from an address in the sender's certificate (a read receipt for the sender). So everything except signing and decrypting runs with `--pinentry-mode error`, and everything with `--disable-dirmngr --disable-crl-checks` unless `gpgsm.crl_checks` is on.
- **Never `--pinentry-mode loopback`:** `gpgsm` then marks unknown root certificates as trusted without asking (seen with 2.5.25). The tests use `error`, too.
- **The certificate must be for the sender.** With OpenPGP, the user certifies keys. With S/MIME, a certificate from any trusted authority is valid, so a valid signature alone would let anybody with a certificate write as somebody else.
- **Certificates in the keyring mean nothing:** `gpgsm` stores those of every message it verifies. Recipients are looked up `--with-validation`, only trusted ones count, and `gpgsm` checks again when encrypting (no equivalent of `--trust-model always`). Of several, the newest is used.
- **Always AES-256-CBC when sending.** `gpgsm` 2.5 prefers GCM, but writes the bare nonce where RFC 5084 has a structure (`GCMParameters`), so OpenSSL can't read it, and `gpgsm` fails on correct GCM messages ("error getting IV"). Checked with OpenSSL 3.5 in both directions; CBC works. Worth switching once `gpgsm` is fixed. Until then, sign what you encrypt: only that reveals changes.
- **Success of decryption is the exit code:** `DECRYPTION_OKAY` is missing for GCM. Changing any byte of the ciphertext or the tag gives an error.
- **Malleable encryption (`EnvelopedData`, CBC) and "EFAIL":** remote content isn't loaded, not even for `allow_senders`. A good signature *inside* lifts this. One around the encrypted part doesn't, and isn't shown: somebody could change the ciphertext and sign it as themselves.
- **The kind of a CMS object is read from its first bytes,** since `smime-type` is optional. The message list only has the header: it shows the lock for everything not marked as `signed-data`.
- **Bcc is refused with encryption:** CMS names every recipient's certificate, and there is no hidden recipient as in OpenPGP. Sending separate copies would be the alternative; not done yet.
- **`encrypt_subject` is off by default,** unlike for OpenPGP: S/MIME is mostly used with Outlook, which shows `[...]`. Replies to encrypted mail still protect the subject.
- **Which method a new message uses:** what the original used, for replies; else OpenPGP, unless the account has only `[smime]` or gets `[pgp]` from the profile. Stored drafts are encrypted with the message's method if there is a key for it, else with the other.
- **Tests** create their own authority with `gpgsm` alone, so no secret key is in the repository. They are skipped without `gpgsm`, but fail if `TERN_TEST_GPGSM` is set, as in CI.

## Autocrypt (`tern-autocrypt`, `tern-app::autocrypt`)

- **Opt-in:** it adds a header of about 1 KB to every message and changes which mail is encrypted.
- **Keys of others never enter the GnuPG keyring.** They are unverified, and other programs use the keyring too. `gpg` gets them as a file (`--recipient-file`, or an extra `--keyring` for checking a signature).
- **Order of keys:** keyring, WKD, Autocrypt, gossip. What the user chose comes before what came by mail.
- **A header only counts** if there is exactly one, its address is the only one in From, and the message isn't in Junk or Drafts. Only what the specification calls the effective date moves a key forward, so old mail that is downloaded later doesn't replace a newer key.
- **Gossip** (keys of the other recipients, inside encrypted mail) is only taken for addresses in To, Cc and Reply-To, and only used if there is nothing better. The composer asks before sending with such a key, or with one whose owner has since written without Autocrypt for more than 35 days.
- **Encrypting signs as well,** as the specification asks. Without Autocrypt, `sign_by_default` still decides.
- **Keys created by Tern have no passphrase:** the specification's setup messages expect that, and a passphrase the user never types is soon forgotten. The dialog says that a backup is needed.
- **`gpg --quick-generate-key … default default never`** is the only way to get a signing key with an encryption subkey in one step; naming the algorithms leaves the subkey out.
- **The setup code is shown once and stored nowhere.** Importing checks that the message is from and to the account itself, and the user types in the code, so a mail can't plant a key.

## Hostile mail and broken servers

- **Only a tagged OK is a success.** async-imap's helpers for SEARCH, FETCH, STORE and EXPUNGE end quietly at any tagged answer and when the connection breaks, which looked like an empty folder and removed the local copies. `tern-imap` reads the answers itself. In addition, an empty list of folders, or of messages in a folder that should have some, is an error.
- **Nothing that only exists here is deleted:** a folder missing on the server stays while messages wait to be uploaded to it, and a sent message the server refuses to store stays in the local folder.
- **A login failure stops the queue** without counting as a failure of what is queued.
- **Time limits are for silence, not for duration:** a slow line may take hours for a large message.
- **An upload is not repeated blindly:** if the connection broke during an earlier attempt, Tern looks for the Message-ID among the newest 100 messages first.
- **Limits on nesting:** parentheses in IMAP answers (200), parts and messages inside each other (63, by mail-parser), HTML elements (500) and quotes (50). The parsers are recursive, or take time that grows with the square of the depth; a stack overflow can't be caught. HTML nested deeper is shown as text. *Changed:* mail-parser 0.11 had no limit, and a deeply nested message ended the process; `tern_core::headers::parse_message` refused those (200). Now they open, and what is nested deeper is one attachment.
- **Text from mail is never decoded twice,** and `mime::format_address` removes control characters as the last step: a name encoded twice could otherwise add header fields to a reply.
- **Characters that reorder text** (U+202A–202E, U+2066–2069) and control characters are removed from subjects, names and file names, so `invoice\u202Efdp.exe` can't look like a PDF.
- **Qt takes text for HTML if it looks like it:** labels with text from mail use `Qt::PlainText`; tooltips and message boxes go through `literal()`.
- **`async_imap` never logs below `info`,** whatever `TERN_LOG` says: its trace output has the password.
- **Data, state and cache directories are 0700.**

## Rendering policy (`tern-app::render`)

- **ammonia keeps `<style>` and `style=`:** most HTML mail is unreadable
  without them, and CSS can't run code. Remote loads from CSS are still
  stopped by the CSP and by the web view's request interceptor.
- **Every document has a CSP** (`default-src 'none'`, images/styles only from
  `tern-msg:` and `data:`, plus `http:`/`https:` when remote content is
  allowed). This is defense in depth on top of the frontend's interceptor.
- **URLs:** `tern-msg:/<account>/<message-id>/html`, `/text` and `/cid/<cid>`.
  `cid:` references are rewritten to the last form while sanitizing.
- **Plain text is also rendered as an HTML document** (escaped, links made
  clickable, quote levels colored, follows light/dark), so both views use the
  same web view and scheme.
- **Signed parts are split by hand** (RFC 2046 boundary scanning) to get the
  exact signed bytes, canonicalized to CRLF before verification.
- **Rendered messages are cached in memory** (the last 8). Attachments and
  `cid:` parts are served from this cache, so decrypted content is never
  written anywhere.

## Full-text search (`tern-app::search`)

- **Subject, people and text in one field:** the words of a query may be spread over them. Words match by their beginning, without case or accents, as in the SQLite index of the headers, which still covers messages that aren't downloaded yet.
- **The index only returns 64-bit prefixes of blob hashes**, from a fast field; the store turns them into messages. Folders, flags and dates stay in SQLite only.
- **Updated after each sync** by comparing the blobs the store refers to with those in the index, so it can't drift. The writer (and its lock) only exists during an update.
- **HTML is reduced to words** with `mail-parser`, not `html2text`: layout doesn't matter, and hidden text (head, styles) is left out.
- **Results from all folders** leave out copies in "All Mail" and "Starred" (Gmail) when the message is found in another folder too.

## Application facade (`tern-app`)

- **One current message list per `App`** (`open_list` + `list_rows(offset,
  count)`). The threaded view is JWZ flattened into rows with a depth, so it
  is still a windowed list. Search results use the same list (flat,
  newest first).
- **Coarse list updates for now:** changes produce `ListChanged { count }`
  (a model reset), coalesced by a 250 ms ticker. The frontend restores the
  selection by key (`list_index_of`). Fine-grained inserted/removed ranges
  are a later optimization.
- **JWZ without subject grouping:** unrelated messages that share a subject
  are not merged.
- **Account status** is reported as Connecting / Syncing / Online / Offline /
  Error. "Online" is only reported after a full sync completes. Offline
  retries back off from 30 s to 10 min. Authentication and password-command
  failures wait for a manual sync (or one hour), so `pass`/pinentry prompts
  don't repeat endlessly.
- **Passwords are resolved once per account run** and kept in memory. SMTP
  reuses the IMAP password when both use the same source.
- **OAuth2 (`oauth.rs`):** authorization code with PKCE and a random `state`; the browser returns to a listener on the loopback interface that only lives during the sign-in (RFC 8252). Requests without the right `state` are ignored.
  - Google advises `127.0.0.1` in the redirect address; Microsoft ignores the port only for `localhost`, where Tern also listens on `::1`.
  - Access tokens stay in memory and are renewed 2 minutes before they expire. A token refused by the server is renewed once. Microsoft replaces the refresh token each time, so the new one is stored at once.
  - The keyring entry is found by profile, account, user, client id and token address: after a change of provider, a token never goes to the wrong one.
  - A refused token leaves mail in the outbox and never reopens it as rejected. The account state is `SignIn`, and its IDLE connections wait for the sign-in.
- **Single instance:** the profile lock file plus the D-Bus name
  `fr.karlsen.Tern.p_<profile>` with a `Raise(activation_token)` method on
  `/fr/karlsen/Tern` (interface `fr.karlsen.Tern1`). The XDG activation
  token is passed along so the Wayland compositor lets the window take focus.
  `fr.karlsen.Tern` is the final id; renaming it would break default-application settings, taskbar pins and running instances.
- **Logs:** daily rotated files in `$XDG_STATE_HOME/tern/logs/`, 7 kept.
  `TERN_LOG` sets the filter and `TERN_LOG_STDERR=1` mirrors to stderr. The
  last used profile is stored in `$XDG_STATE_HOME/tern/last_profile`.
- **Outbox safety:** a message is removed from the outbox as soon as SMTP has
  accepted it. Filing the Sent copy and setting `\Answered` is best effort,
  so a failure there can never cause the message to be sent twice. SMTP
  problems are reported but don't stop IMAP sync.
- **Sending is a two-step handshake:** `send()` returns a request id, and
  `DraftQueued { request, error }` tells the composer whether the message
  could be built (addresses, keys, attachments) and queued. The composer
  hides while it waits, and comes back with the error so no text is lost.
  `SendResult` later reports the SMTP outcome.
- **Account unread badge:** the sum over the account's folders, without Drafts, Sent, Trash and Junk (nothing there waits to be read) and without `\All` and `\Flagged` (they show messages of other folders again).
- **Postponed:** tantivy body index (§13), server-side SEARCH fallback,
  `mailto:` handling from other applications.

- **Server filters (`sieve.rs`):** every action opens a connection of its own, since the editor may stay open for hours. ManageSieve has no versions, so before saving, the script on the server is compared with the one that was opened; if it differs, the user decides.
- **Passwords** are kept per source for as long as they work, so IMAP, JMAP, SMTP and Sieve with the same `password.command` ask once. A refused login forgets them.
- **Snippets for cards (`snippet.rs`):** the first 200 characters, in a `snippets` table of the store, by blob. Only built while cards are on, newest first. The table is no change of the schema version: older versions ignore it, and it can be built again. Encrypted mail gets no snippet, not even after it was opened. New snippets arrive as `RowsChanged`, which repaints the rows without resetting the list.
- **Week start:** only the frontend knows the locale and passes the day on (`set_week_start`). Qt takes it from `LC_TIME`: with `LANG=en_US` and `LC_TIME=fr_FR`, the week starts on Monday.
- **Export (`tern-core::export`)** reads the store and nothing else, so it works without a configuration, and next to a running Tern (SQLite in WAL mode, one read transaction per account).
  - The target must be empty: merging into an earlier export would keep deleted messages and duplicate moved ones.
  - Nested directories instead of Maildir++ (`.Lists.rust`): folder names may contain dots.
  - mboxrd, the variant whose `>From ` quoting can be undone exactly. `Status`, `X-Status` and `X-Keywords` carry the flags; fields of these names already in the message are dropped, and so is `Content-Length`.
  - Files are only readable by the user, and Maildir files get the message's date.

## Drafts (`tern-app::drafts`)

- **Two kinds of copy:** an autosave file per open composer (`drafts/<id>.json`, 3 s after a change), and, when the user saves, a message in the Drafts folder. Autosaving to the server would upload and expunge a message every few seconds.
- **Autosave files hold the composer's fields only.** Files are referenced by path, and attachments of a reopened draft by content hash and the blob they came from, so autosaving stays cheap with large attachments. Files left by a crash open in a composer again at the next start.
- **Never in clear if it may be sent encrypted:** with Encrypt on, `encrypt_when_possible` (recipients may still be missing), or a quote of decrypted mail, both copies are encrypted to the account's own key. Without a key, autosaving and saving are refused with a reason. Attachments of a reopened draft stay in memory (`tern-attachment:` entries) for the same reason.
- **Saved drafts are ordinary messages:** Bcc is included, and the HTML version too for Markdown and HTML. `X-Tern-Draft` keeps the editor mode and the PGP choices; half-typed addresses go to `X-Tern-To`/`-Cc`/`-Bcc`. None of these fields are in sent mail. The text part isn't `format=flowed`, so it comes back exactly as typed. A message can never name local files to attach.
- **Saving replaces the previous version** by appending the new one and then expunging the old one (not through Trash). If the old version is still waiting for its upload, the upload is cancelled.
- **A draft the server refuses to store** (over quota, for example) is written to an autosave file and opened in a composer again: its local copy would otherwise be the only one, and dropped with the queued upload.
- **No Drafts folder on the server:** `Drafts` is created next to the Sent folder.
- **Late autosaves are discarded:** they run in the background and carry a number, so one that finishes after the message was sent or closed can't bring it back.
- **Mail the SMTP server rejects for good** opens in a composer again, from the outbox copy (with Bcc from the envelope and the settings kept in `draft_state`), since sending already removed the draft. Exception: a message encrypted without a key of the sender's own can't be opened and stays in the outbox, marked `failed`.
- **The version to replace is recognized by its content,** not only by its local id: SQLite reuses ids, and another client may have replaced the draft meanwhile. Queue ids are never reused while Tern runs, because a cancelled upload may still be in progress. Without UIDPLUS the uploaded copy is found by Message-ID (`ExpungeCopy`).
- **Attachments keep their exact bytes:** they are what `decoded()` gives, not `text()`, which converts to UTF-8. This also applies to saving attachments of received mail.
- **What counts as an attachment** is mostly what RFC 8621 says (mail-parser's lists), with two exceptions. Pictures between the texts are listed unless the HTML shows them, because Tern doesn't show them in place; so is any part the rules leave out. And an HTML version with a file name is shown, not attached.
- **Known limitation:** closing Tern right after saving a draft leaves the upload for the next start.
- **Quitting:** composers are hidden while they send or save, but Qt's rule for quitting only looks at visible windows. Tern replaces it (`quitWithLastWindow`): it stays until hidden composers are done, and up to 30 s for a message to be sent.

## Composing formats, signatures, archiving

- **Three editor modes** (ARCHITECTURE.md §10 updated): plain, Markdown, HTML.
  `[compose] format` in tern.toml, profile.toml or the account file; the
  most specific wins. Conversions between modes run in Rust
  (`tern-app::format`):
  - Markdown → HTML: pulldown-cmark, then ammonia.
  - HTML → Markdown: htmd.
  - HTML → text: html2text.
  - Plain → Markdown: escaping plus hard breaks.
  - Plain → HTML: escaping, links, quote levels as nested blockquotes.
  Going from HTML to plain text asks first, since formatting is lost.
- **Markdown is sent as multipart/alternative** with the Markdown source as
  the text/plain part (readable as is) and the rendered HTML.
- **Departures from strict CommonMark**, because this is email:
  - A line break is a line break (soft breaks become `<br>`), as in GitHub
    comments.
  - Bare URLs become links (not inside links or code).
  - A `-- ` line stays a signature separator; CommonMark would turn the line
    above it into a heading.
- **HTML mode** uses `QTextEdit`. Its HTML is cleaned in Rust before sending:
  inline styles are kept; scripts, `<style>` blocks and non-http(s)/data
  URLs are removed. The HTML part is a complete document with a small
  stylesheet.
- **Signatures:** `[compose] signature = "<file>"`, a path relative to
  `~/.config/tern/` (`~/` is allowed) and at most 64 KiB, in profile.toml or
  the account file. The extension decides the type (.txt, .md, .html), and
  the content is converted to the editor's mode. The file is read each time a
  message is started, so edits apply immediately.
  - Placement: below the space for your text and above the quote in replies,
    with the `-- ` separator. In HTML it is a `<div class="tern-signature">`.
  - Changing the From account of an untouched draft replaces body, mode and
    PGP defaults with that account's.
- **Archive** (`archive = "Archive/{year}"`, account or profile):
  - `{year}`/`{month}` come from each message's date (local time).
  - `/` is replaced with the server's delimiter.
  - Missing folders are created offline-first: a local folder row plus a
    queued `CreateFolder` op that runs before the queued moves.
  - CREATE on an existing folder counts as success, and new folders are
    subscribed (best effort).
  - Without a pattern the Archive action is disabled. The SPECIAL-USE
    `\Archive` folder is no longer used for this.
- **Memory limits (`[memory]` in tern.toml):**
  - `message_cache_mb` (default 64, 1–4096) bounds the rendered-message cache
    by approximate size: documents, text, inline parts and attachments. It
    used to hold the last 8 messages regardless of size. The message on
    screen and the one just rendered are never evicted. The limit is read on
    each insert, so changes apply without a restart.
  - `spare_renderer` (default true) maps to Chromium's
    `SpareRendererForSitePerProcess` feature (`--disable-features` when
    false), read through `startup_settings()` before Qt starts. It's on/off
    because Chromium keeps at most one spare renderer.
  - Measured with Qt 6.8 (zeus): QtWebEngine starts no spare renderer, so the
    setting makes no difference there. Boreas (Qt 6.11) showed 2 renderers;
    the effect there is still to be measured.
- **Opening attachments** writes them read-only to
  `$XDG_RUNTIME_DIR/tern/opened-<pid>/<unique>/<name>`, which is
  per-user, mode 0700 and tmpfs (memory), and opens them with the OpenURI
  portal's `OpenFile`, falling back to `QDesktopServices`. The directory is
  removed when Tern exits. This is the one place where decrypted content can
  reach a file system, and only a memory-backed one, at the user's request.

## Qt frontend

- **Bridge:** `tern-ffi` declares an abstract C++ `EventSink`. Its `const`
  methods run on Rust threads and only queue a signal emission on the GUI
  thread (`QMetaObject::invokeMethod`, `Qt::QueuedConnection`). Large
  payloads (`MessageView`, `Draft`) travel as `std::shared_ptr`. The event
  bridge object outlives the core by construction (`main.cpp`).
- **Generated headers:** `build.rs` copies the cxx headers to
  `${CMAKE_BINARY_DIR}/cxxbridge` (`TERN_FFI_INCLUDE_DIR`, set through
  Corrosion). A custom target that runs after `cargo-build_tern_ffi` declares
  them as BYPRODUCTS, so Ninja knows they change during the build and
  recompiles every source that includes them in the same run.
  - Why: without this, unchanged C++ files kept old struct layouts. The
    linker then picked a stale inline copy constructor of `Draft`, which
    crashed the composer. This was found and fixed while adding the
    `format` field.
- **C++23 without modules**, built with `-Wall -Wextra -Wpedantic`,
  `QT_NO_CAST_FROM_ASCII` and `QT_NO_KEYWORDS`.
- **Message list:** `QTreeView` over a flat `QAbstractTableModel` that reads
  pages of 128 rows on demand (LRU of 32 pages). Threads are shown as
  indentation with ↳. After a refresh the current message stays selected
  (by key); if it is gone, the row that took its place is selected.
- **`tern-msg:` is not registered as a local scheme:** local pages could never
  load remote content, but remote content must be allowed per message. The
  CSP in each document and the request interceptor do the blocking, and the
  interceptor only lets `http(s)` through for subresources of the current,
  allowed message.
- **Links** open through the OpenURI portal (asynchronous D-Bus call),
  falling back to `QDesktopServices`. `mailto:` links open the composer.
- **UI state** (geometry, splitters, columns, threaded, last folder) is stored
  in `$XDG_STATE_HOME/tern/qt-<profile>.ini`, never in the config directory.
- **Window title** is only the profile name: desktops append the application
  name themselves ("private — Tern").
- **Raising from another instance** sets `XDG_ACTIVATION_TOKEN` from the D-Bus
  call before activating the window. How much focus a Wayland compositor
  then grants is up to it.
- **No Widevine probe:** `main()` adds `--widevine-path=/nonexistent/…` to
  `QTWEBENGINE_CHROMIUM_FLAGS`, keeping any flags the user set. Fedora ships a
  placeholder Widevine file that QtWebEngine otherwise tries, and fails, to
  load at every start. Tern never plays DRM content. Confirmed on boreas.
- **Known harmless message:** "This plugin supports grabbing the mouse only for
  popup windows" comes from Qt's Wayland plugin when QtWebEngine grabs the
  mouse on a click. It is left alone: silencing it would hide that whole
  category of Qt Wayland warnings.
- **Look (`look.cpp`):** Tern paints its rows, column titles, search field, attachment chips and hairlines itself, with colors mixed from the desktop's palette. No style sheets (they switch off parts of the native style and don't follow palette changes) and no fixed colors, except for flags and the message bars. The accent color is a tint behind selected rows, so text and icons keep their colors there.
- **Rows:** `look::RowView` paints selection and hover across the whole row; the delegates take these states out (`contentOption()`) and paint only contents. The base class gets a transparent highlight color, because it would paint a selected background too.
- **Initials** have a color derived from the sender's name rather than the address: the list only knows the name, and both places must show the same color.
- **Icons:** the desktop's theme first. What it lacks comes from a small built-in set (`icons/fallback`), which Qt uses as its fallback theme. CMake writes it out twice, for light and dark windows, because Qt doesn't recolor SVG files. This also helps where the system's Qt version differs from Tern's and its theme plugins don't load (see *Installing* in the README for why the versions should match). The Unicode glyphs in the list remain for a Qt without SVG support.
- **Message header:** To, Cc and Bcc always show names and addresses: a name alone can be made up. The first five of each, so that a message to a whole company doesn't push its text out of the window; a link shows the rest.
- **Buttons in the message** (Forward, Archive, Delete) act on the message shown. The toolbar and the keys act on the selection, which can be several messages, or none while a message is still shown.
- **Column widths:** `look::ColumnHeader` lays the columns out itself. With Qt's stretching section (the subject), that column's own borders can't be dragged, and dragging the others moves the border on the other side. Now a border moves where it is dragged, like a splitter, and the subject takes what remains. In a narrow window the others shrink too, without changing the saved widths. They are saved by column name as soon as the mouse is released. *Changed:* they were part of Qt's saved header state, one for each set of columns.
- **Config viewers** are read-only: Tern never writes its configuration. The core finds what to color with `toml_parser` (which `toml` uses anyway) and masks the values of keys such as `password`. The config rejects those, but the error message quotes the line, so messages are masked as well before they are shown or logged. `password.command` is shown as it is. The windows don't keep Tern running.
- **Focus without a selection:** Qt makes the first row current when a list gets the focus, for example after a menu closes. In the message list that would open a message and mark it read, so `look::RowView` doesn't do it.
- **Quick filters** sit above the list, next to the folder's name, because they belong to the list; the toolbar keeps actions and the search.
- **System tray** (`close_to_tray`, off by default): *closing* hides the window, not minimizing, because Wayland doesn't tell applications that they were minimized. The tray is looked for at each close: without one, closing quits, so Tern never runs without a way back. Starting Tern again shows the window as well (`Raise`). `QSystemTrayIcon` is part of Qt Widgets, so there is no new dependency.
- **Single-letter shortcuts** (A, M, S, T) only work while the message list
  has focus, so typing in the search field isn't hijacked. The reading keys (Space, N, P) work in the message too.
- **Wide layout** turns the splitter between list and message. Splitter position and column widths are stored separately for each layout.
- **Dark HTML mail** uses Chromium's own darkening (`ForceDarkMode`), off by default because it changes the sender's colors. It leaves alone pages that support dark colors, such as Tern's plain-text view.
- **Cards** are a delegate on the same model with a single column. All rows have the same height, section headers too: otherwise the view would have to measure every row of a large folder.
- **Toolbar:** text only on New Message, Edit Draft and Reply. The others have a low priority (`QAction::LowPriority`), which Qt shows as icon only, or as text if the theme lacks the icon.
- **Menu button:** a hidden menu bar doesn't deliver shortcuts, so the window has the menus' actions too. Single-key shortcuts are left out, because they must only work in the list.
- **`mailto:` links from other applications:** the desktop file registers Tern as a handler (`tern <url>`). A running Tern gets the link through the D-Bus method `Compose(url, activation_token)`, next to `Raise`. If Tern would ask for a profile, any running one is used. Only `to`, `cc`, `bcc`, `subject` and `body` are read: a web page must not be able to attach files.

## Verification so far

- Unit and integration tests: 60 tests. They include a live Dovecot 2.4 (IMAP
  with CONDSTORE/QRESYNC/MOVE/UIDPLUS/IDLE), Mailpit (SMTP), real gpg
  (sign/verify/encrypt/decrypt, PGP/MIME round trip, tamper detection), and
  an end-to-end run through `tern-app`.
- The same test suite passes for **aarch64** (cross-compiled with
  `aarch64-linux-gnu-g++-14`, run under qemu-user), on zeus.
- The Qt app was driven under Xvfb with xdotool: sync, threaded list, HTML
  rendering with blocked remote content and `cid:` images, attachments,
  reply/send, and single-instance raising over D-Bus.
- **Not verified yet:** the Qt app on aarch64/Asahi (16 KiB pages) and on a
  real Plasma/Hyprland session; a TLS connection that *succeeds* against a
  server with a publicly trusted certificate (implicit TLS and STARTTLS are
  tested to reject Dovecot's self-signed one); Secret Service lookups.
