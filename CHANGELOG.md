# Changelog

## 0.11.0 - Verified local-first beta (pre-release)

### Added or improved in the integration source

- A clearer local-first Studio/library workflow, including recent clips, game grouping/filtering, title search and sorting, and clip detail controls.
- Non-destructive trim workflow: a new MP4 is prepared and validated without replacing the original. Explicit MP4 export and existing title editing, thumbnails, sampled previews, and local clip operations remain part of the library design.
- Native Windows Media Foundation playback, seeking, volume and fullscreen controls, with explicit Windows/default player fallback. Verified visually on generated media in the initial integrated 0.11.0 build.
- Recorder and audio handling continue to use local rolling capture, hardware-adaptive video encoder selection, and Windows playback/microphone paths with opt-in settings. The FFmpeg 9.1 input-option compatibility patch from the local 0.10.1 work is included in the candidate lineage.
- MVP verification matrix and release checks: clean-profile launch, consecutive clips, audio signal/sync, device changes, performance, storage/restart, privacy and publication readiness.

### Verification status

0.11.0 is a local-first pre-release. Its integrated source passed cargo check, formatting, 134 normal tests (0 failures, including four added watchdog tests), five separately executed synthetic tests (including 20 distinct QSV fixture exports and software encoding), and real generated-media trim/export and decode verification. Clippy completed with nonfatal maintenance warnings. The 439-version OSV scan found five unmaintained advisories, two in the Windows dependency tree, and no known vulnerability reported. The initial optimized build, native playback and library workflows were verified. Later watchdog improvements track monotonic segment progress, allow bounded grace, limit repeated encoder/backend retries, and pause with actionable feedback after recovery exhaustion. The final recovery revision passed a sanitized optimized build, archive audit, and three real 1080p60 QSV/DDA smoke replays after the watchdog fix: all fully decoded, with no interruption in the short test. Longer 1080p60 reliability remains unverified. The preceding local 0.10.1 test produced one real Roblox lobby clip (1600x900, 60 FPS, 30s H.264 video, AAC stereo stream) that decoded cleanly. The sampled video showed the Roblox lobby, but audio was silent; this does not establish audible audio capture or synchronized gameplay audio. The result is not a verification of all 0.11.0 changes. The initial integrated build subsequently saved twenty consecutive 720p30 real Roblox replays plus one 1080p60 clip; all 21 fully decoded. 1080p60 had two interruptions; 720p30 completed without another interruption. The 20 clips were 30.000-30.016 seconds with stream-duration gaps <=16 ms, not proof of actual A/V signal sync. Audible audio, physical microphone/output reconnect, actual gameplay FPS impact, cross-hardware capture and sustained 24-hour stability remain unverified. Public production OAuth sign-in remains unverified.

## 0.10.1 - local capture compatibility patch (unpublished)

- Removed unsupported FFmpeg 9.1 input-side `thread_queue_size` arguments from the Desktop Duplication/PCM, GDI display and DirectShow audio command construction. Earlier 0.10.0 capture attempts hit an input-option parse failure with FFmpeg 9.1.
- Local test evidence: one Roblox game lobby MP4, 1600x900 H.264 at 60 FPS, 1,800 frames, video 30.000s, AAC stereo at 48 kHz and 30.016s; full decode passed. AAC samples were silent in that capture. Game metadata was Roblox; Drive upload and automatic clipboard copying were disabled.
- No production release or game/project publication was performed for this local patch.

## 0.10.0 - previous public early beta

- Public native Windows replay utility and audited source released at [v0.10.0](https://github.com/ChoiceLoopLabs/RustyClip/releases/tag/v0.10.0).
- Manual GitHub release checker with stable semantic-version comparison and explicit browser-open action; no application auto-download/installation.
- One-time user-approved, checksum-pinned FFmpeg vendor setup; no bundled FFmpeg binaries or private user profiles in the public download.
- Local-first gameplay labeling, cached artwork, playback/system audio controls, clip catalog and optional private-test Drive workflow. Public Google sign-in not configured.
- Known capture compatibility issue addressed in the unpublished local 0.10.1 patch, noted above. The fix is included in the 0.11.0 pre-release.
