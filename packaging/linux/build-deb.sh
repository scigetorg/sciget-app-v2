#!/usr/bin/env bash
set -euo pipefail

# Builds a .deb package for sciget-app-v2.
# Usage: ./packaging/linux/build-deb.sh <VERSION> <ARCH: amd64|arm64> <APP_BIN> <OUT_DEB> [NDAPPX_BIN]

VERSION="${1:?version required}"
ARCH="${2:?arch required (amd64|arm64)}"
APP_BIN="${3:?app binary path required}"
OUT_DEB="${4:?output .deb path required}"
NDAPPX_BIN="${5:-}"

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
chmod 0755 "$STAGE"

install -d -m 0755 \
  "$STAGE/DEBIAN" \
  "$STAGE/etc" \
  "$STAGE/etc/apparmor.d" \
  "$STAGE/usr" \
  "$STAGE/usr/bin" \
  "$STAGE/usr/share" \
  "$STAGE/usr/share/applications"
install -m 0755 "$APP_BIN" "$STAGE/usr/bin/sciget-app-v2"
install -m 0644 "$(dirname "$0")/org.sciget.desktop.desktop" "$STAGE/usr/share/applications/org.sciget.desktop.desktop"
install -m 0644 "$(dirname "$0")/sciget-app-v2.apparmor" "$STAGE/etc/apparmor.d/sciget-app-v2"

if [ -n "$NDAPPX_BIN" ] && [ -f "$NDAPPX_BIN" ]; then
  install -d -m 0755 "$STAGE/usr/libexec" "$STAGE/usr/libexec/sciget"
  install -m 0755 "$NDAPPX_BIN" "$STAGE/usr/libexec/sciget/NeurodeskAppX"
fi

cat > "$STAGE/DEBIAN/control" <<EOF
Package: sciget-app-v2
Version: ${VERSION}
Section: science
Priority: optional
Architecture: ${ARCH}
Depends: libwebkit2gtk-4.1-0, libgtk-3-0
Maintainer: SciGet Contributors <info@neurodesk.org>
Description: Native Rust desktop launcher for Sciget and Neurodesktop
 Built with Rune and NeurodeskAppX --headless, supporting Built-in VMs,
 Docker, Podman, and in-app JupyterLab.
EOF

mkdir -p "$(dirname "$OUT_DEB")"
dpkg-deb --build --root-owner-group "$STAGE" "$OUT_DEB"
echo "Built Debian package: $OUT_DEB"
