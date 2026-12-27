# Release process

The workspace version in the root `Cargo.toml` is the single product-version
source. Every first-party crate inherits it; About uses `CARGO_PKG_VERSION`, and
`scripts/build_app.sh` injects the app package version into `Info.plist`.

## Versioning

Releases follow Semantic Versioning (`MAJOR.MINOR.PATCH`):

- **Major (`X.0.0`)**: breaking API change
- **Minor (`0.Y.0`)**: non-breaking API change
- **Patch (`0.0.Z`)**: bug fixes

## Tags

- Release candidate: `vX.Y.Z-rc.N`
- Final release: `vX.Y.Z`
- Tags are annotated. Git tag signing is optional until a signing policy is
  adopted.
- A tag never publishes an application binary automatically.

The project currently builds an unsigned app bundle. Until Developer ID
signing and notarization are enabled, a passing tag means the source and release
gates passed; it does not make the bundle suitable for public distribution.

## Preparing a release

1. Set `workspace.package.version` in the root `Cargo.toml` and refresh
   `Cargo.lock`.
2. Move the relevant `CHANGELOG.md` entries from `Unreleased` into
   `## [X.Y.Z] - YYYY-MM-DD` for a final release. Release candidates may keep
   the entries under `Unreleased`.
3. Confirm that `README.md` (and its `README.zh-CN.md`, `README.ja.md`,
   `README.ko.md` translations), `CONTRIBUTING.md`, `SECURITY.md`, and the
   current documents indexed by `docs/README.md` describe the release
   candidate. Do not rewrite evidence files for already published versions.
4. Copy `docs/release-evidence/template.md` to
   `docs/release-evidence/vX.Y.Z.md`, complete every check, and set
   `Status: PASS`.
5. Run the automated gates documented in the evidence. Native GUI manual
   acceptance is not a release gate; optional manual checks may be recorded
   separately and must not be reported as performed when skipped.
6. Run `bash scripts/check_release.sh vX.Y.Z` (or the release-candidate tag).
7. Commit the release metadata, then create an annotated tag.

Never edit a published tag. Fix the issue, increment the version, and produce a
new release candidate or patch release.
