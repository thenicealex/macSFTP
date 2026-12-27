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

# Canonical DMG layout constants (passed to both generate_dmg_background.swift
# and Finder's AppleScript layout step so background artwork and icon positions
# stay aligned from a single source).
dmg_volname="macSFTP"
dmg_canvas_width=660
dmg_canvas_height=440
dmg_titlebar_height=28
dmg_win_left=200
dmg_win_top=160
dmg_icon_size=128
dmg_text_size=13
dmg_app_x=185
dmg_app_y=248
dmg_apps_x=475
dmg_apps_y=248

mount_point="/Volumes/$dmg_volname"
if [[ -e "$mount_point" ]]; then
    echo "error: $mount_point is already mounted; eject it before building the DMG" >&2
    exit 1
fi

bash "$repo_root/scripts/build_app.sh"

# Ad-hoc sign the unsigned bundle so Apple Silicon macOS runs it cleanly once
# the user bypasses Gatekeeper quarantine.
codesign --force --deep --sign - "$bundle_dir"
codesign --verify --deep --strict "$bundle_dir"

staging_dir="$(mktemp -d "${TMPDIR:-/tmp}/macsftp-dmg.XXXXXX")"
attached_device=""
cleanup() {
    if [[ -n "$attached_device" ]]; then
        diskutil eject force "$attached_device" >/dev/null 2>&1 \
            || hdiutil detach -force "$attached_device" >/dev/null 2>&1 \
            || true
        attached_device=""
    fi
    rm -rf "$staging_dir"
}
trap cleanup EXIT

swift "$repo_root/scripts/generate_dmg_background.swift" \
    --output-dir "$staging_dir" \
    --width "$dmg_canvas_width" \
    --height "$dmg_canvas_height" \
    --app-x "$dmg_app_x" \
    --app-y "$dmg_app_y" \
    --apps-x "$dmg_apps_x" \
    --apps-y "$dmg_apps_y"

tiffutil -cathidpicheck \
    "$staging_dir/background.png" \
    "$staging_dir/background@2x.png" \
    -out "$staging_dir/background-raw.tiff"
tiffutil -lzw \
    "$staging_dir/background-raw.tiff" \
    -out "$staging_dir/background.tiff"

bundle_mb="$(du -sm "$bundle_dir" | awk '{print $1}')"
rw_size_mb="$((bundle_mb + 64))"
rw_dmg_path="$staging_dir/rw.dmg"

use_diskutil_image=0
if diskutil help image create blank >/dev/null 2>&1; then
    use_diskutil_image=1
fi

if [[ "$use_diskutil_image" -eq 1 ]]; then
    diskutil image create blank \
        --format RAW \
        --size "${rw_size_mb}MiB" \
        --volumeName "$dmg_volname" \
        -fs APFS \
        "$rw_dmg_path" >/dev/null
    attach_output="$(diskutil image attach "$rw_dmg_path")"
    attached_device="$(printf '%s\n' "$attach_output" | grep -Eo '(/dev/)?disk[0-9]+' | head -n 1 | sed 's|^/dev/||' || true)"
else
    hdiutil create \
        -size "${rw_size_mb}m" \
        -fs HFS+ \
        -volname "$dmg_volname" \
        -format UDRW \
        -ov \
        "$rw_dmg_path" >/dev/null
    attach_output="$(hdiutil attach -readwrite -noverify -noautoopen "$rw_dmg_path")"
    attached_device="$(printf '%s\n' "$attach_output" | awk '/\/dev\/disk[0-9]+/ {print $1; exit}' | sed -E 's|^/dev/||; s|s[0-9]+$||')"
fi

if [[ -z "$attached_device" ]]; then
    echo "error: failed to determine attached disk device for $rw_dmg_path" >&2
    exit 1
fi

# Wait for Finder/DiskArbitration to expose the writable mount point.
for _ in $(seq 1 50); do
    if [[ -d "$mount_point" ]]; then
        break
    fi
    sleep 0.2
done
if [[ ! -d "$mount_point" ]]; then
    echo "error: timed out waiting for $mount_point to mount" >&2
    exit 1
fi

cp -R "$bundle_dir" "$mount_point/macSFTP.app"
ln -s /Applications "$mount_point/Applications"
mkdir -p "$mount_point/.background"
cp "$staging_dir/background.tiff" "$mount_point/.background/background.tiff"
chflags hidden "$mount_point/.background"

win_right="$((dmg_win_left + dmg_canvas_width))"
win_bottom="$((dmg_win_top + dmg_canvas_height + dmg_titlebar_height))"
gui_manager="$(launchctl managername 2>/dev/null || true)"

if [[ "${MACSFTP_SKIP_DMG_LAYOUT:-0}" != "1" && "$gui_manager" == "Aqua" ]]; then
    osascript - \
        "$dmg_volname" \
        "$dmg_win_left" \
        "$dmg_win_top" \
        "$win_right" \
        "$win_bottom" \
        "$dmg_icon_size" \
        "$dmg_text_size" \
        "$dmg_app_x" \
        "$dmg_app_y" \
        "$dmg_apps_x" \
        "$dmg_apps_y" <<'APPLESCRIPT'
on run argv
    set volName to item 1 of argv
    set winLeft to (item 2 of argv) as integer
    set winTop to (item 3 of argv) as integer
    set winRight to (item 4 of argv) as integer
    set winBottom to (item 5 of argv) as integer
    set iconSize to (item 6 of argv) as integer
    set textSize to (item 7 of argv) as integer
    set appX to (item 8 of argv) as integer
    set appY to (item 9 of argv) as integer
    set appsX to (item 10 of argv) as integer
    set appsY to (item 11 of argv) as integer

    tell application "Finder"
        tell disk volName
            open
            set win to container window
            set current view of win to icon view
            set toolbar visible of win to false
            set statusbar visible of win to false
            try
                set sidebar width of win to 0
            end try
            try
                set pathbar visible of win to false
            end try
            set the bounds of win to {winLeft, winTop, winRight, winBottom}

            set viewOptions to the icon view options of win
            set arrangement of viewOptions to not arranged
            set icon size of viewOptions to iconSize
            set text size of viewOptions to textSize
            set label position of viewOptions to bottom
            set shows icon preview of viewOptions to true
            set shows item info of viewOptions to false
            set background picture of viewOptions to file ".background:background.tiff"

            set position of item "macSFTP.app" of win to {appX, appY}
            set position of item "Applications" of win to {appsX, appsY}

            close
            open
            update without registering applications
            delay 1
            close
        end tell
    end tell
end run
APPLESCRIPT

    for _ in $(seq 1 25); do
        if [[ -f "$mount_point/.DS_Store" ]]; then
            break
        fi
        sleep 0.2
    done
    if [[ ! -f "$mount_point/.DS_Store" ]]; then
        echo "error: Finder did not write $mount_point/.DS_Store" >&2
        exit 1
    fi
else
    echo "warning: skipping Finder .DS_Store layout (Aqua session unavailable or MACSFTP_SKIP_DMG_LAYOUT=1)" >&2
fi

# Apply .VolumeIcon.icns and the custom icon bit *after* Finder writes
# .DS_Store: on macOS 27 APFS, Finder's `update without registering applications`
# can delete `.VolumeIcon.icns` and clear the `C` flag when set beforehand.
cp "$bundle_dir/Contents/Resources/AppIcon.icns" "$mount_point/.VolumeIcon.icns"
if command -v SetFile >/dev/null 2>&1; then
    SetFile -a C "$mount_point"
    SetFile -a V "$mount_point/.VolumeIcon.icns" || true
else
    xattr -wx com.apple.FinderInfo \
        "0000000000000000040000000000000000000000000000000000000000000000" \
        "$mount_point"
fi
chflags hidden "$mount_point/.VolumeIcon.icns"

rm -rf "$mount_point/.fseventsd" "$mount_point/.Trashes" 2>/dev/null || true
sync

if [[ "$use_diskutil_image" -eq 1 ]]; then
    diskutil eject "$attached_device" >/dev/null
else
    hdiutil detach "$attached_device" >/dev/null
fi
attached_device=""

rm -f "$dmg_path"
if [[ "$use_diskutil_image" -eq 1 ]]; then
    diskutil image create from \
        --format UDZO \
        "$rw_dmg_path" \
        "$dmg_path" >/dev/null
else
    hdiutil convert \
        -format UDZO \
        -imagekey zlib-level=9 \
        -ov \
        -o "$dmg_path" \
        "$rw_dmg_path" >/dev/null
fi

(cd "$build_dir" && shasum -a 256 "$dmg_name" > "$checksum_path")

echo "Built unsigned (ad-hoc signed) DMG: $dmg_path"
cat "$checksum_path"
