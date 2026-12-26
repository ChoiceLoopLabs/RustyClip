# Changelog

## 0.11.9 - Offline voice clipping and Drive previews (prerelease)

- Opt-in hands-free replay activation using a separately provisioned and verified offline Vosk model, native Windows microphone capture, fast grammar prefilter and unrestricted exact-command verification. Built-in and optional custom phrases; no cloud speech recognition.
- Dedicated Voice Clipping settings for microphone, sensitivity, activity, command testing and shared save sound. Voice recognition is independent of audio included in clips.
- Existing replay pipeline, clip duration, capture preferences, upload policy and hotkeys are reused; stale, unready and overlapping voice triggers are rejected.
- Includes the 0.11.8 local thumbnail and authenticated Drive preview improvements below. Public Google sign-in remains unconfigured.
- Optional Setup-VoicePack.ps1 provisions checksum-pinned upstream artifacts beside the executable only when explicitly run; no VoicePack binaries are redistributed.
- Verification: 247 regular Rust tests and 14 selected opt-in tests passed; synthetic voice detection accepted 25/26 command fixtures and rejected all 58 negative fixtures. Simulated background processing averaged 0.55% CPU in the tested setup. Physical microphone, fullscreen gameplay, real-world background noise, broad hardware/accent/language support and live Google Drive were not tested.

## 0.11.8 - Drive preview development candidate (unpublished)

- New saved local clips automatically receive a representative 832×468 JPEG using bounded single-frame seeks; retry skips dark transition frames when another actual video frame is brighter.
- Drive-only rows request the current Drive-native thumbnail using the existing narrow OAuth grant, without fetching video. Preview retrieval is visible-row driven, limited to two concurrent jobs, cancelled on scroll/navigation, and uses a private raster-only grant/file cache. Thumbnail loading and error states include retry controls.
- Newly verified Drive-only captures can generate and retain a thumbnail image before verified staging removal; a best-effort same-file Drive thumbnail hint is sent only if Drive has no native thumbnail. No separate Drive image file, video duplication, or sharing changes.
- The previous measured title/date grouping and exact-UUID retry lookup improvements are included. Candidate build does not publish or install itself.
- Drive-only video still opens in the authenticated browser. No automatic full-video download or background hover-video decoding; unavailable provider thumbnails show an actionable retry. Cached local timeline sheets can cycle their five sampled frames on grid hover, without invoking a video decoder; reduced-motion mode disables the animation.

## 0.11.7 - Capture, storage and usability reliability (prerelease)

- Library-first native Rust dashboard with optional Medal Dark charcoal palette, compact navigation, and existing Liquid Glass/Frosted/Solid appearance options; existing appearance preferences remain honored. Improved clip filtering/counts, status contrast, long label truncation, reduced-motion notifications and uncluttered controls.
- DirectShow explicitly selected microphone/legacy playback devices are no longer silently dropped or widened during retries; missing/ambiguous inputs report an error, and optional metering can fall back without removing the selected input. A failed pause is never treated as proof capture stopped; retry until confirmed.
- Settings reload/save failures now acknowledge rollback of recorder, shortcut and startup state, report incomplete restoration, and preserve previous settings where possible.
- Damaged or unreadable clip metadata is preserved instead of overwritten. New upload receipts bind to the exact local source identity. Older unbound or conflicting same-name history is visibly unverified, does not claim backup, and blocks metadata editing/upload/removal while keeping local playback available. Historical cloud-only rows remain readable when not conflicted. No automatic reupload or migration.
- Pending automatic uploads can be promoted manually for the same verified grant and destination; old cross-grant or changed-destination checkpoints are preserved instead of rerouted. A completed queue item cannot falsely mark a current file Uploaded without its matching receipt.
- Native file removal attempts the Recycle Bin and leaves Windows permanent-delete warnings enabled. Corrupt preview cache images can regenerate without following redirected or nonregular files.
- Clip viewer previous/next follows the actual search/filter/sort order. Long game and shortcut labels use explicit ellipses and full tooltips. Search hint now reflects all searchable clip fields.
- 197 Rust tests passed (188 regular + nine safe opt-ins, zero failures) and six Python release-audit tests passed; eight opt-ins remain untested. Generated replay/trim/audio/ACL/queue fixtures, Intel QSV plus libx264, and 20 consecutive QSV exports passed. Exact optimized binary diagnostic, a 10.000-second synthetic-window H.264 640x360 30 fps replay without audio, native generated media playback, isolated appearance/navigation/history UI and version label were verified. Physical audio endpoints, actual Drive accounts, broad GPU coverage, long uptime, and permanent file removal were not exercised. Previously frozen exports may delay shutdown; rolling segment publication lag has not been separately benchmarked.

## 0.11.6 - Clear glass local-first beta (pre-release)

- Unified native clear-silver glass styling across the dashboard, clip library and detail views, settings, game groups, uploads, Drive navigation, and notifications. Clear/silver is the default accent for new profiles; previously selected accents remain available.
- Windows Desktop Acrylic provides compositor-managed blur when supported; controls use lightweight translucent surfaces, rounded highlights, restrained elastic hover, and a readable solid fallback. Adjustable glass tint now supports 10–90%, with a 20% fresh-profile default. The native player uses coordinating neutral controls without changing media pixels.
- Preserves recording, audio, hotkeys, upload and storage behavior. The previous optional clip-save chime and local-first beta limitations remain.
- 174 regular Rust tests and all six Python release-audit tests passed, with 17 opt-in Rust tests excluded. Added regression coverage for bounded pill geometry, clear accent and tint round-trip, and neutral translucent control fills. Local visual QA used only synthetic media and an isolated dashboard profile: all seven settings tabs, library, clip detail and silent native playback verified. Physical capture, real accounts, broad hardware and prolonged runtime were not re-tested for this presentation-only update.

## 0.11.5 - Verified local-first beta (pre-release)

- Play an optional short sound after successful replay saves; configurable in Settings > System. Includes all 0.11.1–0.11.4 improvements below.
- 171 default Rust tests passed (zero failures; 17 opt-in tests excluded). Windows native playback, live global hotkey replacement/conflict/restart, synthetic replay save and one accepted sound submission verified. Public OAuth, long-running and broad hardware testing remain outstanding.

## 0.11.4 - Private playback and shortcut repair (unpublished)

- Normalize validated local Windows drive paths before native media playback; show specific Windows playback errors.
- Apply recorded clipping shortcuts directly to the live global hotkey and persist the registered shortcut independently of unrelated recording settings.
- Hide repetitive recorder status from the header and game banner; retain the Actions menu and system tray controls.
- Add an explicit System setting to start the replay buffer on app launch, while fresh profiles remain paused until enabled by the user.

## 0.11.3 - Private full-app regression candidate (unpublished)

- Move frozen replay export, validation and upload enqueue off the capture-control worker; bound clip admission and prevent conflicting configuration and Google destination changes while a clip is saving.
- Repair failed/disconnected upload status, serialize queue retry claims, and reconcile verified cleanup receipts without requiring network access or deleting additional files.
- Clear the previous Drive route before replacing a developer OAuth client, even if credential replacement fails.
- Bound native dashboard IPC snapshots with explicit truncation/error feedback, reject outdated Drive folder pages after account changes, and prevent deletion controls for unfinished uploads.
- Keep native player controls usable when resized and report failed external-player launches without pausing playback.

## 0.11.2 - Private Drive-only storage candidate (unpublished)

- Optional Google Drive-only storage for newly captured clips, using private temporary staging. The app removes staged MP4s only after checking the exact uploaded binary SHA-256, byte length, file ID, folder, and non-trash status against a fresh Drive response.
- Preserve unverified, interrupted, failed or changed local media; retain metadata and a Drive view link after verified cleanup. Existing local clips are never automatically moved or deleted.
- Use a sealed queue checkpoint and an exclusive, verified Windows file handle for cleanup, including restart recovery. Public production OAuth provisioning remains outstanding.

## 0.11.1 - Debug and reliability candidate (unpublished)

- Handle rolling segment retirement/rename races without falsely stopping capture; bound playlist reads.
- Reject invalid Windows clip IDs, reparse-point files and oversized metadata; retain recognized system/microphone track labels during trim; handle native playback shutdown and message-loop errors.
- Persist cleared capture crop offsets; preserve valid settings on media-directory lookup errors; bound config and OAuth file reads.
- Require confirmed capture quiescence for Google sign-in and import; prevent overlapping pause/resume transitions.
- Recover from disconnected dashboard and thumbnail-worker failures; clear stale indicators and reconcile settings edit conflicts.
- Bound resumable upload attempts and Drive folder pagination; deduplicate equivalent local paths; clarify stable updater behavior for newer prerelease builds.

This revision is a local maintenance candidate. Production OAuth provisioning, audible audio/synchronization, broader GPU compatibility and extended runtime stability remain outstanding. Integrated formatting, all-target check, clippy and optimized build succeeded. 148 normal tests passed, zero failed; seven selected integration fixtures passed, including generated Intel QSV/software replay exports, audio meter/track-label and malformed-media validation, and private-directory ACL checks. Six archive-audit tests passed. These fixtures did not record a real desktop, microphone, or live audio.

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
