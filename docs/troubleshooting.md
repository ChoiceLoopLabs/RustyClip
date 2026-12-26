# Troubleshooting RustyClip

The 0.11.9 local-first prerelease is available under GitHub pre-releases; the stable-only update checker will not show it. Check **Settings → System → Updates** for a visible stable release. Do not disable Defender/SmartScreen, bypass warning screens, install unverified tools, or erase your recording folder to troubleshoot.

## RustyClip opens but cannot capture

1. Extract the complete release folder to a local SSD, not directly inside a ZIP or removable drive. Launch RustyClip.exe.
2. If the media setup prompt appears, read it and approve the one-time **Download and set up** action only if you want to install the supported FFmpeg dependency. It needs internet for the initial download; the archive is checked against a pinned checksum. Do not replace it with an unknown executable or add directories to PATH manually. Try again if the network was interrupted.
3. Fresh profiles start paused. Check the tray/Studio state and select Resume, then wait for the full selected replay duration before clipping. Check the chosen display, resolution, encoder and replay length.
4. Try borderless/windowed gameplay, a normal Windows account and the default **Auto** encoder. Protected-content surfaces and exclusive fullscreen can prevent capture. Intel/NVIDIA/CPU compatibility differs by PC and driver. Do not claim a hardware encoder is working merely because it was selected in settings; examine the actual recording and diagnostics.
5. If 0.10.0 fails on FFmpeg 9.1 with an input queue-option error, use the 0.11.9 pre-release (the compatibility fix was introduced in 0.11.0); don't edit unknown command flags or download an unofficial build from a third party.

Advanced diagnostic commands for an already-installed trusted candidate:

```powershell
.\RustyClip.exe --doctor
```

This checks configuration and media dependencies. Do not run `--test-capture` on a desktop containing private material: that command captures the configured display into the selected local profile. Use a disposable isolated QA profile and approved display scene/audio; it must not upload.

## Alt+F10 does not save a clip

- Make sure the recorder is resumed and buffer readiness shows sufficient seconds. A keyboard combination can be occupied by another application; choose a different shortcut in settings and save it, or use the Studio capture button to verify the recorder independently.
- Short startup, power/display/device changes, or an interrupted FFmpeg process can leave less buffer than expected. Wait for readiness and try again. Confirm output folder exists, Windows permits writing it, and there is sufficient free SSD space.
- A clip created locally in the configured folder is independent of Google Drive upload. If the file exists but has no catalog entry, let background inspection complete and reopen the library. Do not delete the original recording while debugging.

## No game sound, microphone or wrong audio device

- Confirm Windows is actually playing a known audible source. Verify volume/mute on the application's own output device without changing Windows security or grant settings.
- RustyClip defaults on a fresh profile to supported active playback outputs; existing settings may be single-output or muted. Check system audio toggle, mix/follow-default/selected output, microphone selection and microphone mute/volume. Enable a mic only deliberately. Phone Bluetooth/USB/HDMI device changes may introduce gaps; an unavailable explicitly selected device may produce silence rather than silently switch to a different device.
- Save changed settings and allow the buffer to refill, because some capture settings restart it. An audio meter and an AAC stream are not proof that the intended source was audible. Make a short local test with an authorized known audible source and review it; distinguish silent stream, missing track, wrong audio route and actual A/V sync.
- Per-app game-only audio and exclusions are not implemented. DRM/exclusive output and inaccessible streams can remain silent. Local 0.10.1 testing confirmed a valid video and audio-stream structure, but that example's samples were silent. Do not interpret it as audio signal validation.

## Clips feel stuttery, use high RAM, or consume disk space

Try Auto hardware selection and a lower resolution/FPS/bitrate if the PC cannot sustain capture while playing. Use an SSD and compare the same game/scene with capture paused versus recording. Do not change global GPU, security or system power settings solely to hide recorder trouble. Rolling-buffer disk use depends on duration/bitrate and export workload; completed MP4s are preserved and can occupy substantial space. Review the clips folder and remove only recordings you no longer want. Never delete an entire active capture/profile directory while RustyClip is running. Physical NVENC/QSV/CPU performance, device reconnect and long sessions need actual testing; 24-hour stability is not certified.

## Game title or artwork is incorrect

Focus the game itself, not its launcher. Recognition may take two foreground observations, and a short Alt+Tab transition can retain the previous game briefly. Unknown titles remain Desktop/neutral. The app does not identify every launcher or Roblox experience; see [Game detection](game-detection.md). Use a supported local mapping or image override for an unknown game if available. Steam covers require initial network lookup; cached/locally selected art can work offline. A game label reflects the sampled replay window, not a guarantee of every frame's content.

## Preview, playback, trim or export problems

Open the original MP4 in the Windows default video app to distinguish source-file corruption from a preview/player issue. Preview images are cached samples, not playback themselves. The MVP's experimental playback work is not verified across Windows editions; use external fallback if necessary. Trim creates a separate MP4, preserving the original; wait for its background job and confirm the new file before sharing. Verify sufficient free space and a valid range (at least half a second). Export to a permitted local folder and check the exported result in a player. Do not overwrite or delete the original merely to retry a failed operation.

## Google Drive sign-in or upload fails

Public Google OAuth is not configured in current published packages. Do not enter credentials on unofficial sites or paste personal tokens into application support threads. The optional uploader is for authorized/private testing until a separately verified publisher OAuth client exists. For an authorized test setup, use the official browser sign-in, verify the connected account and a private writable destination, then deliberately enable automatic uploads if wanted. Shared or unverifiable destinations must block transfer; local recordings are retained. Switching accounts does not reroute old pending jobs. Disconnect/review consent in Google if needed. See [Drive privacy](drive-privacy.md) and [OAuth setup](../OAUTH.md).

## Report an issue safely

Use [GitHub Issues](https://github.com/ChoiceLoopLabs/RustyClip/issues) for non-sensitive reports or the [security policy](../SECURITY.md) for sensitive defects. Provide exact version, Windows version, tested GPU/encoder, resolution/FPS, whether local/offline or media setup is involved, reproduction steps and a short redacted error. Never post raw private captures, access tokens, personal device IDs, full configuration/profile files or unreviewed logs. The candidate's logs may include local paths or operational details. If a clip must be shared, use a short synthetic test capture containing only public/authorized material.

## History unverified or unavailable audio

An older Drive record or damaged metadata may share a local filename without a matching source identity. RustyClip preserves both records and does not claim the local file is backed up. Local playback and file location remain available. Check the original file and verified cloud copy, and use a unique local filename before scheduling a new upload; do not delete either copy merely to clear the warning. Previous-account upload checkpoints are retained and cannot silently move to a new grant or destination.

If an explicitly selected DirectShow device is unavailable or ambiguous, reconnect it or select the correct available endpoint in Settings. A pause error means recording may still be active until Windows confirms stop; wait for confirmation before opening sensitive windows or account setup.

## Voice clipping unavailable

Verify you have the 0.11.9 prerelease and have manually run Setup-VoicePack.ps1 beside RustyClip.exe. The app does not download the optional pack automatically. The helper refuses to overwrite an existing pack; preserve it for troubleshooting and do not bypass security policies. Review Windows microphone access and select the intended active microphone. Test detection before enabling hands-free capture.
