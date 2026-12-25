# RustyClip

**Capture the moment, keep the clip.**

RustyClip is an early-beta native Windows 10/11 x64 replay recorder written in Rust. Keep a rolling replay buffer, save the last 30 seconds with **Alt+F10**, and organize your captures in Studio. No account is needed for local recording.

## Download

Download the **0.11.6 local-first beta** Windows ZIP (under pre-releases) from [GitHub Releases](https://github.com/ChoiceLoopLabs/RustyClip/releases), extract all files to a local SSD, verify the SHA-256 checksum, and launch **RustyClip.exe**. Development builds are not automatically published. These beta executables are unsigned; Windows SmartScreen may show a warning. Do not disable security protections or bypass a warning just to run the app.

On first launch, choose **Download and set up** if prompted. RustyClip offers a one-time user-approved download of a checksum-pinned FFmpeg vendor archive (about 114 MiB) directly from its upstream provider. No separate manual FFmpeg install, external installer, admin rights, or PATH changes are needed. Internet is required for initial setup; local capture works offline afterward.

## Quick start

1. Review the selected display and audio sources. Fresh profiles start **paused**, with automatic Drive uploads, automatic clipboard copy and Windows startup off by default. RustyClip defaults to selected-display capture. Manual exact-window capture and a detected-game target suggestion are available; review the target and press Save before resuming. Close sensitive windows and notifications before recording.
2. Select **Actions > Resume replay buffer**. Wait for the replay buffer to fill, then press **Alt+F10** or select Clip Now. Change the live global shortcut in Settings > Hotkeys; recording a shortcut applies it immediately. Use Actions or the system tray to pause or quit. In Settings > System, optionally enable recording on launch or mute the short clip-saved chime.
3. Browse local captures in Library. Closing Studio can leave the tray recorder running depending on settings; quitting stops the app. Library features include clip labels, thumbnails, game metadata, local playback fallback and sampled previews.
4. Open **Settings â†’ System â†’ Updates â†’ Check for updates** to check for a newer stable GitHub release. The app contacts only the public release API on request and offers an explicit button to open the verified release page. No update binaries are downloaded, started or installed automatically. GitHub may see your IP address/version; no clips, Google credentials or account IDs are sent.

## Features and limits

- Local rolling recording (15-300 second buffer (legacy 10-14-second settings retained)) with hardware-adaptive video encoder selection and software fallback. Windows desktop duplication and eligible GDI fallback capture the selected display; explicit GDI game-window selection fails closed rather than switching to monitor capture. Protected/exclusive surfaces, minimized or obscured windows, and device/resolution changes may interrupt capture. Full automatic game switching is not implemented.
- Optional microphone and system playback capture on supported Windows endpoints. Fresh profiles can capture all active supported outputs; existing settings may select one output. Game-only or per-app audio exclusions are not implemented. Incorrect routing, muted/protected sources or unsupported devices may produce silence.
- Automatic game labeling and locally cached artwork, including recognized public Steam artwork where available. Unknown games use neutral artwork; local images and explicit game mappings can help. Identification is approximate and does not guarantee every launcher or individual Roblox experience.
- Local clips, editable titles, saved game labels and technical metadata, thumbnails and sampled previews. Original exported MP4s are preserved unless deliberately removed. Google Drive is optional and its public sign-in remains unconfigured.
- Private profile storage and a paused-by-default recorder. The public ZIP contains no personal clips, settings, tokens or cached artwork.

The **0.11.6 local-first beta** is a tested pre-release, not the complete production MVP. It includes the clear-silver glass redesign with native Acrylic where supported, earlier library, trim/export and recorder improvements, fixes native playback of ordinary Windows profile paths, applies custom hotkeys immediately, simplifies recorder status controls, and adds optional startup capture and clip-save sound feedback. Do not rely on native playback across Windows editions yet; an external/default player fallback exists. Public Drive sign-in is unavailable; audible audio, broad hardware compatibility and long-running reliability remain unverified. The stable update checker does not list pre-releases. See [changelog](CHANGELOG.md) for precise status and [feature limits](docs/feature-limitations.md), [game recognition](docs/game-detection.md), [media setup](docs/media-setup.md), and [troubleshooting](docs/troubleshooting.md).

## Google Drive (private test implementation)

Public beta packages do **not** embed the publisher's Google OAuth configuration. Public Google sign-in is not enabled. The optional uploader has a private-test implementation using Google's official browser sign-in, narrow `drive.file` permission, Windows DPAPI-protected authorization/jobs, and explicitly selected destination. It never changes Drive sharing permissions. Existing destination permissions can affect inherited access; public or unverifiable upload destinations are blocked. Original local videos survive failed uploads. There is an experimental, opt-in **Settings → Google Drive → Google Drive only (new clips)** mode for authorized developer/private testing. New captures are staged in the private Windows profile; after Drive returns matching SHA-256, file size, identity and destination, their temporary video is removed and a Drive link remains in the library. Failed, unverified or interrupted clips remain local for recovery. Existing recordings are never migrated or deleted by enabling this option. The replay buffer still uses bounded temporary local storage, and explicit exports may create local copies. A private profile, connected authorized Google account and permitted destination are required. See [Drive privacy](docs/drive-privacy.md) and [publisher setup](OAUTH.md). Public Google onboarding requires a separately approved and verified OAuth configuration.

## Verification and release status

The previous 0.11.5 release passed 171 regular Rust tests with zero failures (17 opt-in tests were excluded from that default run). On Windows, a 1080p60 H.264 synthetic clip with three AAC tracks played in the repaired native player; the new global shortcut registered, fired, rejected conflicts, and persisted after a restart. In the exact 0.11.5 executable, a 15-second 640x360 synthetic replay with no audio tracks saved and fully decoded, submitting one clip-success chime to Windows. Fresh profiles remain paused. Normal recording can start on open when explicitly enabled. The physical playback audibility of the chime and audible gameplay audio were not independently measured. 0.11.6 passed 174 regular Rust tests with zero failures (17 opt-in tests excluded), and all six Python release-audit tests. The identical clear-glass presentation was tested in the preceding candidate against an isolated synthetic dashboard, including all seven Settings tabs, the library, clip detail and silent native playback. Existing capture and account workflows were not re-tested. The portable ZIP preserves the versioned executable byte-for-byte and undergoes the same source and distribution privacy and integrity audits.

0.10.0 was the earlier public beta; 0.11.0 includes the capture compatibility fix. Its FFmpeg 9.1 input-queue argument issue was corrected in the unpublished local 0.10.1 compatibility patch. One real local 0.10.1 Roblox lobby clip (1600x900, 60 FPS, 30s H.264 with AAC) passed full media decode; its audio samples were silent. This proves saved video and stream structure in that specific laptop test, not audible gameplay/audio synchronization, moving-game performance, or correctness of the later combined candidate. The first integrated 0.11.0 Windows build subsequently saved and fully decoded one 1080p60 and 20 consecutive 720p30 real Roblox replays on an Intel QSV laptop. The 1080p60 run had two capture watchdog interruptions; 720p30 completed without another interruption. Native playback, seeking, fullscreen, rename, trim, export, and search were verified with generated local test media. The recording audio track was silent on the muted test output. Export appearance averaged 12.695 seconds (range 5.82-19.91) in the 720p30 test. The final recovery revision adds bounded retry behavior and passed a subsequent real 1080p60 QSV smoke run of three distinct replays (each full-decoded, no watchdog interruption during the short run). Audible audio/sync, device reconnect, broader GPU systems, game FPS impact and 24-hour reliability remain unverified.

The release pipeline uses a checksum-pinned media dependency, bounded network responses, private per-user storage, exact dependency notices, remapped build paths, and an archive/privacy gate. No security audit guarantees anonymity or complete safety. Review [privacy](PRIVACY.md), [security policy](SECURITY.md), [release packaging and privacy gate](docs/release-packaging.md), and [third-party obligations](THIRD_PARTY.md).

## Build and contribute

Use modern stable [Rust for Windows](https://rustup.rs/) and the MSVC C++ Build Tools, with the supplied lockfile:

```powershell
cargo test --locked
cargo build --locked --release
```

The development executable is `target\release\rimfall-clip.exe`. Do not distribute development builds: follow the [anonymous release build and packaging procedure](docs/release-packaging.md). After media setup, `--doctor` checks tools and configuration; `--test-capture` records the selected display into the configured local profile and never uploads. Use that command only with an isolated test profile and an authorized safe test scene/audio. Do not publish private clips or unrestricted diagnostic logs.

See [Contributing](CONTRIBUTING.md) and [License](LICENSE).
