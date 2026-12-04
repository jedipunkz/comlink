# comlink Android app

Kotlin / Jetpack Compose client. It talks to `comlink-core` through the
`comlink-ffi` crate (UniFFI); the Gradle build compiles the Rust library and
generates the Kotlin bindings.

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
2. In the app, open the key screen and copy the device's public key.
3. Add it to `~/.ssh/authorized_keys` on the server.
4. Add a host (hostname, SSH port, user). Confirm the host key fingerprint on
   first connect.
5. Open a session. The `⋮` menu adds a window or splits the current pane;
   the bar above the terminal switches between panes (one is shown at a
   time) and makes the chosen one the session's active pane.
