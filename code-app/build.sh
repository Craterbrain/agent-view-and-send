#!/bin/sh
# Builds avs-code.apk (the AVS Code app) with the plain Android SDK tools, no Gradle, like the AVS app. Output: code-app/build/avs-code.apk
set -e
cd "$(dirname "$0")"
SDK=${ANDROID_HOME:-$HOME/Android/sdk}; BT=$SDK/build-tools/35.0.0; JAR=$SDK/platforms/android-35/android.jar
rm -rf build && mkdir -p build/gen build/classes
$BT/aapt2 compile --dir res -o build/res.zip
$BT/aapt2 link -o build/base.apk -I $JAR --manifest AndroidManifest.xml --min-sdk-version 26 --target-sdk-version 34 --version-code 10 --version-name 0.7.3 --java build/gen build/res.zip
{ javac --release 17 -cp $JAR -d build/classes ../shared/PairedPing.java $(find src build/gen -name "*.java") 2>&1 | grep -v "^Note:" || true; }
test -f build/classes/app/avs/code/Main.class || { echo "compile failed"; exit 1; }
$BT/d8 --release --lib $JAR --min-api 26 --output build $(find build/classes -name '*.class')
native/jni/build.sh "$(pwd)/build" >/dev/null                         # libavsterm.so per ABI (the terminal: libghostty-vt + JNI)
cp build/base.apk build/unsigned.apk && (cd build && zip -q unsigned.apk classes.dex && zip -q -0 unsigned.apk lib/*/libavsterm.so)
[ -f debug.keystore ] || keytool -genkeypair -keystore debug.keystore -alias avscode -keyalg RSA -keysize 2048 -validity 10000 -storepass android -keypass android -dname "CN=AVS Code" 2>/dev/null
$BT/zipalign -f -P 16 4 build/unsigned.apk build/aligned.apk               # -P 16: native libraries on 16 KB pages
$BT/apksigner sign --ks debug.keystore --ks-pass pass:android --key-pass pass:android --out build/avs-code.apk build/aligned.apk
echo "built $(pwd)/build/avs-code.apk ($(du -h build/avs-code.apk | cut -f1))"
