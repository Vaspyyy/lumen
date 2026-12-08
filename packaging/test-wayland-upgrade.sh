#!/bin/sh
# Exercise the release entry point with disposable installs and a Unix socket.
set -eu

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
root=$(mktemp -d)
trap 'rm -rf -- "$root"' EXIT
trap 'exit 130' INT TERM HUP

release=$root/release
mkdir -p "$release/icons" "$root/home/bin" "$root/runtime"
cp "$here/install.sh" "$release/install.sh"
export HOME=$root/home XDG_DATA_HOME=$root/home/data XDG_CONFIG_HOME=$root/home/config
export LUMEN_BIN_DIR=$HOME/bin LUMEN_DAEMON=0 LUMEN_AUTO_UPDATE=0
export XDG_RUNTIME_DIR=$root/runtime
unset WAYLAND_DISPLAY XDG_SESSION_TYPE DISPLAY

fixture() {
    printf '#!/bin/sh\n# ✦ lumen\nprintf "lumen %s\\n"\n' "$2" >"$1"
    chmod +x "$1"
}

fixture "$root/old" 0.8.0
fixture "$release/lumen" 0.9.2
printf '[Desktop Entry]\nExec=lumen\nIcon=lumen\nCategories=System;TerminalEmulator;\n' >"$release/lumen.desktop"
for size in 32 48 64 128 256 512; do
    : >"$release/icons/lumen-$size.png"
done

blocked() {
    if sh "$release/install.sh" </dev/null >"$root/out" 2>&1; then
        printf 'The installer unexpectedly upgraded lumen.\n' >&2
        cat "$root/out" >&2
        exit 1
    fi
    grep -F 'Update skipped: lumen 0.9.2 requires Wayland.' "$root/out"
    cmp "$root/old" "$LUMEN_BIN_DIR/lumen"
    [ ! -e "$XDG_DATA_HOME/applications/lumen.desktop" ]
}

cp "$root/old" "$LUMEN_BIN_DIR/lumen"
DISPLAY=:1 XDG_SESSION_TYPE=x11 blocked
blocked
WAYLAND_DISPLAY=missing XDG_SESSION_TYPE=wayland blocked

# Stand in for a compositor's socket without launching a GUI.
python3 - "$XDG_RUNTIME_DIR/wayland-test" <<'PYTHON'
import os
import stat
import sys
os.mknod(sys.argv[1], stat.S_IFSOCK | 0o600)
PYTHON
WAYLAND_DISPLAY=wayland-test XDG_SESSION_TYPE=x11 blocked
WAYLAND_DISPLAY=wayland-test XDG_SESSION_TYPE=wayland sh "$release/install.sh" >"$root/out" 2>&1
cmp "$release/lumen" "$LUMEN_BIN_DIR/lumen"

# Once migrated, a later unattended 0.9.x update must still work.
fixture "$release/lumen" 0.9.3
sh "$release/install.sh" </dev/null >"$root/out" 2>&1
cmp "$release/lumen" "$LUMEN_BIN_DIR/lumen"

# Fresh installs and intentional downgrades are outside the migration gate.
fixture "$release/lumen" 0.8.0
sh "$release/install.sh" </dev/null >"$root/out" 2>&1
cmp "$release/lumen" "$LUMEN_BIN_DIR/lumen"
rm "$LUMEN_BIN_DIR/lumen"
fixture "$release/lumen" 0.9.2
sh "$release/install.sh" </dev/null >"$root/out" 2>&1
cmp "$release/lumen" "$LUMEN_BIN_DIR/lumen"
printf 'Wayland upgrade guard: all cases passed.\n'
