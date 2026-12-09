#!/bin/sh
# Run only inside a disposable Linux VM. This test changes system installation,
# users, processes, graphical servers and clipboard contents in that VM.
set -eu
guest_root=$(pwd)
# Keep glibc libraries scoped to ClipWipe; desktop packages use musl.
mount -o remount,size=620m /
ip link set lo up
ip link show dev lo
printf '%s\n' "$guest_root/linux-apk/main" "$guest_root/linux-apk/community" > /tmp/clipwipe-repositories
echo 'Preparing isolated graphical dependencies'
apk --quiet --no-network --no-progress --repositories-file /tmp/clipwipe-repositories add xvfb xclip sway wl-clipboard
echo 'Graphical dependencies ready'
for name in clipone cliptwo; do
    id "$name" >/dev/null 2>&1 || adduser -D -s /bin/sh "$name"
done
user1=$(id -u clipone)
group1=$(id -g clipone)
user2=$(id -u cliptwo)
group2=$(id -g cliptwo)
installed=/usr/local/bin/clipwipe
desktop=/etc/xdg/autostart/clipwipe.desktop
state=/var/lib/clipwipe/lifecycle
personal_template=$guest_root/personal-autostart.desktop
printf '[Desktop Entry]\nName=Personal configuration\nExec=/bin/false\n' >"$personal_template"
for name in clipone cliptwo; do
    personal=/home/$name/.config/autostart
    mkdir -p "$personal"
    cp "$personal_template" "$personal/clipwipe.desktop"
    chown "$(id -u "$name"):$(id -g "$name")" "/home/$name/.config" "$personal" "$personal/clipwipe.desktop"
done
chmod 755 ./clipwipe
if [ -f ./clipwipe-linux-tests ]; then
    chmod 755 ./clipwipe-linux-tests
    echo 'Running Linux unit tests'
    LD_LIBRARY_PATH="$guest_root/lib" ./clipwipe-linux-tests
fi
server1=
server2=
sway_pid=
unrelated=
cleanup() {
    [ -z "$unrelated" ] || kill "$unrelated" 2>/dev/null || :
    [ -z "$sway_pid" ] || kill "$sway_pid" 2>/dev/null || :
    [ -z "$server1" ] || kill "$server1" 2>/dev/null || :
    [ -z "$server2" ] || kill "$server2" 2>/dev/null || :
}
trap cleanup EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
personal_configs_unchanged() {
    for name in clipone cliptwo; do
        cmp -s "$personal_template" "/home/$name/.config/autostart/clipwipe.desktop" ||
            fail "personal configuration changed for $name"
    done
}
alive() { [ -r "/proc/$1/stat" ] && ! grep -Eq '\) Z ' "/proc/$1/stat"; }
wait_socket() {
    attempts=0
    while [ ! -S "$1" ]; do
        attempts=$((attempts+1))
        [ "$attempts" -lt 100 ] || { cat xvfb-one.log xvfb-two.log; fail "socket missing: $1"; }
        sleep .1
    done
}
watcher_pid() {
    expected_uid=$1
    expected_display=$2
    found=
    for proc in /proc/[0-9]*; do
        image=$(readlink "$proc/exe" 2>/dev/null || :)
        case "$image" in "$installed"|"$installed (deleted)") ;; *) continue ;; esac
        [ "$(awk '/^Uid:/ {print $2}' "$proc/status" 2>/dev/null)" = "$expected_uid" ] || continue
        tr '\0' '\n' <"$proc/environ" 2>/dev/null | grep -Fxq "$expected_display" || continue
        [ -z "$found" ] || fail "duplicate watcher for $expected_uid/$expected_display"
        found=$(basename "$proc")
    done
    [ -n "$found" ] && printf '%s\n' "$found"
}
wait_watcher() {
    attempts=0
    while ! pid=$(watcher_pid "$1" "$2"); do
        attempts=$((attempts+1))
        [ "$attempts" -lt 100 ] || fail "watcher did not start for $1/$2"
        sleep .1
    done
    printf '%s\n' "$pid"
}
copy_x() { printf '%s' "$2" | DISPLAY="$1" xclip -selection clipboard -in; }
paste_x() { DISPLAY="$1" xclip -selection clipboard -out; }
empty_x() {
    if value=$(paste_x "$1" 2>/dev/null) && [ -n "$value" ]; then fail "X11 clipboard remained: $value"; fi
}
x_setup() {
    env -u WAYLAND_DISPLAY -u WAYLAND_SOCKET DISPLAY=:77 XDG_SESSION_TYPE=x11 \
        SUDO_UID="$user1" SUDO_GID="$group1" LD_LIBRARY_PATH="$guest_root/lib" ./clipwipe "$@"
}
Xvfb :77 -screen 0 800x600x24 -nolisten tcp -ac >xvfb-one.log 2>&1 &
server1=$!
Xvfb :78 -screen 0 800x600x24 -nolisten tcp -ac >xvfb-two.log 2>&1 &
server2=$!
wait_socket /tmp/.X11-unix/X77
wait_socket /tmp/.X11-unix/X78
# Install this build without a desktop, then start current instances for both users.
if env -u DISPLAY -u WAYLAND_DISPLAY -u WAYLAND_SOCKET -u SUDO_UID -u SUDO_GID -u PKEXEC_UID LD_LIBRARY_PATH="$guest_root/lib" ./clipwipe install >initial-headless.log 2>&1; then
    fail 'headless installation falsely reported complete success'
fi
[ -f "$installed" ] && [ -f "$state" ] && [ -f "$desktop" ] || fail 'initial system installation missing'
personal_configs_unchanged
su -s /bin/sh clipone -c "DISPLAY=:77 LD_LIBRARY_PATH='$guest_root/lib' '$installed' watch --timeout 3600" >existing-one.log 2>&1 &
before1=$(wait_watcher "$user1" DISPLAY=:77)
su -s /bin/sh cliptwo -c "DISPLAY=:78 LD_LIBRARY_PATH='$guest_root/lib' '$installed' watch --timeout 3600" >existing-two.log 2>&1 &
before2=$(wait_watcher "$user2" DISPLAY=:78)
copy_x :77 'pending before install'
copy_x :78 'other desktop keeps data'
x_setup
empty_x :77
[ "$(stat -c %a "$desktop")" = 644 ] || fail "global startup not 0644"
[ "$(stat -c %u "$desktop")" = 0 ] || fail "global startup not root owned"
grep -Fq '__autostart-watch --timeout 30 --mode clear' "$desktop"
[ -f "$state" ] || fail 'missing lifecycle state'
new1=$(wait_watcher "$user1" DISPLAY=:77)
[ "$new1" != "$before1" ] || fail 'current desktop did not refresh its watcher'
alive "$before1" && fail 'previous current watcher survived'
alive "$before2" || fail 'other desktop current watcher stopped'
[ "$(watcher_pid "$user2" DISPLAY=:78)" = "$before2" ] || fail 'other desktop current watcher was replaced'
[ "$(paste_x :78)" = 'other desktop keeps data' ] || fail 'other clipboard was modified'
personal_configs_unchanged
x_setup autostart enable --timeout 1
fast1=$(wait_watcher "$user1" DISPLAY=:77)
[ "$fast1" != "$new1" ] || fail 'enable kept old parameters'
copy_x :77 'new content'
sleep 1.5
empty_x :77
mkdir -p /opt/unrelated
cp ./clipwipe /opt/unrelated/clipwipe
LD_LIBRARY_PATH="$guest_root/lib" DISPLAY=:78 /opt/unrelated/clipwipe __hold-random >unrelated.log 2>&1 &
unrelated=$!
LD_LIBRARY_PATH="$guest_root/lib" ./clipwipe autostart disable
[ ! -e "$desktop" ] || fail 'disable kept global startup'
alive "$fast1" && fail 'disable kept current watcher'
alive "$before2" && fail 'disable missed the other user watcher'
alive "$unrelated" || fail 'unrelated same-name process was stopped'
personal_configs_unchanged
copy_x :77 'keep after disable'
sleep 1.5
[ "$(paste_x :77)" = 'keep after disable' ] || fail 'disabled watcher still cleared'
if su -s /bin/sh clipone -c "DISPLAY=:77 LD_LIBRARY_PATH='$guest_root/lib' '$installed' __autostart-watch" >late-start.log 2>&1; then
    fail 'disabled login watcher started'
fi
LD_LIBRARY_PATH="$guest_root/lib" ./clipwipe uninstall
[ ! -e "$installed" ] && [ ! -e "$state" ] && [ ! -e "$desktop" ] || fail 'uninstall left system resources'
alive "$unrelated" || fail 'uninstall stopped unrelated process'
personal_configs_unchanged
echo 'X11 current-instance refresh, cross-user isolation, immediate options, disable and uninstall passed'
if env -u DISPLAY -u WAYLAND_DISPLAY -u WAYLAND_SOCKET -u SUDO_UID -u SUDO_GID -u PKEXEC_UID LD_LIBRARY_PATH="$guest_root/lib" ./clipwipe install >headless.log 2>&1; then
    fail 'headless installation falsely reported complete success'
fi
[ -f "$installed" ] && [ -f "$desktop" ] && [ -f "$state" ] || fail 'headless install did not retain startup'
LD_LIBRARY_PATH="$guest_root/lib" ./clipwipe uninstall
echo 'Headless installation reported partial failure and retained login setup'
runtime=/run/user/$user2
mkdir -p "$runtime"
chown "$user2:$group2" "$runtime"
chmod 700 "$runtime"
printf 'output HEADLESS-1 resolution 800x600\n' >"$guest_root/sway.conf"
env -u DISPLAY -u WAYLAND_DISPLAY -u WAYLAND_SOCKET XDG_RUNTIME_DIR="$runtime" \
    WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 \
    su -s /bin/sh cliptwo -c "sway --config '$guest_root/sway.conf'" >sway.log 2>&1 &
sway_pid=$!
attempts=0
while [ ! -S "$runtime/wayland-0" ] && [ ! -S "$runtime/wayland-1" ]; do
    attempts=$((attempts+1))
    if [ "$attempts" -gt 100 ]; then cat sway.log; fail 'Wayland compositor did not start'; fi
    sleep .1
done
wayland=
for socket in "$runtime"/wayland-*; do
    if [ -S "$socket" ]; then wayland=$(basename "$socket"); break; fi
done
[ -n "$wayland" ] || fail 'no Wayland display'
wayland_user() {
    env -u DISPLAY WAYLAND_DISPLAY="$wayland" XDG_RUNTIME_DIR="$runtime" XDG_SESSION_TYPE=wayland \
        su -s /bin/sh cliptwo -c "$*"
}
copy_w() { printf '%s' "$1" | wayland_user 'wl-copy --type text/plain'; }
paste_w() { wayland_user 'wl-paste --no-newline --type text/plain'; }
empty_w() {
    if value=$(paste_w 2>/dev/null) && [ -n "$value" ]; then fail "Wayland clipboard remained: $value"; fi
}
w_setup() {
    env -u DISPLAY -u WAYLAND_SOCKET WAYLAND_DISPLAY="$wayland" XDG_RUNTIME_DIR="$runtime" XDG_SESSION_TYPE=wayland \
        SUDO_UID="$user2" SUDO_GID="$group2" LD_LIBRARY_PATH="$guest_root/lib" ./clipwipe "$@"
}
copy_w 'pending native Wayland'
w_setup install
empty_w
wayland_pid=$(wait_watcher "$user2" "WAYLAND_DISPLAY=$wayland")
w_setup autostart enable --timeout 1
copy_w 'clear native Wayland'
sleep 1.5
empty_w
LD_LIBRARY_PATH="$guest_root/lib" ./clipwipe autostart disable
copy_w 'keep native Wayland'
sleep 1.5
[ "$(paste_w)" = 'keep native Wayland' ] || fail 'Wayland did not stop'
LD_LIBRARY_PATH="$guest_root/lib" ./clipwipe uninstall
[ ! -e "$installed" ] && [ ! -e "$desktop" ] || fail 'Wayland uninstall left files'
alive "$unrelated" || fail 'Wayland operations stopped unrelated process'
personal_configs_unchanged
echo 'Wayland sudo identity, install clear, countdown, disable and uninstall passed'
echo 'All Linux lifecycle checks passed'
