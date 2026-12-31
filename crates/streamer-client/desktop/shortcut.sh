#!/bin/bash
# The program in the desktop's menu, for this user only: two files in the user's own folder.
#
#   shortcut.sh install [PROGRAM]   PROGRAM: the streamer-client to open; without it, the release
#                                   build of this repository. It is not copied: a new build at the
#                                   same place is what opens next
#   shortcut.sh remove
#
# The name and the icon come from app.env and icon.svg, beside this.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=app.env
. "$here/app.env"
fail() { echo "$1" >&2; exit 1; }
[ "$(id -u)" != 0 ] || fail "not as root: the shortcut is of the user that installs it"
[[ $APP_ID =~ ^[A-Za-z0-9-]+$ ]] || fail "app.env: APP_ID has only letters, digits and hyphens"
data=${XDG_DATA_HOME:-}
[[ $data = /* ]] || data=$HOME/.local/share
entry=$data/applications/$APP_ID.desktop
icon=$data/icons/hicolor/scalable/apps/$APP_ID.svg
# In the entry, to know it is ours
mark="X-Installed-By=$APP_ID/shortcut.sh"
ours() { [ -f "$entry" ] && [ ! -L "$entry" ] && grep -qxF "$mark" "$entry"; }

case "${1:-}" in
install)
    program=$(realpath -e "${2:-$here/../../../target/release/streamer-client}" 2>/dev/null) ||
        fail "there is no program at ${2:-target/release/streamer-client}: build it, or say where it is"
    [ -f "$program" ] && [ -x "$program" ] || fail "$program is not a program"
    # What would need escapes on top of escapes
    [[ $program != *[\"\\\`\$%[:cntrl:]]* ]] || fail "$program: a path with quotes, \\, \$, \` or % cannot be used"
    [ ! -e "$entry" ] || ours || fail "$entry is there, and is not from here: nothing was changed"
    mkdir -p "$(dirname "$entry")" "$(dirname "$icon")"
    install -m 644 "$here/icon.svg" "$icon"
    new=$(mktemp "$entry.XXXXXX")
    cat >"$new" <<END
[Desktop Entry]
Type=Application
Version=1.5
Name=$APP_NAME
Comment=$APP_COMMENT
Exec="$program"
Icon=$APP_ID
Terminal=false
StartupNotify=false
Categories=Network;
$mark
END
    chmod 644 "$new"
    mv "$new" "$entry"
    echo "installed: \"$APP_NAME\" is in the menu"
    ;;
remove)
    [ -e "$entry" ] || [ -L "$entry" ] || { rm -f "$icon"; echo "there was no shortcut"; exit 0; }
    ours || fail "$entry is not from here: nothing was removed"
    rm -f "$entry" "$icon"
    echo "removed. The settings and the log stay where they were"
    ;;
*) fail "usage: shortcut.sh install [PROGRAM] | remove" ;;
esac
