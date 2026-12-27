#!/bin/bash
# Build QRShareRemote.apk (arm64) without Gradle: Rust (cargo-ndk) -> aapt2 -> javac -> d8 -> zipalign -> apksigner.
# Needs: Android SDK (build-tools 36, platform android-34), NDK r27c, rustup target aarch64-linux-android,
#        cargo-ndk, JDK 17.
set -e
cd "$(dirname "$0")"
SDK=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/AppData/Local/Android/Sdk}}
export JAVA_HOME=${JAVA_HOME:-$HOME/.jdks/jbr-17.0.14}
if command -v cygpath >/dev/null; then
  SDK=$(cygpath -u "$SDK")
  JAVA_HOME=$(cygpath -u "$JAVA_HOME")
fi
BT=$SDK/build-tools/36.0.0
JAR=$SDK/platforms/android-34/android.jar
JDK=$JAVA_HOME/bin
EXE=""; [ -f "$BT/d8.bat" ] && EXE=".bat"
export PATH="$HOME/.cargo/bin:$JDK:$PATH"
export ANDROID_NDK_HOME=${ANDROID_NDK_HOME:-$SDK/ndk/android-ndk-r27c}
TGT=${QRS_ANDROID_TARGET:-$HOME/qrshare_android_target}
TC=""; rustup toolchain list 2>/dev/null | grep -q "stable-x86_64-pc-windows-msvc" && TC="+stable-x86_64-pc-windows-msvc"

# arm64-v8a = phones; x86_64 = emulators (MuMu, LDPlayer...) and Chromebooks.
echo "[1] Rust core (arm64-v8a + x86_64)"
# Keep the builder's user name and folders out of the published file.
WHOME=$(cygpath -w "$HOME" 2>/dev/null || echo "$HOME")
export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=$WHOME=~"$'\x1f'"--remap-path-prefix=${WHOME//\\//}=~"
(cd rust && CARGO_TARGET_DIR=$TGT cargo $TC ndk -t arm64-v8a -t x86_64 -P 26 build --release)

echo "[2] aapt2 + javac + d8"
rm -rf out && mkdir -p out/res out/classes out/dex out/gen out/lib/arm64-v8a out/lib/x86_64
cp "$TGT/aarch64-linux-android/release/libqrshare_android.so" out/lib/arm64-v8a/
cp "$TGT/x86_64-linux-android/release/libqrshare_android.so" out/lib/x86_64/
"$BT/aapt2" compile --dir res -o out/res/res.zip
# QRS_SELFTEST=path/to/selftest.txt -> test build that auto-connects and reports over UDP (never ship it).
ASSETS=""
if [ -n "$QRS_SELFTEST" ]; then mkdir -p out/assets && cp "$QRS_SELFTEST" out/assets/selftest.txt && ASSETS="-A out/assets"; fi
"$BT/aapt2" link -I "$JAR" --manifest AndroidManifest.xml -o out/base.apk out/res/res.zip $ASSETS --java out/gen --auto-add-overlay
mapfile -d '' -t sources < <(find src out/gen -name '*.java' -print0)
"$JDK/javac" -source 11 -target 11 -Xlint:-options -encoding UTF-8 -classpath "$JAR" -d out/classes "${sources[@]}"
"$BT/d8$EXE" --release --min-api 26 --lib "$JAR" --output out/dex $(find out/classes -name '*.class')

echo "[3] dex + .so, sign"
python -I - out/base.apk out/unsigned.apk out/dex/classes.dex out/lib <<'PY'
import os, sys, zipfile, shutil
base, out, dex, lib = sys.argv[1:5]
shutil.copy(base, out)
with zipfile.ZipFile(out, 'a', zipfile.ZIP_DEFLATED) as z:
    z.write(dex, 'classes.dex')
    for d, _, fs in os.walk(lib):
        for f in fs:
            p = os.path.join(d, f)
            z.write(p, 'lib/' + os.path.relpath(p, lib).replace(os.sep, '/'))
PY
"$BT/zipalign" -f -p 4 out/unsigned.apk out/aligned.apk
# Signing key: qrshare.keystore + keystore.pass (both git-ignored). BACK THEM UP: losing them = no more updates.
[ -f keystore.pass ] || python -I -c "import secrets;print(secrets.token_urlsafe(24),end='')" > keystore.pass
KSPASS="$(cat keystore.pass)"
[ -f qrshare.keystore ] || "$JDK/keytool" -genkeypair -keystore qrshare.keystore -alias qrs -keyalg RSA -keysize 2048 -validity 10000 -storepass "$KSPASS" -keypass "$KSPASS" -dname "CN=QR Share"
"$BT/apksigner$EXE" sign --ks qrshare.keystore --ks-pass "pass:$KSPASS" --key-pass "pass:$KSPASS" --out "${QRS_APK_OUT:-QRShareRemote.apk}" out/aligned.apk
ls -la "${QRS_APK_OUT:-QRShareRemote.apk}"
echo BUILD OK
