# RustyClip

**Capture the moment, keep the clip.**

RustyClip is an early-beta, native Windows 10/11 x64 replay recorder written in Rust. Keep a rolling replay buffer, save the last 30 seconds with **Alt+F10**, and manage your captures in a native, dark-glass-inspired Studio. No account is needed for local recording.

## Download

Download the latest Windows ZIP from [GitHub Releases](https://github.com/ChoiceLoopLabs/RustyClip/releases), then extract all files to a local SSD and launch **RustyClip.exe**. Verify the SHA-256 checksum against the release's published checksum. These early-beta builds are unsigned; Windows SmartScreen may show a warning. Do not disable your security protections or bypass a warning just to run the app.

On first launch, choose **Download and set up** if prompted. RustyClip downloads and verifies a checksum-pinned FFmpeg vendor archive (about 114 MiB) once, from its original upstream provider. No separate manual FFmpeg install, external installer, admin rights, or PATH changes are needed. Internet is required for this first setup; local capture works offline afterward.

## Quick start

1. Review recording settings and what is visible on the chosen display. Capture starts **paused**, with auto-upload, clipboard copying, and Windows startup off by default.
2. Select **Resume**. Wait for the replay buffer to fill, then press **Alt+F10** or select **Clip Last 30s**.
3. Browse your clips in **Library**. Close Studio to keep the tray running, or use **Pause Buffer**/**Quit** to stop capture.
4. Open **Settings → System → Updates → Check for updates** to check for a newer stable GitHub release. The app contacts only the public release API on request, then offers an explicit button to open the verified release page. No update binaries are downloaded, started or installed automatically. GitHub may see your IP address and version; no clips, Google credentials or account IDs are sent.

## Features and limits

- Rolling local recording with hardware-adaptive H.264/HEVC encoding and software fallback. Save a clip without recording an entire session. Buffer durations are configurable (10–120 seconds).
- Windows Desktop Duplication with GDI fallback; captures the selected display, not an isolated game process. Hide notifications and sensitive windows before enabling capture. Protected content, exclusive fullscreen and device changes can interrupt capture; windowed/borderless games are recommended.
- Native system playback capture with optional microphone and configurable audio endpoints. Device/driver and protected-stream limitations apply; per-app audio exclusions are not implemented.
- Game recognition and locally cached artwork, including public Steam artwork where recognized. Unknown games use neutral artwork; users can choose their own image.
- Clip library with editable labels, local playback, sampled preview, and observed technical stream metadata. No automatic deletion of exported MP4s.
- Local clips and settings remain in the current Windows profile. Existing portable override profiles remain local-only; normal private AppData is recommended.

See [feature limits](docs/feature-limitations.md), [game recognition](docs/game-detection.md), and [media setup](docs/media-setup.md).

## Google Drive (private test builds only)

Public beta packages do **not** embed the publisher's Google OAuth configuration. Public Google sign-in is not enabled. The optional uploader has a private-test implementation using Google's official browser sign-in, narrow `drive.file` permission, Windows DPAPI-protected authorization/jobs, and explicitly selected destination. It never changes Drive sharing permissions. Original local videos survive failed uploads. See [Drive privacy](docs/drive-privacy.md) and [publisher setup](OAUTH.md). Public Google onboarding requires a separately approved and verified OAuth configuration.

## Security and early-beta status

The release pipeline uses a checksum-pinned media dependency, bounded network responses, private per-user storage, exact dependency notices, remapped build paths, and an archive/privacy gate. Fresh profiles do not start capturing automatically. Known limitations include hardware coverage, sustained gameplay performance, unsigned executable distribution and unfinished public Google OAuth onboarding. No security audit can guarantee anonymity or complete safety. See [security policy](SECURITY.md), [release packaging and privacy gate](docs/release-packaging.md), and [third-party obligations](THIRD_PARTY.md).

## Build and contribute

Use modern stable [Rust for Windows](https://rustup.rs/) and the MSVC C++ Build Tools, with the supplied lockfile:

```powershell
cargo test --locked
cargo build --locked --release
```

The development executable is `target\release\rimfall-clip.exe`. Do not distribute development builds: follow the [anonymous release build and packaging procedure](docs/release-packaging.md). After media setup, `--doctor` checks tools and configuration; `--test-capture` records the selected display into the configured local profile and never uploads. Use an isolated test profile before capturing anything sensitive.

See [Contributing](CONTRIBUTING.md) and [License](LICENSE).
