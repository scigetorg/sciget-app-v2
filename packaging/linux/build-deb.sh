#!/usr/bin/env bash
set -euo pipefail

# Builds a .deb package for sciget-app-v2.
# Usage: ./packaging/linux/build-deb.sh <VERSION> <ARCH: amd64|arm64> <APP_BIN> <OUT_DEB> [NDAPPX_BIN]

RAW_VERSION="${1:?version required}"
ARCH="${2:?arch required (amd64|arm64)}"
APP_BIN="${3:?app binary path required}"
OUT_DEB="${4:?output .deb path required}"
NDAPPX_BIN="${5:-}"

# Debian sorts `~` strictly BEFORE the final release (0.1.0~alpha.1 < 0.1.0), whereas
# `-` starts a Debian revision (0.1.0-alpha.1 > 0.1.0). Convert semver pre-release `-` -> `~`.
DEB_VERSION="${RAW_VERSION/-/\~}"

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
  "$STAGE/usr/share/applications" \
  "$STAGE/usr/share/icons" \
  "$STAGE/usr/share/icons/hicolor" \
  "$STAGE/usr/share/icons/hicolor/512x512" \
  "$STAGE/usr/share/icons/hicolor/512x512/apps"
install -m 0755 "$APP_BIN" "$STAGE/usr/bin/sciget-app-v2"
install -m 0644 "$(dirname "$0")/org.sciget.desktop.desktop" "$STAGE/usr/share/applications/org.sciget.desktop.desktop"
install -m 0644 "$(dirname "$0")/sciget-app-v2.apparmor" "$STAGE/etc/apparmor.d/sciget-app-v2"
ICON_PNG="$(dirname "$0")/../../assets/icons/icon.png"
if [ -f "$ICON_PNG" ]; then
  install -m 0644 "$ICON_PNG" "$STAGE/usr/share/icons/hicolor/512x512/apps/org.sciget.desktop.png"
fi

if [ -n "$NDAPPX_BIN" ] && [ -f "$NDAPPX_BIN" ]; then
  install -d -m 0755 "$STAGE/usr/libexec" "$STAGE/usr/libexec/sciget"
  install -m 0755 "$NDAPPX_BIN" "$STAGE/usr/libexec/sciget/NeurodeskAppX"
fi

DEPENDS="libwebkit2gtk-4.1-0, libgtk-3-0"
if command -v dpkg-shlibdeps >/dev/null 2>&1 && head -c 4 "$APP_BIN" | grep -q $'\x7fELF'; then
  SHLIB_DIR="$(mktemp -d)"
  mkdir -p "$SHLIB_DIR/debian"
  cat > "$SHLIB_DIR/debian/control" <<'EOF'
Source: sciget-app-v2
Maintainer: SciGet Contributors <info@neurodesk.org>

Package: sciget-app-v2
Architecture: any
EOF
  if SHLIB_OUT="$(cd "$SHLIB_DIR" && dpkg-shlibdeps -O "$STAGE/usr/bin/sciget-app-v2" 2>/dev/null)"; then
    DETECTED="${SHLIB_OUT#shlibs:Depends=}"
    if [ -n "$DETECTED" ]; then
      DEPENDS="$DETECTED"
    fi
  fi
  rm -rf "$SHLIB_DIR"
fi

cat > "$STAGE/DEBIAN/control" <<EOF
Package: sciget-app-v2
Version: ${DEB_VERSION}
Section: science
Priority: optional
Architecture: ${ARCH}
Depends: ${DEPENDS}
Maintainer: SciGet Contributors <info@neurodesk.org>
Description: Native Rust desktop launcher for Sciget and Neurodesktop
 Built with Rune and NeurodeskAppX --headless, supporting Built-in VMs,
 Docker, Podman, and in-app JupyterLab.
EOF

cat > "$STAGE/DEBIAN/conffiles" <<EOF
/etc/apparmor.d/sciget-app-v2
EOF

cat > "$STAGE/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "configure" ] && command -v apparmor_parser >/dev/null 2>&1; then
  if command -v aa-enabled >/dev/null 2>&1 && aa-enabled --quiet 2>/dev/null; then
    # Only load the AppArmor 4.0 profile if abi/4.0 exists (Ubuntu 24.04+).
    if [ -e /etc/apparmor.d/abi/4.0 ]; then
      apparmor_parser -r -T -W /etc/apparmor.d/sciget-app-v2 || true
    fi
  fi
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t /usr/share/icons/hicolor >/dev/null 2>&1 || true
fi
exit 0
EOF
chmod 0755 "$STAGE/DEBIAN/postinst"

cat > "$STAGE/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "remove" ] || [ "$1" = "purge" ]; then
  if command -v apparmor_parser >/dev/null 2>&1 && command -v aa-enabled >/dev/null 2>&1 && aa-enabled --quiet 2>/dev/null; then
    apparmor_parser -R /etc/apparmor.d/sciget-app-v2 2>/dev/null || true
  fi
  if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t /usr/share/icons/hicolor >/dev/null 2>&1 || true
  fi
fi
exit 0
EOF
chmod 0755 "$STAGE/DEBIAN/postrm"

mkdir -p "$(dirname "$OUT_DEB")"
dpkg-deb --build --root-owner-group "$STAGE" "$OUT_DEB"
echo "Built Debian package: $OUT_DEB (version ${DEB_VERSION})"
