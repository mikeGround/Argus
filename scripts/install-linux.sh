#!/usr/bin/env bash
# Installs a release build of Argus for the current user, with its menu entry
# and icon, so the desktop's application menu lists it. Nothing needs root:
# the program goes to ~/.local/opt/argus, the entry to ~/.local/share.
#
#   cargo build --release -p argus -p argus-helper-linux
#   scripts/install-linux.sh             # install or update
#   scripts/install-linux.sh --uninstall # remove what this installed
#
# argus-helperd sits next to argus: Settings → Permissions installs the
# privileged service from that copy.
set -euo pipefail

ID=dev.argus.taskmanager
ROOT=$(cd "$(dirname "$0")/.." && pwd)
DATA=${XDG_DATA_HOME:-$HOME/.local/share}
APP_DIR=$HOME/.local/opt/argus
BIN_LINK=$HOME/.local/bin/argus
DESKTOP=$DATA/applications/$ID.desktop
ICON=$DATA/icons/hicolor/scalable/apps/$ID.svg

refresh() {
    command -v update-desktop-database >/dev/null && update-desktop-database -q "$DATA/applications" || true
    command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -q -t "$DATA/icons/hicolor" || true
}

if [[ ${1:-} == --uninstall ]]; then
    rm -f "$DESKTOP" "$ICON"
    [[ -L $BIN_LINK ]] && rm -f "$BIN_LINK"
    rm -rf "$APP_DIR"
    refresh
    echo "Argus removed. Settings and history stay in ~/.config/$ID and ~/.local/share/$ID."
    exit 0
fi

for name in argus argus-helperd; do
    [[ -x $ROOT/target/release/$name ]] || {
        echo "Missing target/release/$name: run cargo build --release -p argus -p argus-helper-linux" >&2
        exit 1
    }
done

mkdir -p "$APP_DIR" "$(dirname "$BIN_LINK")" "$(dirname "$DESKTOP")" "$(dirname "$ICON")"
# Copy beside, then rename: a running Argus keeps its old file and the
# next start takes the new one.
for name in argus argus-helperd; do
    install -m755 "$ROOT/target/release/$name" "$APP_DIR/.$name.new"
    mv -f "$APP_DIR/.$name.new" "$APP_DIR/$name"
done
ln -sfn "$APP_DIR/argus" "$BIN_LINK"
install -m644 "$ROOT/resources/logo.svg" "$ICON"

cat > "$DESKTOP" <<EOF
[Desktop Entry]
Type=Application
Name=Argus
GenericName=Task Manager
GenericName[pl]=Menedżer zadań
Comment=Processes, performance, services and startup items
Comment[pl]=Procesy, wydajność, usługi i autostart
Exec=$APP_DIR/argus
Icon=$ID
Terminal=false
Categories=System;Monitor;
Keywords=task;manager;process;monitor;cpu;memory;proces;menedżer;zadań;
StartupNotify=true
StartupWMClass=$ID
EOF
chmod 644 "$DESKTOP"
refresh
echo "Argus installed in $APP_DIR; menu entry $DESKTOP"
