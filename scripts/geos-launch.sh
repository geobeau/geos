#!/bin/sh
APP=/mnt/us/geos
BIN=$APP/geos
BAK=$APP/geos.bak
DUMP=$APP/geos-fb.dump

trap '' HUP INT

if pidof geos >/dev/null; then
    echo "[geos-launch.sh] geos is already running"
    exit 4
fi

if pidof kindle-reader >/dev/null; then
    echo "[geos-launch.sh] RustReader (kindle-reader) is running and holds the touch screen; exit it first"
    exit 4
fi

if pidof reader.lua >/dev/null; then
    echo "[geos-launch.sh] KOReader is running and holds the touch screen; exit it first"
    exit 3
fi

dd if=/dev/fb0 of=$DUMP bs=1088 count=1448 2>/dev/null
lipc-set-prop com.lab126.powerd preventScreenSaver 0
lipc-set-prop com.lab126.pillow disableEnablePillow disable
killall -STOP awesome

JUST_UPDATED=0
RC=0
while true; do
    START_TS=$(date +%s)
    $BIN "$@"
    RC=$?
    END_TS=$(date +%s)
    ELAPSED=$((END_TS - START_TS))
    echo "[geos-launch.sh] geos exited with $RC (ran ${ELAPSED}s)"

    if [ "$RC" -eq 42 ]; then
        echo "[geos-launch.sh] OTA update applied, relaunching geos"
        JUST_UPDATED=1
        continue
    fi

    if [ "$JUST_UPDATED" -eq 1 ] && [ "$RC" -ne 0 ] && [ "$ELAPSED" -le 5 ] && [ -x "$BAK" ]; then
        echo "[geos-launch.sh] updated binary crashed after ${ELAPSED}s (rc=$RC); rolling back to $BAK"
        mv -f "$BAK" "$BIN"
        JUST_UPDATED=0
        continue
    fi

    break
done

killall -CONT awesome
$BIN --restore $DUMP
lipc-set-prop com.lab126.blanket load screensaver
lipc-set-prop com.lab126.pillow disableEnablePillow enable
lipc-set-prop com.lab126.appmgrd start app://com.lab126.booklet.home
lipc-set-prop com.lab126.powerd preventScreenSaver 0
exit $RC
