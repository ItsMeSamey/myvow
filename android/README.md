# VoiceOver Wi-Fi for Android

Open **VoiceOver Wi-Fi** to start listening. Home counts and lists other listening peers on the same trusted IPv4 LAN. Tap **Refresh** to rescan immediately. Discovery also rescans every 30 seconds while the app is active. Tap **Connect** beside a peer to start a connection. The first time, the recipient chooses **Accept** or **Decline**. Later connections use the remembered identities and skip pairing. The active peer card on Home shows latency and recent audio packet errors as graphs, along with media controls and **Disconnect**. Use the **Connections** icon on the right of the top bar to forget saved devices. Leaving the app stops idle discovery. A selected connection can keep playing and recovering through the foreground service. The network must allow mDNS multicast and direct connections between devices.

The joined controls on a device’s Home card put Audio controls on the left and Connect or Disconnect on the right. The Source control appears while **Send local audio** is enabled, and its selection is saved for that peer. Turning on Send enables playback on the other device. Turning on **Play peer audio** during a connection asks the other device to send. Starting capture from a peer request requires approval on the sending device. Changing to a source that requires Android capture consent opens the system prompt. Device playback capture excludes VOW’s own output. Use headphones with microphone capture to avoid acoustic feedback.

Connection setup and audio use UDP. Both peers send outbound probes so stateful firewalls can admit replies.

## Build

Use Gradle 9.7.1, AGP 9.4.0, and JDK 21 or newer. Install Android SDK Platform 37.0, Build Tools 37.0.0, and NDK 29.0.14206865. The app targets Android API 35 and runs on Android 10 or later. Install CMake, `cargo-ndk`, and both Rust targets. The UI library also uses `python3` on `PATH` to verify its packaged brand assets during the build.

From the repository root, prepare the pinned organization UI source and assemble the debug APK.

```sh
python3 tools/android-host/prepare-reverb.py
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --locked
cd android
./gradlew :app:assembleDebug
```

The setup command uses the official `SmallThingz/kotlin-ui` revision, applies VOW’s checked-in `android/reverb/opaque-dropdown-back.patch`, and creates a separate detached worktree at `.dependencies/kotlin-ui-effective`. It keeps any existing upstream checkout intact. Gradle verifies the patch digest, upstream parent, and effective tree, then includes that worktree as project `:native-ui`. VOW’s `smallthingz.ui.vow` source set lives in `android/native-ui/src/main/kotlin` and compiles into that project. The app uses Reverb’s window appearance, toolbar slots, permission cards, and shared controls.

The native task builds `crates/airbridge-android` for `arm64-v8a` and `x86_64`. It places `libairbridge_android.so` under `app/build/generated/airbridge/jniLibs/<ABI>/`. If those two files are built separately, package them using `./gradlew :app:assembleDebug -x :app:buildRustAndroid`. The debug APK is `app/build/outputs/apk/debug/app-debug.apk`.

For a non-debuggable release candidate, run `./gradlew :app:testDebugUnitTest :app:assembleRelease`. Release builds shrink and optimize code and resources. The unsigned APK is `app/build/outputs/apk/release/app-release-unsigned.apk`. It carries both supported ABIs by default. For a smaller APK targeting a specific device, run `./gradlew :app:assembleRelease -PvowAndroidAbi=arm64-v8a` or use `x86_64` for an x86-64 device or emulator. Each command writes to the same output path, so copy the APK before building another ABI.

Run the JNI check on the optimized APK before signing.

```sh
python3 ../tools/android-host/verify-native-stats-dex.py \
  app/build/outputs/apk/release/app-release-unsigned.apk \
  --dexdump "$ANDROID_HOME/build-tools/37.0.0/dexdump"
```

A nonzero exit blocks release. The check reads the exact Kotlin constructor descriptor from the Rust JNI call and verifies it, the receive-only field and getter, and the native stats method in the final DEX.

Sign the APK through the authorized signing workflow and verify its certificate before installing. An in-place Android update must use the certificate expected by the installed application. Confirm a migration path for saved settings and pairings before changing that certificate.

## Capture and playback

- **Device playback** uses Android’s `AudioPlaybackCaptureConfiguration` with a fresh MediaProjection grant each time you enable playback sending, and requires `RECORD_AUDIO`. Android applies the source app’s playback-capture policy. Revoking consent stops sending and releases the capture resources while the Wi-Fi link stays connected.
- **Microphone** uses Android’s microphone permission and foreground audio service. It prefers Rust AAudio input and can fall back to Android AudioRecord if the native stream fails to open or cannot recover during an active, permitted session. Capture requests 48 kHz PCM16. Mono microphone samples feed both channels of the stereo capture buffer.
- **Output** uses Rust AAudio on the device’s selected media route. LC3 and Opus support manual or adaptive bitrate. Opus presets reach 512 kb/s. FLAC uses variable-rate lossless compression and LDAC targets 990 kb/s. Saved PCM16 and μ-law selections move to FLAC on connection. Older peers fall back to LC3. Android can reopen an interrupted audio route while retaining the network session.
- **Service lifetime** follows connection intent. Switching away or opening Recents leaves a selected connection running or recovering. **Disconnect** clears that intent, and idle discovery stops when the app leaves the foreground. Recovery may require a fresh playback-capture grant.
- **Media controls** appear on the active device card as the connected player supports them. Drag the slider to seek when the player allows it. Other players show read-only progress when available. To share Android’s own players, open **Permissions** from the top-left toolbar and choose **Notification access**. Review the request, then grant notification access for VOW in Android Settings.
