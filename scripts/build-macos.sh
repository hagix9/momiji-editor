#!/usr/bin/env bash
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
: "${CARGO_TARGET_DIR:?Set CARGO_TARGET_DIR to a build directory}"
bundle="${1:-$root/target/phase-3/Momiji Editor.app}"
feature=native
identifier=org.momijieditor.app
if [[ "${2:-}" == "--fixture" ]]; then
    feature=gui-test
    identifier=invalid.example.momiji.phase3-test
fi
case "${MOMIJI_BUILD_PROFILE:-dev}" in
    dev) profile=dev; output=debug ;;
    release) profile=release; output=release ;;
    *) printf 'Unsupported MOMIJI_BUILD_PROFILE\n' >&2; exit 2 ;;
esac
# Phase 8-11-1: a release build maps the build machine's paths (the checkout and
# the Cargo registry, which holds the user name) to fixed neutral prefixes, so the
# product binary carries no local absolute path. The paths contain spaces, so the
# flags go through CARGO_ENCODED_RUSTFLAGS (0x1f separated). Other RUSTFLAGS would
# be silently replaced, so a release build refuses them (fail closed).
if [[ "$profile" == release ]]; then
    if [[ -n "${RUSTFLAGS:-}" || -n "${CARGO_ENCODED_RUSTFLAGS:-}" ]]; then
        printf 'Release build refuses RUSTFLAGS/CARGO_ENCODED_RUSTFLAGS (path remapping)\n' >&2
        exit 2
    fi
    registry_src="${CARGO_HOME:-$HOME/.cargo}/registry/src"
    sep=$'\x1f'
    export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=$registry_src=/cargo/registry/src${sep}--remap-path-prefix=$root=/momiji"
fi
cargo build --locked --profile "$profile" -p momiji-app --features "$feature" --bin momiji
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources"
install -m 0755 "$CARGO_TARGET_DIR/$output/momiji" "$bundle/Contents/MacOS/momiji"
install -m 0644 "$root/assets/branding/momiji-icon.icns" "$bundle/Contents/Resources/momiji-icon.icns"
install -m 0644 "$root/assets/branding/momiji-mark.svg" "$bundle/Contents/Resources/momiji-mark.svg"
# Bundle localizations (Phase 8-6-2C-2 additional instruction): without these keys
# macOS falls back to English for native dialogs (NSSavePanel etc.) even on a
# Japanese system. Japanese-first policy: ja is the development region.
rm -rf "$bundle/Contents/Resources/ja.lproj" "$bundle/Contents/Resources/en.lproj"
cp -R "$root/assets/localization/ja.lproj" "$bundle/Contents/Resources/ja.lproj"
cp -R "$root/assets/localization/en.lproj" "$bundle/Contents/Resources/en.lproj"
# Phase 8-6-NAS-FREEZE: libsmb2 is no longer built or bundled. A bundle
# directory reused from an earlier build may still hold its dylib; remove it
# (and the Frameworks folder when that leaves it empty) before sealing.
rm -f "$bundle/Contents/Frameworks/libsmb2.dylib"
rmdir "$bundle/Contents/Frameworks" 2>/dev/null || true
# Phase 8-8-3: text document types for Finder "Open With" only. LSHandlerRank
# Alternate never takes over the default app; no all-files (public.data /
# public.item) type is declared.
cat > "$bundle/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>momiji</string>
<key>CFBundleName</key><string>Momiji Editor</string>
<key>CFBundleIconFile</key><string>momiji-icon</string>
<key>CFBundleIconName</key><string>momiji-icon</string>
<key>CFBundleDisplayName</key><string>Momiji Editor</string>
<key>CFBundleIdentifier</key><string>$identifier</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>0.1.0</string>
<key>CFBundleShortVersionString</key><string>0.1.0</string>
<key>NSHighResolutionCapable</key><true/>
<key>NSLocalNetworkUsageDescription</key><string>Only while LAN Sharing is on, Momiji Editor looks for other Momiji Editors on this network to exchange text and files.</string>
<key>NSBonjourServices</key>
<array>
<string>_momiji-share._tcp</string>
</array>
<key>CFBundleDevelopmentRegion</key><string>ja</string>
<key>CFBundleLocalizations</key>
<array>
<string>ja</string>
<string>en</string>
</array>
<key>CFBundleDocumentTypes</key>
<array>
<dict>
<key>CFBundleTypeName</key><string>Text Document</string>
<key>CFBundleTypeRole</key><string>Editor</string>
<key>LSHandlerRank</key><string>Alternate</string>
<key>LSItemContentTypes</key>
<array>
<string>public.plain-text</string>
<string>public.utf8-plain-text</string>
<string>public.utf16-plain-text</string>
<string>net.daringfireball.markdown</string>
<string>public.json</string>
<string>public.xml</string>
<string>public.yaml</string>
<string>public.comma-separated-values-text</string>
<string>public.tab-separated-values-text</string>
<string>public.log</string>
<string>public.source-code</string>
<string>public.shell-script</string>
</array>
</dict>
</array>
</dict></plist>
PLIST
/usr/bin/codesign --force --sign - --identifier "$identifier" "$bundle"
/usr/bin/codesign --verify --strict "$bundle"
printf '%s\n' "$bundle"
