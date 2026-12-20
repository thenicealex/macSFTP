#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
build_dir="$repo_root/build"
bundle_dir="$build_dir/macSFTP.app"

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "error: DMG packaging requires macOS" >&2
    exit 1
fi

package_id="$(cargo pkgid --manifest-path "$repo_root/Cargo.toml" -p macsftp-app)"
package_version="${package_id##*@}"

# Optional first argument lets release-candidate builds carry their full label
# (e.g. `bash scripts/build_dmg.sh v0.9.0-rc.1` -> `macSFTP-0.9.0-rc.1-arm64.dmg`).
label="${1:-$package_version}"
label="${label#v}"
base_label="${label%%-rc.*}"
if [[ "$base_label" != "$package_version" ]]; then
    echo "error: DMG label $label does not match Cargo workspace version $package_version" >&2
    exit 1
fi

arch="$(uname -m)"
dmg_name="macSFTP-${label}-${arch}.dmg"
dmg_path="$build_dir/$dmg_name"
checksum_path="$build_dir/SHA256SUMS.txt"

bash "$repo_root/scripts/build_app.sh"

# Ad-hoc sign the unsigned bundle so Apple Silicon macOS runs it cleanly once
# the user bypasses Gatekeeper quarantine.
codesign --force --deep --sign - "$bundle_dir"
codesign --verify --deep --strict "$bundle_dir"

staging_dir="$(mktemp -d "${TMPDIR:-/tmp}/macsftp-dmg.XXXXXX")"
cleanup() {
    rm -rf "$staging_dir"
}
trap cleanup EXIT

cp -R "$bundle_dir" "$staging_dir/macSFTP.app"
ln -s /Applications "$staging_dir/Applications"

rm -f "$dmg_path"
if diskutil help image create from >/dev/null 2>&1; then
    diskutil image create from \
        --format UDZO \
        --volname "macSFTP" \
        "$staging_dir" \
        "$dmg_path" >/dev/null
else
    hdiutil create \
        -volname "macSFTP" \
        -srcfolder "$staging_dir" \
        -ov \
        -format UDZO \
        "$dmg_path" >/dev/null
fi

(cd "$build_dir" && shasum -a 256 "$dmg_name" > "$checksum_path")

echo "Built unsigned (ad-hoc signed) DMG: $dmg_path"
cat "$checksum_path"
