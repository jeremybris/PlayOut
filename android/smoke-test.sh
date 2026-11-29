#!/usr/bin/env bash
# Smoke test on a running emulator or device (CI: .github/workflows/linux-android.yml): install the APK, start
# PlayOut, check that it is still running after its first screen came up, and keep a screenshot and the log.
#   bash android/smoke-test.sh <folder with the .apk>
set -u
APK=$(ls "$1"/*.apk | head -1)
OUT=smoke
mkdir -p "$OUT"

adb install -r "$APK" || exit 1
adb logcat -c
adb shell am start -W -n com.playout.app/.MainActivity || exit 1
sleep 25
adb exec-out screencap -p > "$OUT/android-home.png"

# A second look after some input: open the Library and come back, so a crash on navigation shows too.
adb shell input keyevent KEYCODE_DPAD_DOWN
sleep 2
adb shell input keyevent KEYCODE_DPAD_RIGHT
sleep 3
adb exec-out screencap -p > "$OUT/android-after-input.png"

adb logcat -d > "$OUT/logcat.txt"
grep -iE "PlayOut|chromium|AndroidRuntime|FATAL" "$OUT/logcat.txt" | tail -200 > "$OUT/logcat-playout.txt"

if ! adb shell pidof com.playout.app > /dev/null; then
  echo "PlayOut is not running after start"
  grep -E "FATAL|AndroidRuntime" "$OUT/logcat.txt" | head -60
  exit 1
fi
if grep -q "FATAL EXCEPTION" "$OUT/logcat-playout.txt" && grep -q "com.playout.app" "$OUT/logcat-playout.txt"; then
  if grep -A3 "FATAL EXCEPTION" "$OUT/logcat.txt" | grep -q "com.playout.app"; then
    echo "PlayOut crashed:"
    grep -A25 "FATAL EXCEPTION" "$OUT/logcat.txt" | head -80
    exit 1
  fi
fi
echo "PlayOut is running; screenshots in $OUT/"
