#!/system/bin/sh
# Magisk late_start service. Only for devices that are already rooted.
# Put the x3mem binary (built for this CPU) next to this file.
# Off switch: create /data/adb/x3mem/disable and reboot.
MODDIR=${0%/*}
STATE=/data/adb/x3mem
[ -e "$STATE/disable" ] && exit 0
[ -x "$MODDIR/x3mem" ] || exit 0
mkdir -p "$STATE"
until [ "$(getprop sys.boot_completed)" = 1 ]; do sleep 5; done
"$MODDIR/x3mem" apply >>"$STATE/x3mem.log" 2>&1 || exit 1
"$MODDIR/x3mem" daemon >>"$STATE/x3mem.log" 2>&1 &
