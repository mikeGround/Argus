#!/usr/bin/env bash
# Installs a release build of Argus for the current user, with its menu entry
# and icon. Nothing needs root: the program goes to ~/.local/opt/argus, the
# entry to ~/.local/share.
#
#   node scripts/build.mjs
#   scripts/install-linux.sh               # install or update
#   scripts/install-linux.sh --uninstall   # remove what this installed
#   scripts/install-linux.sh --from DIR    # take the programs from DIR
#
# argus-helperd sits next to argus: Settings → Permissions installs the
# privileged service from that copy.
set -euo pipefail

ID=dev.argus.taskmanager
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
FROM=$ROOT/target/release
: "${HOME:?HOME is not set}"
DATA=${XDG_DATA_HOME:-$HOME/.local/share}
APP_DIR=$HOME/.local/opt/argus
BIN_LINK=$HOME/.local/bin/argus
DESKTOP=$DATA/applications/$ID.desktop
ICON=$DATA/icons/hicolor/scalable/apps/$ID.svg
PROGRAMS=(argus argus-helperd)
DOCS=(LICENSE THIRD-PARTY-NOTICES.txt)

refresh() {
    if command -v update-desktop-database >/dev/null; then
        update-desktop-database -q "$DATA/applications" || true
    fi
    if command -v gtk-update-icon-cache >/dev/null; then
        gtk-update-icon-cache -q -t "$DATA/icons/hicolor" || true
    fi
}

uninstall() {
    rm -f "${DATA:?}/applications/${ID:?}.desktop" "${DATA:?}/icons/hicolor/scalable/apps/${ID:?}.svg"
    # Only this installation's link: another program may be called argus too.
    if [[ -L $BIN_LINK && $(readlink "$BIN_LINK") == "$APP_DIR/argus" ]]; then
        rm -f "${HOME:?}/.local/bin/argus"
    fi
    for name in "${PROGRAMS[@]}" "${DOCS[@]}"; do
        rm -f "${APP_DIR:?}/${name:?}" "${APP_DIR:?}/.${name:?}.new"
    done
    if [[ -d $APP_DIR ]]; then
        rmdir "$APP_DIR" 2>/dev/null || echo "Kept $APP_DIR: it has other files." >&2
    fi
    refresh
    echo "Argus removed. Settings and history stay in ${XDG_CONFIG_HOME:-$HOME/.config}/$ID and $DATA/$ID."
    if [[ -e /etc/systemd/system/argus-helper.service ]]; then
        echo "The privileged service is still installed. To remove it:"
        echo "  pkexec /usr/local/libexec/argus-helperd uninstall"
    fi
}

while (($#)); do
    case $1 in
        --uninstall) uninstall; exit 0 ;;
        --from) FROM=$(cd "${2:?--from needs a folder}" && pwd); shift 2 ;;
        *) sed -n '2,13s/^# \{0,1\}//p' "${BASH_SOURCE[0]}" >&2; exit 2 ;;
    esac
done

for name in "${PROGRAMS[@]}"; do
    [[ -x $FROM/$name ]] || {
        echo "Missing $FROM/$name: run node scripts/build.mjs" >&2
        exit 1
    }
done

mkdir -p "$APP_DIR" "$(dirname "$BIN_LINK")" "$(dirname "$DESKTOP")" "$(dirname "$ICON")"
# Copy beside, then rename: a running Argus keeps its old file and the next
# start takes the new one.
for name in "${PROGRAMS[@]}"; do
    install -m755 "$FROM/$name" "$APP_DIR/.$name.new"
    mv -f "$APP_DIR/.$name.new" "$APP_DIR/$name"
done
for name in "${DOCS[@]}"; do
    install -m644 "$ROOT/$name" "$APP_DIR/$name"
done
if [[ ! -e $BIN_LINK || -L $BIN_LINK ]]; then
    ln -sfn "$APP_DIR/argus" "$BIN_LINK"
else
    echo "Kept $BIN_LINK: it is not a link." >&2
fi
install -m644 "$ROOT/resources/logo.svg" "$ICON"

# Quoted as the Desktop Entry specification asks, for a folder with spaces.
program=$(printf '%s' "$APP_DIR/argus" | sed -e 's/\\/\\\\\\\\/g' -e 's/["$`]/\\\\&/g' -e 's/%/%%/g')
while IFS= read -r line; do
    [[ $line == Exec=* ]] && line="Exec=\"$program\""
    printf '%s\n' "$line"
done < "$ROOT/packaging/linux/argus.desktop.in" > "$DESKTOP"
chmod 644 "$DESKTOP"
refresh
echo "Argus installed in $APP_DIR; menu entry $DESKTOP"
