#!/bin/sh
# Module: mirante.build
# Purpose: Builds, tests and packages Mirante as a .deb for Ubuntu, Debian and Mint.
# Created: 2026-11-16
# Architecture: The binaries need only glibc 2.34, so one build serves every
# distribution in packaging/debian/targets; each gets its own .deb with that
# system's package names. Needs rustup's stable toolchain, libgtk-3-dev and
# dpkg-deb. Outputs dist/mirante_<version>+<distro>_<arch>.deb, their checksums
# in dist/SHA256SUMS, one dist/plugins/<id>.mirante-plugin bundle per format,
# and target/plugins.
set -eu
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
FORMATS="avif bmp cdr heic jpeg png psd raw svg tiff webp"

cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --workspace

ADMIN=target/release/mirante-plugin-admin
rm -rf target/plugins dist/plugins
mkdir -p target/plugins dist/plugins
for format in $FORMATS; do
    executable="mirante-plugin-$format"
    mkdir -p "target/plugins/$format"
    install -m 755 "target/release/$executable" "target/plugins/$format/"
    "target/release/$executable" manifest > "target/plugins/$format/plugin.ini"
    chmod 644 "target/plugins/$format/plugin.ini"
    "$ADMIN" pack "target/plugins/$format" "dist/plugins/$format.mirante-plugin"
done

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
ARCH=$(dpkg --print-architecture)
# Staged outside the checkout: dpkg-deb needs exact modes, which NTFS or FAT drives cannot keep.
STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
ROOT="$STAGE/mirante"
mkdir -p "$ROOT/DEBIAN" "$ROOT/usr/bin" "$ROOT/usr/lib/mirante" \
    "$ROOT/usr/share/applications" "$ROOT/usr/share/icons/hicolor/scalable/apps" \
    "$ROOT/usr/share/polkit-1/actions" "$ROOT/usr/share/doc/mirante"

install -m 755 target/release/mirante "$ROOT/usr/bin/mirante"
install -m 755 "$ADMIN" "$ROOT/usr/lib/mirante/"
for format in $FORMATS; do
    mkdir -p "$ROOT/usr/lib/mirante/plugins/$format"
    install -m 755 "target/plugins/$format/mirante-plugin-$format" "$ROOT/usr/lib/mirante/plugins/$format/"
    install -m 644 "target/plugins/$format/plugin.ini" "$ROOT/usr/lib/mirante/plugins/$format/"
done
install -m 644 packaging/icons/io.github.mirante.Viewer.svg "$ROOT/usr/share/icons/hicolor/scalable/apps/"
install -m 644 packaging/io.github.mirante.plugins.policy "$ROOT/usr/share/polkit-1/actions/"
install -m 644 assets/flags/COPYING.flag-icons "$ROOT/usr/share/doc/mirante/"
MIME_TYPES=$(sed -n 's/^mime-types=//p' target/plugins/*/plugin.ini | tr ';' '\n' | sort -u | sed 's/$/;/' | tr -d '\n')
sed "s|@MIME_TYPES@|$MIME_TYPES|" packaging/io.github.mirante.Viewer.desktop.in \
    > "$ROOT/usr/share/applications/io.github.mirante.Viewer.desktop"
chmod 644 "$ROOT/usr/share/applications/io.github.mirante.Viewer.desktop"
install -m 755 packaging/debian/postinst packaging/debian/prerm packaging/debian/postrm "$ROOT/DEBIAN/"

rm -f dist/mirante_*.deb
find "$ROOT" -type d -exec chmod 755 {} +
grep -v '^#' packaging/debian/targets | while IFS='|' read -r distro depends; do
    [ -n "$distro" ] || continue
    sed -e "s/@VERSION@/$VERSION+$distro/" -e "s/@ARCH@/$ARCH/" -e "s/@DEPENDS@/$depends/" \
        packaging/debian/control.in > "$ROOT/DEBIAN/control"
    dpkg-deb --root-owner-group --build "$ROOT" "dist/mirante_${VERSION}+${distro}_${ARCH}.deb"
done
(cd dist && sha256sum mirante_*.deb > SHA256SUMS)
