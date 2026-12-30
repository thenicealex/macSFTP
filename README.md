# macSFTP

**English** | [简体中文](README.zh-CN.md) | [日本語](README.ja.md) | [한국어](README.ko.md)

A native macOS SFTP client written in Rust — dual-pane file browsing, keyboard-first workflows, and explicit control over every transfer, trust decision, and remote edit.

![macSFTP dark workspace with sample files](docs/screenshots/workspace-dark.jpg)

> **Pre-release.** macSFTP builds an unsigned `.app` bundle for local use. Developer ID signing, notarization, and automatic updates are outside the current scope.

---

## What it does

macSFTP puts two independent file panes side by side in one window. Each pane has its own tab bar and can open local folders, remote servers, or an empty launcher in any combination (`Local ↔ Remote`, `Local ↔ Local`, or `Remote ↔ Remote`). A compact top bar holds window controls and **Swap Active Tabs**; a shared transfer drawer runs across the bottom. Every consequential action — trusting a host key, resolving a file conflict, uploading an edited file — is an explicit step, not a silent default.

| | |
|---|---|
| ![Connect dialog](docs/screenshots/connect-dark.jpg) | ![Settings and editor configuration](docs/screenshots/settings-light.jpg) |
| Connect with a saved profile or a one-off connection | Light appearance and external editor configuration |

---

## Features

### Connections

- **Multiple windows and dual-pane tabs** — left and right panes each maintain an independent tab bar; tabs can be moved across panes (drag-and-drop, tab context menu, or **Move Tab to Opposite Pane**) or swapped (**Swap Active Tabs**) without disconnecting
- **Saved profiles and ad-hoc connections** — one-off connections appear in Recent but are never persisted
- **SSH config import** — prefill host, user, port, jump host, and proxy command from `~/.ssh/config` in one click
- **Authentication** — password, keyboard-interactive, SSH agent, and private keys (Ed25519, ECDSA, RSA-SHA2 via AWS-LC)
- **Tailscale** — pick an online tailnet device when connecting; Tailscale SSH servers sign in with your tailnet identity
- **Jump hosts and ProxyCommand** — saved-profile jump hosts or explicit `ProxyCommand` routes
- **Host-key verification** — unknown hosts ask for a decision; a changed key blocks the connection; passwords and passphrases live in macOS Keychain

### File browsing

- **Decoupled dual-pane layout** — open local folders or remote servers in either pane with independent back/forward history, breadcrumbs, and go-to-path
- **Virtualized lists** — stays responsive at 10 000 entries
- **Filtering, sorting, multi-select** — Finder-style type-select, plus per-tab sorting and hidden-file visibility (including macOS `UF_HIDDEN`; Settings controls defaults for new tabs)
- **File actions** — rename, new folder, delete, copy path; Show in Finder for local files
- **Native context menus** — presented through AppKit for file lists, tabs, and text inputs

### Transfers

- **Four-way dual-pane transfers** — supports `Local ↔ Remote` uploads and downloads (in either left/right orientation), offline `Local ↔ Local` copies, and `Remote ↔ Remote` streaming relays (same-server or cross-server, bounded ≤ 8 MiB in memory without staging to local disk)
- **Directory plans** — directory transfers modeled as plans with streamed progress
- **Pipelined I/O** — 16 in-flight 256 KiB reads/writes, up to 8 concurrent jobs per plan and 12 globally (default 9 channels per physical SSH connection)
- **Bastion-compatible** — adaptive per-connection channel concurrency and automatic `hardlink → rename` fallback for gateways that reject `hardlink@openssh.com`
- **Conflict handling** — per-file decisions with "apply to all" scoped to the current plan; cancellation and retry at any stage
- **Transfer drawer** — process-wide, shared across every window
- **Symlinks** — copied as links, never dereferenced; metadata failures surface as warnings

### Remote editing

- Double-click, `↩`, or the context menu opens a remote file as a temporary local copy in your editor
- A `●` marker tracks unsaved copies; uploads are always an explicit action
- **Upload Changes** checks live remote metadata first and offers a conflict decision when it detects a change
- Per-glob editor rules and dirty-state tracking in the status bar
- Sibling tabs connected to the same server show a read-only `Editing in another tab` indicator for files already open for editing elsewhere

### Interface

- Light and Dark themes (macOS native palette, compatible with One Light / One Dark aliases), following the system or pinned
- Command palette (`⌘⇧P`) for app-level actions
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

A fresh window opens with a local folder on the left and an empty launcher on the right. Either pane can connect to a server:

1. Press `⌘T` (or click `+`) to open a new tab in the focused pane.
2. Click **Connect…** in the launcher — or choose from **Recent Connections** or **Servers**.
3. Enter server details — or click **Import from SSH Config** to prefill from `~/.ssh/config`.
4. Choose a sign-in method and connect.

The first connection to an unknown host shows the key type and SHA-256 fingerprint. **Trust and Save** is an explicit action.

### Keyboard shortcuts

| Action | Key |
|---|---|
| New / close window | `⌘N` / `⌘⇧W` |
| New / close tab (focused pane) | `⌘T` / `⌘W` |
| Next / previous tab (focused pane) | `⌘⇧]` / `⌘⇧[` |
| MRU tab switcher (focused pane) | `⌃Tab` |
| Focus left / right pane | `⌘1` / `⌘2` |
| Parent directory | `⌘↑` |
| Back / forward | `⌘[` / `⌘]` |
| Go to path | `⌘⇧G` |
| Filter files | `⌘F` |
| Toggle hidden files (active tab) | `⌘⇧.` |
| Open / rename | `↩` / `F2` |
| New folder / delete | `⌘⇧N` / `⌘⌫` |
| Copy path | `⌘⇧C` |
| Copy / paste across panes | `⌘C` / `⌘V` |
| Upload / download selected (`Local ↔ Remote`) | `⌘U` / `⌘D` |
| Upload edited file | `⌘⇧U` |
| Cancel all transfers | `⌘.` |
| Toggle transfer drawer | `⌘J` |
| Refresh / reconnect | `⌘R` / `⌘⇧R` |
| Command palette | `⌘⇧P` |
| Settings | `⌘,` |

Most commands also appear in the menu bar and command palette (`⌘⇧P`), including **Transfer to Opposite Pane**, **Move Tab to Opposite Pane**, and **Swap Active Tabs**.

---

## Architecture

macSFTP is organized as a Cargo workspace. The main crates:

| Crate | Role |
|---|---|
| `macsftp-app` | GPUI application entry, windows, actions, UI event wiring |
| `macsftp-core` | Business models and state machines (no GPUI, no russh) |
| `macsftp-sftp` | `russh` / `russh-sftp` adapter, Tokio runtime, transfer engine |
| `macsftp-ui` | Reusable GPUI components and theme |
| `macsftp-native-menu` | Isolated macOS AppKit context menu presenter |
| `macsftp-storage` | Profiles, `known_hosts`, Keychain references, session persistence |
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
