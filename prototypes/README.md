# UI prototypes

Static HTML explorations for macSFTP interface decisions. This folder is separate from the GPUI app and from `website/`.

## Open

Open `prototypes/index.html` in a browser, or serve the folder:

```bash
python3 -m http.server --directory prototypes 4173
```

Then visit `http://127.0.0.1:4173/`.

## What belongs here

- New layouts, empty states, modals, and flows that are not decided yet
- Light and dark tokens from `DESIGN.md`
- Compact `720×480` and wider window checks

Clicks only switch fake prototype state. There is no SSH connection, Keychain access, or transfer engine.

## What does not belong here

- A second long-lived copy of the shipped workspace
- Marketing pages; those stay in `website/`
- Product behavior, host-key policy, or persistence

## After a decision

Implement the accepted direction in `crates/ui` and `crates/app`. Record the shipped appearance in `docs/visual-evidence/`. The matching exploration can then stop being updated.

Token values live in `DESIGN.md`. `tokens.css` is a preview copy and must stay aligned with that file and `crates/ui/src/theme.rs`.
