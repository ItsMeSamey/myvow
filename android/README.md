# VoiceOver Wi-Fi for Android

Open **VoiceOver Wi-Fi** and tap **Start** to begin listening. **Nearby devices** lists other listening peers on the same trusted IPv4 LAN. Tap a peer to send a request. To respond to one, open the app and choose **Accept** or **Decline**. **Disconnect** ends the audio session and keeps your device discoverable. **Stop** ends listening as well. The network must allow mDNS multicast and direct connections between devices.

Open **Settings** from the gear in the top-right corner to change audio direction. **Play peer audio** starts enabled. For one-way audio, enable **Send local audio** on the source and peer playback on the destination. Enable both for two-way audio and use headphones. You can change the switches during the connection. To switch sources, turn sending off, pick the source, then turn sending back on.

The audio link uses UDP. Each app starts at port 49760 and advances to the next available port. Nearby discovery and the approved connection offer supply the chosen endpoint automatically.

## Build

Use Gradle 9.7.1, AGP 9.4.0 and JDK 17 or newer. Install Android SDK Platform 37.0, Build Tools 37.0.0 and NDK 29.0.14206865. The app targets Android API 35 and runs on Android 10 or later. Install `cargo-ndk` and both Rust targets.

From the repository root, prepare the pinned organization UI source and assemble the debug APK.

```sh
mkdir -p .dependencies
git clone https://github.com/SmallThingz/kotlin-ui.git .dependencies/kotlin-ui
git -C .dependencies/kotlin-ui checkout --detach 9d15ce06623b6522ce44108640624f89a33728bf
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --locked
cd android
./gradlew :app:assembleDebug
```

Gradle checks the `SmallThingz/kotlin-ui` revision and includes the checkout as project `:native-ui`. The app uses Reverb’s window appearance, launcher identity in the toolbar, bottom action dock, and shared controls. The checkout requires repository access.

The native task builds `crates/airbridge-android` for `arm64-v8a` and `x86_64`. It places `libairbridge_android.so` under `app/build/generated/airbridge/jniLibs/<ABI>/`. If those two files are built separately, package them using `./gradlew :app:assembleDebug -x :app:buildRustAndroid`. The debug APK is `app/build/outputs/apk/debug/app-debug.apk`.

## Capture and playback

- **Device playback** uses Android’s `AudioPlaybackCaptureConfiguration` with a fresh MediaProjection grant each time you enable playback sending, and requires `RECORD_AUDIO`. Android applies the source app’s playback-capture policy. Revoking consent stops sending and releases the capture resources while the Wi-Fi link stays connected.
- **Microphone** uses Android’s microphone permission and foreground audio service. It prefers Rust AAudio input and falls back to Android AudioRecord if the native stream cannot open. Capture requests 48 kHz PCM16. Mono microphone samples are duplicated into both transport channels.
- **Output** uses Rust AAudio on the device’s Android-selected media route. The wire format is 48 kHz, stereo, signed 16-bit PCM. Each packet carries 120 frames, or 2.5 ms of audio. Android starts with a two-packet receive jitter target, corresponding to 5 ms of audio. The transport can increase initial buffering to cover one audio callback, up to eight packets (20 ms) for that startup threshold. The transport discards capture before pairing or when the send queue fills. Playback uses silence when audio is unavailable. Round-trip status reports transport RTT. Capture, output, route changes, and network conditions also affect audible latency.
- **Background use** runs in a foreground service from **Start** until **Stop**. On Android 13 and later, use **Enable notifications** in Settings while listening to see incoming requests in the listener notification. Tap the notification to open the app and respond. Use headphones for full duplex to avoid feedback. [Android notification permission](https://developer.android.com/develop/ui/compose/notifications/notification-permission)
