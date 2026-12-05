# comlink Android app

Kotlin / Jetpack Compose client. It talks to `comlink-core` through the
`comlink-ffi` crate (UniFFI); the Gradle build compiles the Rust library and
generates the Kotlin bindings.

## Install

Every push to `main` that changes the app (`crates/`, `Cargo.*` or `android/`)
and passes the Android workflow publishes a signed APK as the
`android-latest` prerelease. On the phone, open

https://github.com/jedipunkz/comlink/releases/download/android-latest/comlink.apk

and allow the browser to install unknown apps when asked. Opening the same URL
again installs the newer build over the old one; the device key is kept.

### Release key (maintainers)

The workflow (`.github/workflows/release.yml`) signs with a key kept in two
repository secrets. Create them once; keep the key file and its password:
APKs signed with another key do not install over existing ones.

```sh
mkdir -p ~/.config/comlink-release && cd ~/.config/comlink-release
openssl rand -hex 24 > password && chmod 600 password
keytool -genkeypair -keystore release.p12 -storetype PKCS12 -alias comlink \
  -keyalg RSA -keysize 4096 -validity 10000 -dname CN=comlink \
  -storepass "$(cat password)" -keypass "$(cat password)"
chmod 600 release.p12
base64 -i release.p12 | gh secret set ANDROID_KEYSTORE_BASE64 -R jedipunkz/comlink
gh secret set ANDROID_KEYSTORE_PASSWORD -R jedipunkz/comlink < password
```

## Requirements

- JDK 17 or newer
- Android SDK with platform 37 (`ANDROID_HOME`, or `sdk.dir` in `local.properties`)
- Android NDK, with `ANDROID_NDK_HOME` pointing at it
- Rust (stable) with the Android targets and cargo-ndk:

  ```sh
  rustup target add aarch64-linux-android x86_64-linux-android
  cargo install cargo-ndk --version 4.1.2 --locked
  ```

## Build

```sh
cd android
./gradlew :app:assembleDebug        # APK: app/build/outputs/apk/debug/
./gradlew :app:testDebugUnitTest    # JVM unit tests
```

The Rust library is always built in release mode (debug builds of the SSH
crypto are too slow on a phone). ABIs: `arm64-v8a`, `x86_64`.

## Using it

1. Install `comlink-agent` on the server (see the top-level README).
2. Choose how to log in. Either open the key screen (lock icon), copy the
   device's public key and add it to `~/.ssh/authorized_keys` on the server;
   or paste an existing private key on the key screen; or use a password.
   Each host picks a key and/or a password in its settings. Keys and
   passwords are stored encrypted with a key held in Android Keystore.
3. Add a host (hostname, SSH port, user). Confirm the host key fingerprint on
   first connect.
4. Open a session. The `⋮` menu adds a window or splits the current pane;
   the bar above the terminal switches between panes (one is shown at a
   time) and makes the chosen one the session's active pane.

## Fonts

The bundled fonts in `app/src/main/assets/fonts/` (JetBrains Mono, Fira Code,
Source Code Pro) are unmodified copies from the google/fonts repository,
under the SIL Open Font License 1.1 (`*-OFL.txt` next to each font).
