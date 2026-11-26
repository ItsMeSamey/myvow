# VoiceOver Wi-Fi for Android

Open **VoiceOver Wi-Fi** from its textured launcher icon. On **Connect**, the app automatically lists nearby devices on the same trusted IPv4 LAN. The network must allow mDNS multicast and direct connections between devices. Select a nearby device to send a request. The recipient chooses **Accept** or **Decline**. There are no addresses or keys to enter. Discovery names are not verified, so accept only requests you recognize.

Android opens with **Play peer audio** enabled. For one-way audio, enable **Send local audio** on the source and peer playback on the destination. Enable both for two-way audio and use headphones. Choose **Microphone** or **Device playback** as the Android source.

**Local audio port** defaults to UDP 49760. Only the audio host uses its configured port. Android is preferred as the audio host when connecting to Linux, regardless of audio direction.

## Build

Use Gradle 9.7.1, AGP 9.4.0 and JDK 17 or newer. Install Android SDK Platform 37.0, Build Tools 37.0.0 and NDK 29.0.14206865. The app targets Android API 35 and runs on Android 10 or later. Install `cargo-ndk` and both Rust targets.

From the repository root, prepare the pinned organization UI source and assemble the debug APK.

```sh
mkdir -p .dependencies
git clone https://github.com/SmallThingz/kotlin-ui.git .dependencies/kotlin-ui
git -C .dependencies/kotlin-ui checkout --detach 2de56c3dd17a06eb47cf4d36c7341012b55a9477
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --locked
cd android
./gradlew :app:assembleDebug
```

Gradle checks the `SmallThingz/kotlin-ui` revision and includes the checkout as project `:native-ui`. The app uses Reverb’s window appearance, compact toolbar, bottom action dock, and shared controls. The checkout requires repository access.

The native task builds `crates/airbridge-android` for `arm64-v8a` and `x86_64`. It places `libairbridge_android.so` under `app/build/generated/airbridge/jniLibs/<ABI>/`. If those two files are built separately, package them using `./gradlew :app:assembleDebug -x :app:buildRustAndroid`. The debug APK is `app/build/outputs/apk/debug/app-debug.apk`.

## Capture and playback

- **Device playback** uses Android’s `AudioPlaybackCaptureConfiguration` with a fresh MediaProjection grant for each session and the Android `RECORD_AUDIO` permission. Android limits the mix to eligible media, game, and unknown usage in the same user profile, subject to the source app’s manifest and capture policies. The strictest app or player capture policy applies. Apps targeting older than Android 10 must opt in. Protected or opted-out playback stays unavailable. When Android exposes no eligible audio, the capture stream can contain silence. VoiceOver Wi-Fi creates no virtual display and captures no video. Android may revoke consent during a session, which closes the link and releases audio resources.
- **Microphone** uses Android’s microphone permission and foreground audio service. It prefers Rust AAudio input and falls back to Android AudioRecord if the native stream cannot open. Capture requests 48 kHz PCM16. Mono microphone samples are duplicated into both transport channels.
- **Output** uses Rust AAudio on the device’s Android-selected media route. The wire format is 48 kHz, stereo, signed 16-bit PCM. Each packet carries 120 frames, or 2.5 ms of audio. Android starts with a two-packet receive jitter target, corresponding to 5 ms of audio. The transport can increase initial buffering to cover one audio callback, up to eight packets (20 ms) for that startup threshold. The transport discards capture before pairing or when the send queue fills. Playback uses silence when audio is unavailable. Round-trip status reports transport RTT. Capture, output, route changes, and network conditions also affect audible latency.
- **Background use** runs in a foreground service. On Android 13 and later, **Enable session notifications** lets you opt in to the notification and its **Disconnect** action. You can start and end a session from VoiceOver Wi-Fi without enabling notifications. Full-duplex operation may cause acoustic feedback when the microphone and loudspeaker are both active. [Android notification permission](https://developer.android.com/develop/ui/compose/notifications/notification-permission)
