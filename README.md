# Tern

[![CI](https://github.com/sebastka/tern/actions/workflows/ci.yaml/badge.svg)](https://github.com/sebastka/tern/actions/workflows/ci.yaml)

> [!NOTE]
> This project was created with [Anthropic Claude Opus](https://www.anthropic.com/claude).

A desktop mail client that only speaks standard protocols (IMAP, SMTP, JMAP, ManageSieve), keeps
a full offline copy of your mail, is configured through TOML files only, and
uses the system `gpg` for OpenPGP and `gpgsm` for S/MIME. The core is Rust, the frontend C++/Qt 6 Widgets.

- Design: [ARCHITECTURE.md](ARCHITECTURE.md)
- Implementation decisions and known limitations: [DECISIONS.md](DECISIONS.md)

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE),
at your option.

## Installing

Tern is distributed as a Nix flake, for x86_64 and aarch64 Linux:

- Run it once: `nix run github:sebastka/tern`
- Install it: `nix profile install github:sebastka/tern`
- In a NixOS or Home Manager flake: add `github:sebastka/tern` as an input and its `packages.<system>.default` to your packages.

To follow the promoted build, use `github:sebastka/tern/stable`.

### Prebuilt

Every commit on master that passes CI is published as a pre-release `v<version>-rc-<yyyymmdd.hhmm>-<commit>` (UTC), with Tern's whole Nix closure for x86_64 and aarch64. One of them is promoted to the `stable` release by hand (`.github/workflows/promote.yaml`). To install it without building, on a machine with Nix:

```sh
arch=$(uname -m)   # x86_64 or aarch64
curl -fsSLO https://github.com/sebastka/tern/releases/download/stable/tern-$arch-linux.closure.zst
zstd -dc tern-$arch-linux.closure.zst | sudo nix-store --import
nix profile install $(curl -fsSL https://github.com/sebastka/tern/releases/download/stable/tern-$arch-linux.storepath)
```

Each release has a `SHA256SUMS` file, and the closures carry a build attestation: `gh attestation verify <file> --repo sebastka/tern`. A NixOS configuration that builds Tern itself reuses the imported paths only if it uses the same nixpkgs as the flake's `flake.lock` (no `inputs.nixpkgs.follows`); otherwise its derivation differs and it builds from source.

On Plasma, following your own nixpkgs is still the better choice (`inputs.tern.inputs.nixpkgs.follows = "nixpkgs"`): the Breeze style, color scheme and icons are plugins of your system, and they only load if Tern uses exactly the same Qt version. With another version, Tern at best falls back to Qt's own Fusion style and its built-in icons; at worst a style loads halfway, which leaves black bars and missing text, or crashes.

## Building

```sh
nix build .#tern      # the package, in ./result
nix develop           # a shell with every build tool (Rust, CMake, Qt, Corrosion)
```

In `nix develop`, the CMake build runs as usual:

```sh
cmake -B build -G Ninja -DCMAKE_BUILD_TYPE=RelWithDebInfo
cmake --build build
./build/frontends/qt/tern            # or: tern --profile work
```

The Rust crates also build and test on their own: `cargo test --workspace`.

Outside Nix, the build needs Rust ≥ 1.98, CMake ≥ 3.24, Ninja, GCC ≥ 14 or Clang ≥ 18, Qt ≥ 6.8 with QtWebEngine, libcanberra, and `gpg` at runtime. [Corrosion](https://github.com/corrosion-rs/corrosion) is used if installed, otherwise it is fetched at configure time. These builds aren't tested in CI.

## Configuration

Tern never writes its configuration. Everything is in
`$XDG_CONFIG_HOME/tern/` (normally `~/.config/tern/`), and changes are picked
up while Tern runs. If a file has an error, Tern shows it and keeps the last
valid configuration.

```
~/.config/tern/
├─ tern.toml                       # optional, global settings
└─ profiles/
   └─ personal/                    # one directory per profile
      ├─ profile.toml              # optional, profile settings
      └─ accounts/
         └─ posteo.toml            # one file per account; "posteo" is its id
```

To see the files inside Tern, click an account's name in the folder list, or use *Tools → Account Configuration* and *Tools → Global Configuration* (`tern.toml` and `profile.toml`). These windows follow changes, show what is wrong with a file, and have a button that opens it in your editor. A password typed into a file by mistake is masked there, and in error messages and the log.

### Account (`profiles/<profile>/accounts/<id>.toml`)

```toml
name = "Posteo"
email = "me@posteo.de"
display_name = "Sebastian"          # optional, defaults to profile.toml

[imap]
host = "posteo.de"
port = 993                          # optional: 993 implicit / 143 starttls
tls = "implicit"                    # implicit | starttls | insecure-plaintext (see below)
username = "me@posteo.de"
password.command = "pass show mail/posteo"

[smtp]
host = "posteo.de"
port = 465                          # optional: 465 implicit / 587 starttls
tls = "implicit"
username = "me@posteo.de"
password.keyring = "service=mail account=posteo"
save_to_sent = true                 # false if the server files sent mail itself (Gmail)

[sieve]                             # optional: edit the server's mail filters (see below)

[pgp]                               # optional, overrides profile.toml
key = "0xDEADBEEFCAFEBABE"            # 16-digit long key id or 40-digit fingerprint, no spaces
sign_by_default = false
encrypt_when_possible = true
encrypt_subject = true              # default; false leaves the subject of encrypted mail readable

[smime]                             # optional: S/MIME (see below)
key = "F47B4D8F163BC52CBA5C93C1D01BC8D34D5C92AE"   # the certificate's 40-digit fingerprint
sign_by_default = false
encrypt_when_possible = false
encrypt_subject = false             # default; Outlook and others would only show "[...]"

[autocrypt]                         # optional: exchange OpenPGP keys through mail (see below)
enabled = true                      # default if the section is there
prefer_encrypt = true               # encrypt by default with everybody who prefers that, too

[sync]                              # optional
poll_interval_secs = 300            # folders without IDLE; at least 30
idle_folders = ["Lists/work"]       # IDLE on these as well as INBOX; folder patterns (see below)
exclude_folders = ["Spam"]          # neither synced nor shown; folder patterns

[compose]                           # optional, overrides profile.toml / tern.toml
format = "markdown"                 # plain | markdown | html
signature = "signatures/posteo.md"  # .txt, .md or .html, relative to ~/.config/tern/; max 64 KiB
```

`tls = "insecure-plaintext"` turns TLS off completely. It is meant for local
test servers only and is rejected unless `host` is `localhost` or a loopback
address.

`archive` is a top-level key (put it above `[imap]`): the folder the Archive
action moves messages to. `{year}` and `{month}` are taken from each message's
date, and `/` separates levels (Tern uses the server's own separator).
Missing folders are created. Without it, the Archive action is disabled for
that account:

```toml
archive = "Archive/{year}"
```

`sent_folder` (also top-level) is where copies of sent mail go, with `/`
between levels. Missing folders are created. Without it, Tern uses the folder
the server marks as Sent. It can also be set in profile.toml or tern.toml; the
most specific setting wins:

```toml
sent_folder = "INBOX/Sent Items"
```

Plaintext passwords are not accepted. Use one of these:

- `password.command`: a shell command; Tern uses the first line it prints.
- `password.keyring`: a Secret Service lookup (KeePassXC, GNOME Keyring,
  KWallet, oo7…). Give `key=value` attributes as for `secret-tool lookup`,
  or one word `x`, which means `service=tern entry=x`.

Accounts that need a browser sign-in use `[oauth2]` instead, see [Gmail and Microsoft 365](#gmail-and-microsoft-365-oauth2).

`pgp.key` is the account's own key, as a 16-digit long key id
(`gpg --list-keys --keyid-format long`) or the 40-digit fingerprint, with or
without `0x`. Short 8-digit ids are refused because they are easy to forge.
When a profile opens and whenever the configuration changes, Tern checks each
key in the gpg keyring and lists problems under *Configuration problems*: key
missing or ambiguous, expired or revoked, no user id for the account's
address (a key copied from another account), no encryption subkey, no
reachable secret key for decrypting (keys on a smartcard count as reachable),
and no secret signing key when `sign_by_default = true`. Encrypted mail also
goes to your own key, so you can read your sent copies.

With `encrypt_subject`, the real subject of an encrypted message is inside the encrypted part (RFC 9788), and servers only see `[...]`. So does a recipient whose mail program doesn't know this; Thunderbird does. Sender, recipients and date stay readable: they are needed for delivery. Replies to encrypted mail always protect the subject, whatever the setting. When reading, Tern decrypts the subjects in the background, so the message list shows the real ones without opening the messages. They are kept in memory only, so this happens again at each start, and the search doesn't find them. Messages in Junk are left out.

This means that the passphrase or PIN may be asked for when Tern starts. If you cancel, Tern doesn't ask again until you open an encrypted message. If your smartcard wants a touch for each message, you probably want `decrypt_subjects = false` in `[ui.message_list]`: the list then shows `[...]` until you open the message.

### Autocrypt

[Autocrypt](https://autocrypt.org/) makes OpenPGP work without looking for keys: every message you send carries your public key in a header, and Tern remembers the keys in the messages you receive. After one message from somebody, you can encrypt to them. K-9 Mail, Delta Chat and others do the same.

It is off unless `[autocrypt]` is in the account's file or in `profile.toml`. An empty section is enough. An account that has a `[pgp] key` uses that one. For others, *Tools → Autocrypt* creates a key in your GnuPG keyring, or takes one from another program.

- **Encrypting:** Tern looks for a recipient's key in your keyring first, then through WKD (if `wkd_lookup` is on), then among the Autocrypt keys. Encrypt is ticked by itself if `encrypt_when_possible` is on, or if you (`prefer_encrypt`) and all recipients prefer encryption, or if you reply to an encrypted message. If a key may no longer be in use, or came from another recipient instead of its owner, Tern says so and asks before sending.
- **Signing:** with Autocrypt, encrypted messages are also signed, as its specification asks. A smartcard may want to be touched twice, for the signature and for your own copy of a draft.
- **Trust:** nobody checks that an Autocrypt key belongs to the person. It protects against others reading along, not against somebody who can change your mail on the way. A signature made with such a key is shown as a warning, never as good. For that, import the key into your keyring, compare its fingerprint with the owner and certify it with `gpg`.
- **Several devices:** *Tools → Autocrypt → Use Key in Another Program…* sends your secret key to yourself, encrypted with a code that Tern shows once. Open that message in the other program and type in the code. Tern imports such messages from other programs the same way: open the message and choose *Import Key…*. Delete the message afterwards, or keep it as a backup, but then keep the code somewhere else than in your mail.

The keys of others stay out of your GnuPG keyring: they are in `~/.local/share/tern/profiles/<profile>/<account>/autocrypt.sqlite`. Your own key is only in GnuPG, and has no passphrase if Tern created it. Include `~/.gnupg` in your backups: without the key, your encrypted mail can't be read.

### JMAP

[JMAP](https://jmap.io/) is a newer protocol that replaces both IMAP and SMTP, offered for example by Fastmail and by servers running Stalwart or Cyrus. An account has either `[jmap]`, or `[imap]` and `[smtp]`:

```toml
name = "Example"
email = "me@example.org"

[jmap]
url = "https://mail.example.org"    # the server, or its JMAP session address if it isn't at /.well-known/jmap
username = "me@example.org"         # optional, defaults to `email`
password.command = "pass show mail/example"
```

Some providers want an API token instead of the password. Fastmail does (*Settings → Privacy & Security → Manage API tokens*; allow mail and sending):

```toml
[jmap]
url = "https://api.fastmail.com"
token.command = "pass show mail/fastmail-token"
```

`[oauth2]` works as well, without `password` and `token`. Everything else is the same as with IMAP, except:

- Changes in all folders arrive at once, over one connection. `idle_folders` has no effect.
- Mail is sent through JMAP too, and the server files the copy in the Sent folder. If you add `[smtp]`, Tern sends through that instead.
- A message can be in several folders. Deleting it for good in one leaves the others alone.
- `[sieve]` needs a `host`, and with `token` also a `password`: the filters use another protocol.

Switching an existing account from `[imap]` to `[jmap]` downloads its mail again. Let Tern finish syncing first: changes it hasn't sent to the server yet would be lost.

### S/MIME

S/MIME uses `gpgsm`, which belongs to GnuPG and keeps its own certificates. Your certificate usually comes as a `.p12` or `.pfx` file with the secret key in it:

```sh
gpgsm --import me.p12
gpgsm --with-colons --list-secret-keys | grep ^fpr     # the fingerprint for `[smime] key`
gpgsm --with-validation --list-keys me@example.org     # asks whether to trust the root certificate
```

`gpgsm` trusts no authority by itself. The last command asks you about the root certificate; compare its fingerprint with the one the authority publishes. Without this, you can neither sign nor encrypt. Tern never asks this question itself: it could come up just because you opened a message. It shows such a signature as a warning instead. If the issuer's certificates are missing, get them from the authority and import them the same way.

A signature is only shown as good if the certificate is trusted **and** was issued for the sender's address. The certificates of signed messages you open are kept by `gpgsm`, so you can encrypt to somebody once you opened a signed message from them, provided their certificate is trusted.

If an account has both `[pgp]` and `[smime]`, the composer lets you choose. OpenPGP comes first, unless `[pgp]` is only set in `profile.toml`. Replies use what the original used. Differences from OpenPGP:

- Encrypted messages can't have Bcc recipients: S/MIME would show them to all the others.
- Older encryption (CBC, which many programs still use) doesn't reveal whether a message was changed on the way. Somebody could abuse that to send the decrypted text to their server through an image address ("EFAIL"). Such messages never load remote content, unless a good signature inside covers them.
- Tern encrypts with AES-256-CBC, which practically every program can read. `gpgsm` can't yet read messages that other programs encrypted with the newer AES-GCM; Tern says so if you get one.
- Revoked certificates aren't noticed unless you set `crl_checks = true` under `[gpgsm]` in `tern.toml`. Checking contacts a server named in the sender's certificate, which can tell the sender that you read the message.

### Server filters (Sieve)

Many mail servers can sort incoming mail themselves, with a script in the [Sieve](https://en.wikipedia.org/wiki/Sieve_(mail_filtering_language)) language. The filters work for every device and also while Tern is closed. An account with a `[sieve]` section can edit them in *Tools → Server Filters*. The section may stay empty; everything in it has a default:

```toml
[sieve]
host = "posteo.de"                  # default: the IMAP host
port = 4190
tls = "starttls"                    # starttls (the standard) | implicit | insecure-plaintext
username = "me@posteo.de"           # default: the IMAP user name
password.command = "pass show …"    # default: the IMAP password or [oauth2] sign-in
```

A server can hold several scripts, but runs only the active one. The server checks a script when it is saved and refuses one with errors; Tern then marks the line. If you also edit filters in your provider's webmail, note that it may only understand scripts it wrote itself. Gmail and Microsoft 365 don't offer this protocol.

### Gmail and Microsoft 365 (OAuth2)

An account with `[oauth2]` signs in through your web browser. Leave out both `password` settings:

```toml
name = "Gmail"
email = "me@gmail.com"

[imap]
host = "imap.gmail.com"
tls = "implicit"
username = "me@gmail.com"

[smtp]
host = "smtp.gmail.com"
tls = "implicit"
username = "me@gmail.com"
save_to_sent = false                # Gmail files sent mail itself

[oauth2]
provider = "google"                 # google | microsoft
client_id = "….apps.googleusercontent.com"
client_secret.command = "pass show mail/google-client"   # or client_secret.keyring; Google only
```

For Microsoft 365, the servers are `outlook.office365.com` (IMAP, `implicit`) and `smtp.office365.com` (SMTP, `starttls`):

```toml
[oauth2]
provider = "microsoft"
client_id = "00000000-0000-0000-0000-000000000000"
tenant = "example.com"              # optional: your organization's domain or tenant id (default "common")
```

When an account needs you to sign in, a **Sign In** button appears in the status bar. It opens the provider's page in your browser; when you are done there, Tern goes on by itself. The sign-in is stored in the Secret Service keyring, never in a file. Without a keyring it lasts until Tern closes.

**Client id.** Google and Microsoft only let registered applications sign in, and Tern has no registration of its own. You need to register one (or use one from your organization):

- **Google:** in the [Google Cloud console](https://console.cloud.google.com/), create a project, set up the OAuth consent screen with the scope `https://mail.google.com/`, and create an OAuth client of the type *Desktop app*. While the consent screen's status is "Testing", add yourself as a test user; Google then ends the sign-in after 7 days. An app password (`password.command`) is often simpler for a private Gmail account.
- **Microsoft:** in the [Entra admin center](https://entra.microsoft.com/), register an application, add the platform *Mobile and desktop applications* with the redirect URI `http://localhost`, and the delegated permissions `IMAP.AccessAsUser.All`, `SMTP.Send` and `offline_access`. Don't create a client secret. Your organization may have to approve the application, and may have turned off IMAP or SMTP.

Other providers work without `provider`, if their servers accept `XOAUTH2`. The redirect address is `http://127.0.0.1:<any port>/`:

```toml
[oauth2]
client_id = "tern"
auth_url = "https://id.example.org/authorize"
token_url = "https://id.example.org/token"
scopes = ["mail", "offline_access"]
```

### Profile (`profiles/<profile>/profile.toml`, optional)

```toml
display_name = "Sebastian"
account_order = ["work", "posteo"]  # account file names; unlisted accounts follow, A–Z

[pgp]                               # default for all accounts of the profile
key = "0xDEADBEEFCAFEBABE"
sign_by_default = true

[autocrypt]                         # turn on Autocrypt for all accounts of the profile

[store]
compress = true                     # zstd-compress stored messages
compression_level = 3               # 1–19

[remote_content]
allow_senders = ["news@lwn.net", "@example.org"]   # load remote images for these

[compose]                           # defaults for all accounts of the profile
format = "plain"
signature = "signatures/me.txt"
```

`archive = "Archive/{year}"` and `sent_folder` can also be set here
(top-level) as defaults for all accounts.

`account_order` sets the order of accounts in the folder tree. The first
account is also the default for New Message when no folder is selected.

### Global (`tern.toml`, optional)

```toml
default_profile = "personal"
ask_on_startup = false              # with default_profile: skip the profile picker

sent_folder = "Sent"                # default for all profiles (top-level, above any [table])

[ui]
threaded = true
prefer_plain_text = false           # open messages that have both in plain text (the Plain text button switches)
layout = "classic"                  # classic: message below the list | wide: message to the right of it
menu = "bar"                        # bar: menu bar | button: one menu button in the toolbar (F10)
dark_html = false                   # darken HTML mail while the desktop uses a dark theme
close_to_tray = false               # closing the main window keeps Tern running in the system tray

[ui.message_list]
style = "table"                     # table: columns | cards: two lines per message, without `columns`
# Left to right: flag, subject, from, to, correspondent, date, attachment, size.
# "correspondent" is From, or To in Sent and Drafts folders.
columns = ["flag", "subject", "correspondent", "date", "attachment"]   # not empty, no duplicates
sort_by = "date"                    # any of the above; it doesn't have to be shown
sort_order = "desc"                 # asc | desc
group_by_date = true                # "Today", "Yesterday", "Last week", months… when sorted by date
decrypt_subjects = true             # decrypt the subjects of encrypted mail in the background (see OpenPGP)

[gpg]
program = "gpg"
wkd_lookup = false                  # look up missing recipient keys via WKD

[gpgsm]                             # S/MIME
program = "gpgsm"
crl_checks = false                  # check for revoked certificates; contacts servers (see S/MIME)

[compose]
format = "plain"                    # default editor: plain | markdown | html (no signature here)

[memory]
message_cache_mb = 64               # rendered messages kept in memory, attachments included; 1–4096
spare_renderer = true               # keep a spare web renderer ready (newer Qt only; restart to apply)

[avatars]                           # sender pictures in the message header (initials otherwise)
lookup = "off"                      # off | trusted | all
sources = ["webfinger", "libravatar"]   # tried in this order

[notifications]                     # also in profile.toml or an account file; most specific wins, per key
enabled = true                      # desktop notification for new unread mail
sound = true                        # play the sound theme's "message-new-email" sound
folders = ["INBOX"]                 # folders that notify; patterns, e.g. ["INBOX", "Lists/*"] or ["*"]
exclude_folders = []                # folders that never notify (same patterns); they win over `folders`
```

With `style = "cards"`, each message has the sender's initials; the first line has the sender and the date, the second the subject and the beginning of the text. That suits the wide layout, where a table cuts subjects off. Encrypted messages show no text. The week in the date sections ("Earlier this week", "Last week") starts on the day usual in your locale (`LC_TIME`).

`folders` and `exclude_folders`, here and in `[sync]`, and `idle_folders` take folder patterns. Write `/` between
levels whatever the server uses (Tern converts it to the server's separator,
e.g. `.`):

| Pattern | Matches | Doesn't match |
|---|---|---|
| `"*"` | every folder | |
| `"Lists/*"` | `Lists`, `Lists/rust`, `Lists/rust/dev` | `Listserv`, `Archive/Lists` |
| `"Lists/rust"` | exactly `Lists/rust` | `Lists`, `Lists/rust-dev`, `Lists/rust/dev` |
| `"INBOX"`, `"inbox"` | the inbox, in any case | |
| `"INBOX/*"` | the inbox and folders nested under it (`INBOX.Archive` on servers that nest) | |

`*` only works on its own or as a final `/*`. Patterns like `"Lists*"`,
`"*/rust"` or `"Lists/*/old"` are reported as configuration errors. Except
for `INBOX`, names are case-sensitive, as on the server.

Tern watches at most 10 folders per account with IDLE, INBOX included, because each takes a connection and servers limit those. If `idle_folders` matches more, the rest are polled. Mail downloaded before its folder was excluded stays on disk. An excluded folder with other folders below it still shows as a heading; use `"Lists/*"` to hide those too.

With `close_to_tray`, Tern has an icon in the system tray, with a dot while there is unread mail. Closing the main window hides it there: Tern still gets mail and notifies you. Click the icon or start Tern again to get the window back; Ctrl+Q or *Quit* in the icon's menu quits. On a desktop without a system tray, closing the window quits as usual. The minimize button isn't affected: on Wayland, applications aren't told when they are minimized.

`dark_html` changes the colors of the mail itself, so some messages may look odd. Plain-text messages always follow the desktop's theme.

To be notified everywhere except in a few folders (opt-out):

```toml
[notifications]
folders = ["*"]
exclude_folders = ["Junk", "Trash", "Lists/*"]
```

Each key is taken from the most specific file that sets it, and lists are
not merged: an account's `exclude_folders` replaces the one in tern.toml.

Looking up a sender's picture tells their domain (or the avatar service)
that you opened their mail, so `[avatars]` is off by default. `trusted`
looks up only senders whose remote content you allow (`allow_senders`, or
after "Load" on "Remote content blocked"); `all` looks up every sender. Each address is
looked up at most about once a month (once a week if nothing was found);
pictures are cached in `~/.cache/tern/profiles/<profile>/avatars/`.

- `webfinger`: the sender's domain, `/.well-known/webfinger` (RFC 7033), its
  `http://webfinger.net/rel/avatar` link.
- `libravatar`: the domain's own Libravatar server if it publishes an
  `_avatars-sec._tcp` SRV record, else libravatar.org (which falls back to
  Gravatar).

Only HTTPS is used, and only PNG, JPEG and GIF pictures up to 512 KiB are
accepted.

New mail is announced through the freedesktop notification service, so it
works on any desktop (Plasma, GNOME, or Hyprland with mako, dunst, swaync…).
Clicking a notification opens the message. Only unread messages that arrive
after a folder's first sync count, so the initial download stays quiet. The
sound is played by Tern itself (through libcanberra), from the freedesktop
sound theme: `message-new-email`, falling back to the theme's general
`message` sound. `enabled` and `sound` are independent: either can be off.

The **Unread**, **Flagged** and **Attachments** buttons next to the search
field filter the list; they combine with each other and with the search text.
While a filter is on, the list is flat, and messages stay in it until you
change folder or filter, so a message you open doesn't vanish when it's
marked as read.

In threaded view, `sort_by` orders whole threads. Numeric fields (date, size,
flag, attachment) use the thread's highest value, so `date` means the newest
message and `flag` lifts a thread with any flagged or unread message. Text
fields use the thread's first message. Messages inside a thread stay in date
order. Subjects sort without their `Re:`/`Fwd:`/`SV:` prefixes.

### Composing

The composer has three modes, switchable at any time (the text is converted):

- **Plain text**, sent as `format=flowed` text.
- **Markdown**: you write CommonMark; the message carries your Markdown as
  its text version and the rendered HTML next to it. Line breaks are kept
  and bare URLs become links, as in GitHub comments. *Preview* shows the result.
- **HTML**: a rich-text editor (bold, italic, underline, strikethrough, lists,
  links). A plain-text version is generated alongside.

Signatures are inserted below your text (above the quote in replies),
converted to the editor's mode. Changing the From account of an untouched
new message switches to that account's signature and mode.

## Searching

The search field finds messages by subject, sender, recipients and text. Every word must occur, in any of these; the beginning of a word is enough, and case and accents don't matter. **All Folders** searches the whole account instead of the open folder, and shows each message's folder in front of its subject.

The text of encrypted messages can't be searched. The index is built in the background after messages are downloaded; it can be deleted at any time and is built again.

## Links to email addresses

Tern can open the `mailto:` links you click in a browser or another application. Choose it as the default mail client in the desktop's settings, or run `xdg-mime default fr.karlsen.Tern.desktop x-scheme-handler/mailto`.

## Drafts

While you write, Tern keeps a copy on disk every few seconds. If Tern or the computer crashes, the message opens again at the next start. Closing the composer asks whether to save the message; Ctrl+S saves it at any time. Saved drafts go to the account's Drafts folder, with their attachments and Bcc, so you can continue in another mail client. To continue in Tern, press Enter or double-click in the Drafts folder. Sending a draft removes it from there.

Drafts that will be encrypted are never stored in clear. If Encrypt is on, the account has `encrypt_when_possible`, or the message quotes encrypted mail, both copies are encrypted to your own key (`[pgp] key` or `[smime] key`). The subject is encrypted too; the recipients stay readable. Without a key, such a message can't be saved as a draft.

## Exporting mail

`tern export` copies the mail of a profile to a directory other mail programs can read, with folders and flags:

```sh
tern export --maildir ~/mail-export            # one Maildir per folder
tern export --mbox ~/mail-export               # one mbox file (mboxrd) per folder
tern export --mbox --profile work --account posteo ~/mail-export
```

The directory must be empty or new; the mail goes to `<directory>/<account>/<folder>`. The command only reads Tern's local copy: it needs no network and no valid configuration, and Tern may be running. Encrypted messages stay encrypted. Messages in the outbox and unsaved drafts aren't included. If some messages aren't downloaded yet, it says how many and exits with 1.

Line endings become those of local files (LF). Characters that can't be in a file name are written as `%2F` and so on. Maildir has no place for labels (IMAP keywords); mbox keeps them in `X-Keywords`.

## Where data goes

| What | Where |
|---|---|
| Mail, index, outbox, autosaved drafts | `~/.local/share/tern/profiles/<profile>/<account>/` |
| Logs, window layout, last profile | `~/.local/state/tern/` |
| Sender avatars (`[avatars]`) | `~/.cache/tern/profiles/<profile>/avatars/` |
| Search index | `~/.cache/tern/profiles/<profile>/search/<account>/` |
| Lock files | `$XDG_RUNTIME_DIR/tern/` |

Set `TERN_LOG=debug` for verbose logs, and `TERN_LOG_STDERR=1` to also log to
the terminal.

## Keyboard

| Key | Action |
|---|---|
| F5 | Get mail |
| Ctrl+N | New message |
| Ctrl+R / Ctrl+Shift+R / Ctrl+L | Reply / Reply all / Forward |
| Ctrl+Return | Send (in the composer) |
| Ctrl+S | Save to the Drafts folder (in the composer) |
| Enter / Ctrl+E | Continue writing the selected draft (in a Drafts folder) |
| Ctrl+Shift+P | Markdown preview (in the composer) |
| Ctrl+B / Ctrl+I / Ctrl+U / Ctrl+K | Bold / italic / underline / link (HTML mode) |
| Space / Shift+Space | Scroll the message down / up; at its end, Space opens the next unread message |
| N / P | Next / previous unread message in the list |
| Delete | Move to Trash (deletes for good inside Trash); in the composer's attachment list, remove the attachment |
| A | Archive (needs `archive` in the config) |
| M / Shift+M | Mark read / unread |
| S | Toggle flag |
| T | Threaded / flat list |
| Ctrl+U | View the message source (Ctrl+S in it: save as `.eml`) |
| Ctrl+F | Search |
| F10 | Open the menu (with `menu = "button"`) |
| Ctrl+Q | Quit |

Delete and the single-letter keys work while the message list has focus; Space, N and P also in the message. Messages can
be dragged onto folders of the same account. Drag the borders between the column titles to resize the columns: Tern remembers the widths, separately for each `layout`, and the subject takes up the rest. Right-click the titles to reset them. Clicking an attachment opens it
with its default application; the arrow next to it offers *Save As*.

## Development test environment

`testenv/` has local mail servers in Docker:

```sh
docker compose -f testenv/compose.yaml up -d   # Dovecot (IMAP, Sieve), Stalwart (JMAP), Mailpit (SMTP)
testenv/seed.py demo                           # fill a test mailbox
testenv/demo.sh                                # run Tern against it, isolated XDG dirs
```

The integration tests use the same servers:

```sh
TERN_TEST_IMAP=127.0.0.1:31143 TERN_TEST_SMTP=127.0.0.1:1025 \
TERN_TEST_JMAP=http://127.0.0.1:18080 TERN_TEST_SIEVE=127.0.0.1:34190 TERN_TEST_MAILPIT_API=127.0.0.1:8025 cargo test --workspace
```

Without these variables, the server tests skip themselves.
