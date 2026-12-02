#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"

if [[ -z "${ANDROID_HOME:-}" || ! -d "${ANDROID_HOME:-}" ]]; then
  for cand in "$HOME/Library/Android/sdk" "/opt/homebrew/share/android-commandlinetools" "$HOME/Android/Sdk"; do
    if [[ -d "$cand" ]]; then
      export ANDROID_HOME="$cand"
      break
    fi
  done
fi

if [[ -z "${JAVA_HOME:-}" || ! -d "${JAVA_HOME:-}" ]]; then
  for cand in \
    "/opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home" \
    "/usr/local/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home"; do
    if [[ -d "$cand" ]]; then
      export JAVA_HOME="$cand"
      break
    fi
  done
fi

NDK_DIR=$(ls -d "$ANDROID_HOME"/ndk/* | sort -V | tail -n 1)
PREBUILT_DIR=$(ls -d "$NDK_DIR"/toolchains/llvm/prebuilt/* | head -n 1)
export PATH="$PREBUILT_DIR/bin:$PATH"

echo "==> Building Sway Rust native libraries (armeabi-v7a + arm64-v8a)..."
cd "$ROOT_DIR/rust"

CC_armv7_linux_androideabi=armv7a-linux-androideabi26-clang \
AR_armv7_linux_androideabi=llvm-ar \
CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER=armv7a-linux-androideabi26-clang \
cargo build --locked --release --target armv7-linux-androideabi

CC_aarch64_linux_android=aarch64-linux-android26-clang \
AR_aarch64_linux_android=llvm-ar \
CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=aarch64-linux-android26-clang \
cargo build --locked --release --target aarch64-linux-android

mkdir -p "$ROOT_DIR/android/app/src/main/jniLibs/armeabi-v7a" \
         "$ROOT_DIR/android/app/src/main/jniLibs/arm64-v8a"
cp target/armv7-linux-androideabi/release/libsway_rust.so "$ROOT_DIR/android/app/src/main/jniLibs/armeabi-v7a/"
cp target/aarch64-linux-android/release/libsway_rust.so "$ROOT_DIR/android/app/src/main/jniLibs/arm64-v8a/"

echo "==> Verifying Gradle wrapper JAR integrity..."
EXPECTED_WRAPPER_SHA256="7d3a4ac4de1c32b59bc6a4eb8ecb8e612ccd0cf1ae1e99f66902da64df296172"
if command -v shasum >/dev/null 2>&1; then
  ACTUAL_WRAPPER_SHA256="$(shasum -a 256 "$ROOT_DIR/android/gradle/wrapper/gradle-wrapper.jar" | awk '{print $1}')"
else
  ACTUAL_WRAPPER_SHA256="$(sha256sum "$ROOT_DIR/android/gradle/wrapper/gradle-wrapper.jar" | awk '{print $1}')"
fi
if [[ "$ACTUAL_WRAPPER_SHA256" != "$EXPECTED_WRAPPER_SHA256" ]]; then
  echo "Error: android/gradle/wrapper/gradle-wrapper.jar SHA-256 mismatch ($ACTUAL_WRAPPER_SHA256 != $EXPECTED_WRAPPER_SHA256)" >&2
  exit 1
fi

echo "==> Assembling signed Android Release APK..."
cd "$ROOT_DIR/android"
chmod +x ./gradlew
./gradlew assembleRelease "$@"

OUT_DIR="$HOME/Downloads/Android Development"
mkdir -p "$OUT_DIR"
VERSION_NAME="$(python3 -c 'import re,sys; print(re.search(r"versionName\s*=\s*\"([^\"]+)\"", open(sys.argv[1]).read()).group(1))' "$ROOT_DIR/android/app/build.gradle.kts")"
OUT_APK="$OUT_DIR/Sway-Rust-v${VERSION_NAME}.apk"
rm -f "$OUT_DIR"/Sway-Rust-v*.apk "$OUT_DIR"/Sway-Rust-v*.apk.sha256
cp "$ROOT_DIR/android/app/build/outputs/apk/release/app-release.apk" "$OUT_APK"
if command -v shasum >/dev/null 2>&1; then
  shasum -a 256 "$OUT_APK" > "${OUT_APK}.sha256"
else
  sha256sum "$OUT_APK" > "${OUT_APK}.sha256"
fi
ls -lh "$OUT_APK" "${OUT_APK}.sha256"
