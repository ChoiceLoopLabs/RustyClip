# RustyClip privacy notice

**RustyClip is local-first.** No account is needed to record clips. This notice describes the desktop application, including optional network features. The 0.11.0 local-first beta is a pre-release. Public Google Drive sign-in is not enabled. The project is distributed by ChoiceLoopLabs; public support information is listed on the project's [privacy page](docs/privacy.html).

## What recording means

RustyClip records the selected Windows display into a rolling local replay buffer when capture is enabled. It is not a game-only screen recorder. Depending on your settings, your clip can include notifications, other open windows, voice chat, browser/music audio and an enabled microphone. Choose your display and audio outputs carefully; pause capture for private activity. On a fresh profile capture starts paused, and Windows startup, automatic Drive uploading and automatic clipboard copying are off by default. RustyClip does not adjust Windows speaker volume or mute state.

Windows playback audio may include all supported active outputs or an output you select. Microphone recording requires selecting and enabling a microphone. Exclusive/protected streams, unsupported devices, and endpoint changes may produce silence or interruption. Per-app audio capture/exclusion is not implemented. A recorded AAC stream does not prove that the intended sound was audible.

## What stays on your PC

- Local rolling video/audio segments, exported MP4s, clip labels and technical metadata, thumbnails and sampled preview frames, game labels, local artwork overrides and cache files.
- Your recorder preferences, local paths and chosen device configuration. Game recognition uses foreground executable identity and selected local launcher/package metadata, not process memory injection. An optional local mapping file may contain executable paths, but recognition does not publish those paths.
- Local diagnostics and upload queue information. Log and profile files may still contain operational details or paths; inspect them before sharing. Local recordings are not automatically deleted merely because they are old. Use app controls or Windows file management deliberately when removing exports.

Settings normally live in the current Windows user's AppData profile (`RimfallClip` compatibility folder). Portable development profiles may use an explicit local override. Authorization and dashboard IPC use private OS-known per-user storage. The normal public package does not include personal profiles, recordings, saved Google tokens, cached artwork, or logs. Other people with access to your Windows session or local recording folder may be able to access local files. Recordings are not encrypted by default; use your operating system's appropriate storage/access protections if sensitive.

## Network requests and optional services

**Media engine setup.** On a clean PC RustyClip offers a one-time, explicitly confirmed download of a pinned FFmpeg vendor archive directly from the trusted upstream provider. It verifies the configured checksum before using the tools. The provider may see your IP address and normal connection/request details. This is not a RustyClip telemetry upload. After successful setup, local recording does not require the internet.

**Game artwork.** Known numeric Steam game IDs can request artwork from Valve's public CDN and cache the validated image locally. The service may see your IP address and requested game artwork ID. Missing artwork uses a neutral fallback. User-chosen local artwork is not uploaded by artwork recognition. Automatic recognition does not transmit a player's Roblox account, foreground executable path, screenshots, or recording contents.

**Update check.** Only when you select **Check for updates**, RustyClip contacts the public GitHub release API. GitHub may receive your IP address, requested release endpoint and RustyClip version in the User-Agent. RustyClip checks stable version metadata, does not send recordings or account tokens, and does not download or install application updates automatically. Opening a release page is a separate explicit browser action. See [GitHub's privacy statement](https://docs.github.com/en/site-policy/privacy-policies/github-general-privacy-statement).

**Google Drive, optional/private-test implementation.** Current public release packages do not contain a verified publisher OAuth client. Developer/private test builds can use Google's official system-browser OAuth flow and the narrow `drive.file` permission. If you connect a compatible test account and choose a permitted destination, RustyClip can upload only clips you explicitly queue or enable for automatic synchronization. Tokens and queued authorization details use Windows DPAPI protection in the current user's profile. RustyClip does not create, widen or remove Drive sharing permissions. Parent-folder permissions may grant other people access to uploaded files; the application checks that a destination is not publicly shared and can be verified before sending, but cannot guarantee its permissions will never change. Local originals are preserved on failed uploads. Disconnecting or switching accounts prevents previous jobs silently moving to another account. Google handles account sign-in, storage and consent according to its own terms. See [Drive privacy](docs/drive-privacy.md) and [Google Privacy Policy](https://policies.google.com/privacy). Public production Google verification remains outstanding.

## Control and removal

Pause or quit at any time. Remove local exports and caches you no longer want using the app and your Windows file manager; preserve any recordings you want to keep. Removing a local file does not automatically delete any previously uploaded Drive file, and deleting cloud files or changing sharing is an explicit action in Google Drive. Review Google account access if you used a developer connection. Uninstalling/removing the executable does not necessarily remove data in the Windows profile.

## Publication, defects and contact

RustyClip does not require a separate user account or collect analytics/crash telemetry by default. An executable, website or operating system may perform its own network operations outside RustyClip. No claim is made that every host/device/network configuration behaves identically or that software eliminates all privacy risks. Please see [SECURITY.md](SECURITY.md) for responsible reports and [the public project](https://github.com/ChoiceLoopLabs/RustyClip). Do not include private recordings, access tokens, personal device identifiers, or a full unreviewed log in a public issue.
