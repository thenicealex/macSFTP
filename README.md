# macSFTP

**English** | [简体中文](README.zh-CN.md) | [日本語](README.ja.md) | [한국어](README.ko.md)

A native macOS SFTP client written in Rust — dual-pane file browsing, keyboard-first workflows, and explicit control over every transfer, trust decision, and remote edit.

![macSFTP dark workspace with sample files](docs/screenshots/workspace-dark.jpg)

> **Pre-release.** macSFTP builds an unsigned `.app` bundle for local use. Developer ID signing, notarization, and automatic updates are outside the current scope.

---

## What it does

macSFTP puts local and remote files side by side in one window. Connection tabs run across the top; two file panes fill the middle; a transfer drawer runs across the bottom. Every consequential action — trusting a host key, resolving a file conflict, uploading an edited file — is an explicit step, not a silent default.

| | |
|---|---|
| ![Connect dialog](docs/screenshots/connect-dark.jpg) | ![Settings and editor configuration](docs/screenshots/settings-light.jpg) |
| Connect with a saved profile or a one-off connection | Light appearance and external editor configuration |

---

## Features

### Connections

- **Multiple tabs and windows** — each tab holds an independent connection
- **Saved profiles and ad-hoc connections** — one-off connections appear in Recent but are never persisted
- **SSH config import** — prefill host, user, port, jump host, and proxy command from `~/.ssh/config` in one click
- **Authentication** — password, keyboard-interactive, SSH agent, and private keys (Ed25519, ECDSA, RSA-SHA2 via AWS-LC)
- **Jump hosts and ProxyCommand** — saved-profile jump hosts or explicit `ProxyCommand` routes
- **Host-key verification** — unknown hosts ask for a decision; a changed key blocks the connection; passwords and passphrases live in macOS Keychain

### File browsing

- **Dual-pane layout** — back/forward history, breadcrumbs, and go-to-path in both panes
- **Virtualized lists** — stays responsive at 10 000 entries
- **Filtering, sorting, multi-select** — Finder-style type-select, per-pane hidden files (including macOS `UF_HIDDEN`)
- **File actions** — rename, new folder, delete, copy path; Show in Finder for local files
- **Native context menus** — presented through AppKit

### Transfers

- **Directory plans** — uploads and downloads modeled as plans with streamed progress
- **Pipelined downloads** — 16 in-flight reads, 256 KiB chunks, up to 4 concurrent jobs per plan
- **Bastion-compatible** — adaptive per-connection channel concurrency and automatic `hardlink → rename` fallback for gateways that reject `hardlink@openssh.com`
- **Conflict handling** — per-file decisions with "apply to all" scoped to the current plan; cancellation and retry at any stage
- **Transfer drawer** — process-wide, shared across every window
- **Symlinks** — copied as links, never dereferenced; metadata failures surface as warnings

### Remote editing

- Double-click, `↩`, or the context menu opens a remote file as a temporary local copy in your editor
- A `●` marker tracks unsaved copies; uploads are always an explicit action
- **Upload Changes** checks live remote metadata first and offers a conflict decision when it detects a change
- Per-glob editor rules and dirty-state tracking in the status bar

### Interface

- One Light and One Dark themes, following the system or pinned
- Command palette (`⌘K`) for app-level actions
- Full keyboard navigation — lists, modals, tabs, and Settings

---

## Get started

### Build

```
git clone https://github.com/thenicealex/macSFTP
cd macSFTP
bash scripts/build_app.sh
open build/macSFTP.app
```

Requires Rust (see `rust-toolchain.toml`) and Xcode Command Line Tools.

### Connect to a server

1. Press `⌘T` to open a new connection tab.
2. Click **Connect…** in the server pane.
3. Enter server details — or click **Import from SSH Config** to prefill from `~/.ssh/config`.
4. Choose a sign-in method and connect.

The first connection to an unknown host shows the key type and SHA-256 fingerprint. **Trust and Save** is an explicit action.

### Keyboard shortcuts

| Action | Key |
|---|---|
| New connection tab | `⌘T` |
| Connect / disconnect | `⌘K` (command palette) |
| Go to path | `⌘L` |
| Toggle hidden files | `⌘⇧.` |
| New folder | `⌘⇧N` |
| Upload / download selected | `⌘⇧U` / `⌘⇧D` |
| Open in editor | `↩` |
| Upload Changes | `⌘⇧↩` |
| Toggle transfer drawer | `⌘⇧T` |

---

## Architecture

macSFTP is organized as a Cargo workspace. The main crates:

| Crate | Role |
|---|---|
| `macsftp-app` | GPUI application entry, windows, actions, UI event wiring |
| `macsftp-core` | Business models and state machines (no GPUI, no russh) |
| `macsftp-sftp` | `russh` / `russh-sftp` adapter, Tokio runtime, transfer engine |
| `macsftp-ui` | Reusable GPUI components and theme |
| `macsftp-storage` | Profiles, `known_hosts`, Keychain references |
| `macsftp-platform` | macOS filesystem seam, `~/.ssh/config` parser |

See [`docs/architecture.md`](docs/architecture.md) for the full design.

---

## Development

```bash
# Format, architecture checks, full test suite, clippy
bash scripts/check.sh

# Integration tests (requires a local sshd)
MACSFTP_REQUIRE_SSHD=1 cargo test -p macsftp-sftp --test real_session

# Dependency audit
cargo deny check
```

CI runs on every pull request against `master`: quality gate (macOS 15), dependency policy, password-auth (Docker), and release-metadata on tags.

---

## License

macSFTP is available under the [MIT License](LICENSE). The native menu adapter uses the [Apache-2.0 License](crates/native-menu/LICENSE-APACHE).
