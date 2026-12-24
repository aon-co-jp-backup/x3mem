#!/bin/sh
# Build x3mem-backup.apk with the Android SDK and a JDK only (no Gradle, no downloads).
# Needs: ANDROID_HOME, KEYSTORE, KSPASS_FILE. The keystore stays outside the repository.
set -eu
cd "$(dirname "$0")"
BT="$ANDROID_HOME/build-tools/${BUILD_TOOLS:-35.0.0}"
JAR="$ANDROID_HOME/platforms/${PLATFORM:-android-35}/android.jar"
mkdir -p build/classes build/dex
"$BT/aapt2" link -I "$JAR" --manifest AndroidManifest.xml --min-sdk-version 26 --target-sdk-version 35 \
    --version-code 1 --version-name 1.0 -o build/unsigned.apk
javac -nowarn -encoding UTF-8 --release 11 -classpath "$JAR" -d build/classes src/tokyo/aruaru/x3membackup/*.java
java -cp "$BT/lib/d8.jar" com.android.tools.r8.D8 --release --min-api 26 --lib "$JAR" --output build/dex \
    $(find build/classes -name '*.class')
(cd build/dex && jar uf ../unsigned.apk classes.dex)
"$BT/zipalign" -f 4 build/unsigned.apk build/aligned.apk
java -jar "$BT/lib/apksigner.jar" sign --ks "$KEYSTORE" --ks-pass "file:$KSPASS_FILE" --out build/x3mem-backup.apk build/aligned.apk
java -jar "$BT/lib/apksigner.jar" verify build/x3mem-backup.apk
echo "build/x3mem-backup.apk"
