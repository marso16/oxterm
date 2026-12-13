#!/usr/bin/env bash
# Build Oxterm's Windows release files into target/dist:
#
#   oxterm-<version>-x64.msi          installer (per user, no admin rights)
#   oxterm-<version>-windows-x64.zip  the same programs, without installing
#   SHA256SUMS.txt                    checksums of both
#
# Runs on Linux. Needs Rust with the x86_64-pc-windows-gnu target, MinGW
# (gcc-mingw-w64-x86-64) and wixl (from msitools), plus python3 for the zip.
set -euo pipefail

cd "$(dirname "$0")/.."
TARGET=x86_64-pc-windows-gnu
VERSION=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
# Windows Installer versions are plain numbers: drop "-beta.1" and the like.
MSI_VERSION=${VERSION%%[-+]*}

echo "Building Oxterm $VERSION for Windows…"
cargo build --release --locked --target "$TARGET" --bins
BIN="$PWD/target/$TARGET/release"

STAGE="$PWD/target/msi-stage"
DIST="$PWD/target/dist"
rm -rf "$STAGE"
mkdir -p "$STAGE" "$DIST"

# The installer's icon, drawn by the same code as the program's.
cargo run --quiet --locked --example write-icon -- "$STAGE/oxterm.ico"

# The licence page wants RTF: escape RTF's special characters and rejoin the
# hard-wrapped lines into paragraphs, so the text wraps to the dialog.
{
    printf '{\\rtf1\\ansi\\deff0{\\fonttbl{\\f0 Segoe UI;}}\\fs16\n'
    sed -e 's/\\/\\\\/g' -e 's/{/\\{/g' -e 's/}/\\}/g' LICENSE |
        awk 'NF { sub(/^ +/, ""); printf "%s%s", (para ? " " : ""), $0; para = 1; next }
             para { print "\\par\\par"; para = 0 }
             END { if (para) print "\\par" }'
    printf '}\n'
} > "$STAGE/License.rtf"

MSI="oxterm-$VERSION-x64.msi"
ZIP="oxterm-$VERSION-windows-x64.zip"
rm -f "$DIST/$MSI" "$DIST/$ZIP" "$DIST/SHA256SUMS.txt"

# wixl reads License.rtf and oxterm.ico from the directory it runs in.
(cd "$STAGE" && wixl --ext ui --arch x64 \
    -D Version="$MSI_VERSION" -D BinDir="$BIN" \
    -o "$DIST/$MSI" "$OLDPWD/packaging/oxterm.wxs")

cp "$BIN/oxterm.exe" "$BIN/oxterm-cli.exe" "$STAGE/"
cp LICENSE "$STAGE/LICENSE.txt"
(cd "$STAGE" && python3 -m zipfile -c "$DIST/$ZIP" oxterm.exe oxterm-cli.exe LICENSE.txt)

(cd "$DIST" && sha256sum "$MSI" "$ZIP" > SHA256SUMS.txt)
echo
ls -l "$DIST"
