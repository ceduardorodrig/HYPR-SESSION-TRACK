#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BINDIR="${BINDIR:-/usr/local/bin}"
SYSTEMD_USER_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"

cd "$ROOT_DIR"

echo "Building release binary..."
cargo build --release

install -d "$BINDIR"
install -m 0755 target/release/session-track "$BINDIR/session-track"
ln -sfn session-track "$BINDIR/hypr-session-track"
echo "Installed binary to $BINDIR/session-track (symlink: $BINDIR/hypr-session-track)"

install -d "$SYSTEMD_USER_DIR"
sed "s|@BINDIR@|$BINDIR|g" systemd/hypr-session-track.service.in \
  > "$SYSTEMD_USER_DIR/hypr-session-track.service"
echo "Installed unit to $SYSTEMD_USER_DIR/hypr-session-track.service"

echo
echo "Next steps:"
echo "  systemctl --user daemon-reload"
echo "  systemctl --user enable --now hypr-session-track.service"
