#!/bin/sh
# Tries what a release offers the way its user would, on a clean system: it
# installs it, looks at what arrived, opens lumen on a display nobody sees,
# and removes it again. Run it as root in a container that is thrown away
# afterwards:
#
#   docker run --rm -v "$PWD:/lumen:ro" debian:12 sh /lumen/packaging/verify.sh deb
#
#   deb      the Debian package, on Debian or Ubuntu
#   rpm      the RPM, on Fedora
#   zypper   the RPM, on openSUSE
#   arch     the Arch package, on Arch
#   script   the archive and install.sh, as a user, on Debian or Ubuntu
#
# DIST names another folder than dist/ for the packages.

set -eu

kind=${1:?which one: deb, rpm, zypper, arch or script}
here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
dist=$(CDPATH='' cd -- "${DIST:-$here/../dist}" && pwd)

fail() {
    echo "verify.sh: $*" >&2
    exit 1
}

step() {
    printf '\n== %s\n' "$*"
}

# apt's lists of packages: apt-lists.sh, next to this script, has the
# retries and the other name for Ubuntu's archive.
apt_lists() {
    sh "$here/apt-lists.sh" || fail "the package lists could not be fetched"
}

# What a system's package has to leave on the system, and what it has to
# bring along. Asked before anything else is installed, so that nothing but
# the package's own dependencies can have brought it.
arrived() {
    for file in /usr/bin/lumen /usr/share/applications/lumen.desktop /usr/lib/systemd/user/lumen.service /usr/lib/systemd/user/lumen-update.timer /usr/share/icons/hicolor/256x256/apps/lumen.png; do
        [ -f "$file" ] || fail "$file is missing"
    done
    lumen --version || fail "lumen doesn't start: a library it is linked against is not among the package's dependencies"
    # lumen loads these via dlopen when it opens a window, so no tool finds them in the program
    libraries=$(ldconfig -p)
    for library in libvulkan.so.1 libfontconfig.so.1 libwayland-client.so.0; do
        case $libraries in
            *"$library"*) ;;
            *) fail "$library is not installed: the package doesn't depend on what holds it" ;;
        esac
    done
}

gone() {
    for file in /usr/bin/lumen /usr/share/applications/lumen.desktop /usr/lib/systemd/user/lumen.service /usr/lib/systemd/user/lumen-update.timer /usr/share/icons/hicolor/256x256/apps/lumen.png; do
        [ ! -e "$file" ] || fail "$file is still there after the package was removed"
    done
}

# A window with a command in it, drawn by software Vulkan (lavapipe) on a
# headless Wayland compositor nobody sees. The command waits so lumen has drawn
# its tabs and its text before it ends with it. $1 is the program, $2 the user
# to run it as (root if left out).
window() {
    mark=/tmp/lumen-ran
    rm -f "$mark" /tmp/weston.log /tmp/window.log
    rt=$(mktemp -d /tmp/lumen-rt.XXXXXX)
    if [ -n "${2:-}" ]; then
        chown "$2:$2" "$rt"
    fi
    chmod 700 "$rt"
    w_help=$(weston --help 2>&1 || true)
    case $w_help in
        *'--renderer'*) w_render='--renderer=pixman' ;;
        *) w_render='--use-pixman' ;;
    esac
    case $w_help in
        *headless-backend.so*) w_back='--backend=headless-backend.so' ;;
        *) w_back='--backend=headless' ;;
    esac
    w_cmd="export XDG_RUNTIME_DIR='$rt'; exec weston $w_back $w_render --width=1280 --height=800 --socket=lumen-test --idle-time=0 --no-config"
    if [ -n "${2:-}" ]; then
        su "$2" -c "$w_cmd" >/tmp/weston.log 2>&1 &
    else
        sh -c "$w_cmd" >/tmp/weston.log 2>&1 &
    fi
    w_pid=$!
    i=0
    while [ "$i" -lt 100 ] && [ ! -S "$rt/lumen-test" ]; do
        sleep 0.1
        i=$((i + 1))
    done
    if [ ! -S "$rt/lumen-test" ]; then
        kill "$w_pid" 2>/dev/null || true
        wait "$w_pid" 2>/dev/null || true
        rm -rf "$rt"
        cat /tmp/weston.log
        fail "headless weston did not create its Wayland socket"
    fi
    run="timeout 120 env -u DISPLAY XDG_RUNTIME_DIR='$rt' WAYLAND_DISPLAY=lumen-test '$1' -e sh -c 'sleep 3; echo ran > $mark'"
    if [ -n "${2:-}" ]; then
        run="su $2 -c \"$run\""
    fi
    rc=0
    sh -c "$run" >/tmp/window.log 2>&1 || rc=$?
    kill "$w_pid" 2>/dev/null || true
    wait "$w_pid" 2>/dev/null || true
    rm -rf "$rt"
    if [ "$rc" -ne 0 ]; then
        cat /tmp/window.log
        echo "--- weston.log ---"
        cat /tmp/weston.log
        fail "lumen did not open, or did not end (exit $rc)"
    fi
    cat /tmp/window.log
    [ -f "$mark" ] || fail "lumen opened and ran nothing"
    echo "a window opened, ran its command and closed"
}

# Runs install.sh as the user tester, with what is in $1 in front of it.
as_tester() {
    su tester -c "$1 sh $here/install.sh ${2:-}"
}

# $1 has to fail, and say $2.
refused() {
    if sh -c "$1" >/tmp/out 2>&1; then
        cat /tmp/out
        fail "this went through and should not have: $1"
    fi
    cat /tmp/out
    grep -q -- "$2" /tmp/out || fail "it failed without saying \"$2\""
}

case $kind in
    deb)
        export DEBIAN_FRONTEND=noninteractive
        apt_lists
        step "install"
        apt-get install -y -q --no-install-recommends "$dist/lumen-terminal_amd64.deb"
        arrived
        step "a window"
        apt-get install -y -q --no-install-recommends weston mesa-vulkan-drivers fonts-dejavu-core
        window lumen
        step "remove"
        apt-get remove -y -q lumen-terminal
        gone
        ;;

    rpm)
        step "install"
        dnf install -y "$dist/lumen-terminal.x86_64.rpm"
        arrived
        step "a window"
        dnf install -y weston mesa-vulkan-drivers dejavu-sans-mono-fonts
        window lumen
        step "remove"
        dnf remove -y lumen-terminal
        gone
        ;;

    zypper)
        step "install"
        zypper --non-interactive install --allow-unsigned-rpm "$dist/lumen-terminal.x86_64.rpm"
        arrived
        step "remove"
        zypper --non-interactive remove lumen-terminal
        gone
        ;;

    arch)
        pacman -Syu --noconfirm
        step "install"
        pacman -U --noconfirm "$dist/lumen-terminal-x86_64.pkg.tar.zst"
        arrived
        step "a window"
        pacman -S --noconfirm --needed weston vulkan-swrast ttf-dejavu
        window lumen
        step "remove"
        pacman -R --noconfirm lumen-terminal
        gone
        ;;

    script)
        export DEBIAN_FRONTEND=noninteractive
        apt_lists
        apt-get install -y -q --no-install-recommends curl ca-certificates
        useradd -m tester
        home=/home/tester
        version=$(tar -tzf "$dist/lumen-x86_64-linux.tar.gz" | sed -n '1s/^lumen-\(.*\)-x86_64-linux\/.*/\1/p')
        [ -n "$version" ] || fail "the archive's folder doesn't name a version"
        # a release as GitHub serves it, in a folder
        release=$(mktemp -d)
        cp "$dist/lumen-x86_64-linux.tar.gz" "$release/"
        (cd "$release" && sha256sum lumen-x86_64-linux.tar.gz >SHA256SUMS)
        chmod -R a+rX "$release"
        fetched="LUMEN_RELEASE_URL=file://$release"

        step "a system without the libraries: it says so and installs nothing"
        refused "su tester -c '$fetched sh $here/install.sh'" "libraries are missing"
        [ ! -e "$home/.local/bin/lumen" ] || fail "install.sh left a program behind that can't start"

        apt-get install -y -q --no-install-recommends libxkbcommon0 libwayland-client0

        step "what is loaded later is missing: it installs, and says so"
        as_tester "$fetched" >/tmp/out 2>&1 || {
            cat /tmp/out
            fail "install.sh failed"
        }
        cat /tmp/out
        grep -q "doesn't seem to have libvulkan.so.1 libfontconfig.so.1" /tmp/out || fail "install.sh did not name what is loaded later"
        # no systemd runs for the user here: there is no service to turn on, and none is written
        grep -q "gets no service" /tmp/out || fail "install.sh did not say that there is no service"
        [ ! -e "$home/.config/systemd/user/lumen.service" ] && [ ! -e "$home/.config/systemd/user/lumen-update.timer" ] || fail "install.sh wrote a service that nothing can turn on"
        as_tester "" --uninstall

        # Install only Liberation fonts plus runtime Vulkan, Fontconfig, and headless Weston.
        apt-get install -y -q --no-install-recommends fonts-liberation
        apt-get install -y -q --no-install-recommends libvulkan1 libfontconfig1 weston mesa-vulkan-drivers

        # From here on a stand-in says that systemd runs for the user, so that the
        # service is written as on a desktop.
        printf '#!/bin/sh\nexit 0\n' >/usr/local/bin/systemctl
        chmod 755 /usr/local/bin/systemctl

        step "fetched"
        as_tester "$fetched" >/tmp/out 2>&1 || {
            cat /tmp/out
            fail "install.sh failed"
        }
        cat /tmp/out
        grep -q "^lumen $version is installed: $home/.local/bin/lumen$" /tmp/out || fail "install.sh did not say what it installed"
        ! grep -q "^Note:" /tmp/out || fail "install.sh has a note on a system that has everything"
        su tester -c "$home/.local/bin/lumen --version"
        grep -qx "Exec=$home/.local/bin/lumen" "$home/.local/share/applications/lumen.desktop" || fail "the launcher entry doesn't name the program by its path"
        grep -qx "Exec=$home/.local/bin/lumen --new-window" "$home/.local/share/applications/lumen.desktop" || fail "the launcher entry's New Window lost its flag"
        grep -qx "ExecStart=$home/.local/bin/lumen --daemon" "$home/.config/systemd/user/lumen.service" || fail "the service doesn't name the program by its path"
        grep -qx "ExecStart=$home/.local/bin/lumen update --notify" "$home/.config/systemd/user/lumen-update.service" || fail "the update's service doesn't name the program by its path"
        [ -f "$home/.config/systemd/user/lumen-update.timer" ] || fail "the update's timer is missing"
        [ -f "$home/.local/share/icons/hicolor/256x256/apps/lumen.png" ] || fail "the icons are missing"
        [ "$(stat -c %U "$home/.local/bin/lumen")" = tester ] || fail "the program doesn't belong to the user"
        [ "$(ls -A "$home/.local/bin")" = lumen ] || fail "something is left next to the program: $(ls -A "$home/.local/bin")"
        [ ! -e "$home/.local/share/icons/hicolor/icon-theme.cache" ] || fail "install.sh made a list of the icons"

        step "a window, on headless Wayland with Liberation fonts"
        window "$home/.local/bin/lumen" tester

        step "a second time, over the first"
        as_tester "$fetched" >/tmp/out 2>&1
        cat /tmp/out
        ! grep -q "not the one lumen comes with" /tmp/out || fail "install.sh took its own units for someone else's"

        step "a damaged download is refused"
        cp "$release/lumen-x86_64-linux.tar.gz" /tmp/whole.tar.gz
        printf 'x' >>"$release/lumen-x86_64-linux.tar.gz"
        refused "su tester -c '$fetched sh $here/install.sh'" "damaged"
        cp /tmp/whole.tar.gz "$release/lumen-x86_64-linux.tar.gz"

        step "as root in the user's home: refused, and nothing is made there"
        refused "HOME=$home LUMEN_BIN_DIR=$home/rootbin $fetched sh $here/install.sh" "without sudo"
        [ ! -e "$home/rootbin" ] || fail "root made a folder in the user's home"

        step "removed, all but a timer changed by hand"
        timer=$home/.config/systemd/user/lumen-update.timer
        su tester -c "sed -i 's/^OnCalendar=daily\$/OnCalendar=hourly/' $timer"
        as_tester "" --uninstall
        [ ! -e "$home/.local/bin/lumen" ] && [ ! -e "$home/.local/share/applications/lumen.desktop" ] || fail "something is left after --uninstall"
        for unit in lumen.service lumen-update.service; do
            [ ! -e "$home/.config/systemd/user/$unit" ] || fail "$unit is left after --uninstall"
        done
        grep -qx "OnCalendar=hourly" "$timer" || fail "--uninstall removed a timer changed by hand"
        rm -f -- "$timer"

        step "another program called lumen is neither written over nor removed"
        su tester -c "printf '#!/bin/sh\necho another lumen\n' > $home/.local/bin/lumen && chmod +x $home/.local/bin/lumen"
        refused "su tester -c '$fetched sh $here/install.sh'" "another program of the same name"
        as_tester "" --uninstall
        [ "$(su tester -c "$home/.local/bin/lumen")" = "another lumen" ] || fail "the other lumen was touched"
        rm "$home/.local/bin/lumen"

        step "from the unpacked archive, into a folder with a space in its name"
        su tester -c "tar -xzf $dist/lumen-x86_64-linux.tar.gz -C $home"
        # nothing to fetch from: only the unpacked copy can be what gets installed
        su tester -c "LUMEN_RELEASE_URL=file:///nowhere LUMEN_BIN_DIR='$home/my bin' sh $home/lumen-$version-x86_64-linux/install.sh" >/tmp/out 2>&1 || {
            cat /tmp/out
            fail "install.sh failed from the unpacked archive"
        }
        cat /tmp/out
        grep -q "^lumen $version is installed: $home/my bin/lumen$" /tmp/out || fail "install.sh did not install the unpacked copy"
        grep -x "Exec=\"$home/my bin/lumen\"" "$home/.local/share/applications/lumen.desktop" || fail "the path in the launcher entry is not quoted"
        grep -x "ExecStart=\"$home/my bin/lumen\" --daemon" "$home/.config/systemd/user/lumen.service" || fail "the path in the service is not quoted"
        su tester -c "'$home/my bin/lumen' --version"

        step "removed without naming the folder: the launcher entry says where the program is"
        as_tester "" --uninstall
        [ ! -e "$home/my bin/lumen" ] && [ ! -e "$home/.local/share/applications/lumen.desktop" ] && [ ! -e "$home/.config/systemd/user/lumen.service" ] || fail "something is left after --uninstall"

        step "nothing there: it says so"
        as_tester "" --uninstall >/tmp/out 2>&1
        cat /tmp/out
        grep -q "There is no lumen in" /tmp/out || fail "--uninstall did not say that there was nothing to remove"
        ;;

    *)
        fail "unknown kind: $kind"
        ;;
esac

printf '\nverify.sh: %s is fine\n' "$kind"
