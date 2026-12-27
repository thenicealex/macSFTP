# Security Policy

## Supported versions

macSFTP is pre-release software. Security fixes are made on the latest default
branch; older snapshots and locally modified builds are not maintained.

## Reporting a vulnerability

Do not open a public issue for a suspected vulnerability. Once this repository
is published on GitHub, use **Security → Advisories → Report a vulnerability**
to send a private report. Repository maintainers must enable GitHub private
vulnerability reporting before accepting public contributions.

If that form is unavailable, contact the repository owner through their GitHub
profile without including vulnerability details, credentials, private keys,
host fingerprints, or reproduction data. Agree on a private channel before
sending sensitive information.

Include only the minimum information needed to reproduce the issue:

- affected commit or version;
- impact and preconditions;
- minimal reproduction steps;
- whether credentials, host trust, path traversal, symlinks, or stale sessions
  are involved;
- a proposed remediation, if known.

Maintainers should acknowledge a complete report within seven days, keep the
reporter informed while a fix is prepared, and coordinate disclosure after a
patched version or commit is available.

## Security boundaries

- Passwords and private-key passphrases belong only in macOS Keychain and
  short-lived in-memory input state.
- Host-key mismatch always blocks a connection.
- Unknown-host decisions are scoped to the active request and session epoch.
- Secrets and full private-key paths must not appear in logs, errors, UI detail,
  configuration files, fixtures, screenshots, or snapshots.
- Host-key fingerprints are shown only in the trust and mismatch UI. They must
  not be written to diagnostics or logs, and event payloads must never be
  formatted wholesale by tracing calls.
- Keyboard-interactive responses are ephemeral secrets and follow the same
  logging and persistence restrictions as passwords.
- ProxyCommand is local command execution by explicit profile configuration.
  Its command text and stderr must not be copied into diagnostics; profiles
  must never embed passwords, passphrases, or tokens in the command.
- Direct RSA client signatures use AWS-LC. The RustCrypto `rsa` feature
  affected by RUSTSEC-2023-0071 must remain disabled.
- Profile mutations must pass through `ProfileStore::save_request`, which
  coordinates Keychain and profile-file writes with rollback. The Connect
  dialog must not introduce a second persistence path.
- Remote-edit uploads require an explicit user action and a live remote
  metadata check. Cached directory listings must never authorize overwriting a
  remote file.
- A download preserves the source permission bits, so a file the server marks
  executable lands on disk executable. Opening such a file hands it to
  LaunchServices, which runs `.command`-shaped content outright. Every
  completed download is therefore checked. Executables, app-style bundles, and
  types that launch, mount, install, or unpack without an execute bit (such as
  `.terminal`, `.fileloc`, `.pkg`, `.dmg`, and `.zip`) get the
  `com.apple.quarantine` attribute so the first open goes through the macOS
  confirmation instead of running silently. Documents are left unmarked: they
  have nothing to launch, and remote-edit temp copies are excluded because the
  editor flow opens them and they are not reachable from a pane. The attribute
  call receives a canonical absolute path, so no part of a path can be read as
  an `xattr` option. The check runs on the background executor and its failure
  is logged without the path.
- Remote-edit temporary copies can contain sensitive data. They use a
  per-process namespace and must be removed when their owning tab or window is
  closed; cleanup failures must remain diagnosable without logging paths or
  file contents.
- Mock SSH backends and constructors are test-only and must not be present in
  the production public API.
