# First-run media setup

RustyClip uses separate FFmpeg command-line executables for Windows replay capture,
encoding, clip validation, and thumbnails. They are **not included in the public
RustyClip archive**, because redistributing a prebuilt static GPLv3 FFmpeg bundle
requires reviewing its complete corresponding-source obligations.

A normal application launch resolves the default media tool names to the private
Windows Local AppData media cache. If this cache is missing or fails verification,
the application opens its own setup window. Select **Download and set up** to
obtain the original vendor ZIP (119,467,219 bytes, about 114 MiB) once. A network
connection is needed for this first setup, but not for subsequent local recordings.

- Direct vendor release: https://github.com/GyanD/codexffmpeg/releases/tag/9.1
- Vendor website: https://www.gyan.dev/ffmpeg/builds/
- FFmpeg project license information: https://ffmpeg.org/legal.html
- Exact ZIP SHA-256: b9bbbb3acece000cbeec994f856649354e52c773807841e78908374b24d658fd

The installer permits HTTPS only, restricts redirects to GitHub's release hosts,
enforces exact archive length and SHA-256 before extraction, and extracts only
the three exact tool members and the original LICENSE using the Windows system
archive extractor at its OS-known absolute path. It then verifies the size and
SHA-256 of every extracted file and atomically publishes the complete directory
inside a per-user private NTFS cache. It never uses an arbitrary PATH executable,
requires no administrator access, changes no system PATH/registry settings, and
does not start capture or request Google Drive credentials during setup.
The current cache's ACLs and content hashes are checked on each normal launch.

If the setup is cancelled or interrupted, the staged download is discarded.
A verified cache from an earlier successful setup is kept; a damaged pre-existing
cache is preserved under a new invalid-media folder if repair succeeds.
A changed vendor archive is rejected instead of silently installing new bytes.
Open RustyClip again to retry. Existing deliberate absolute FFmpeg executable
paths remain supported. Old local-only portable installations may reuse sibling
Tools executables only when they exactly match the pinned official build.

For maintainers: update the pinned version, the official archive hash/size,
every member hash/size, and corresponding notices together. Re-run the archived
vendor extraction and media security tests before shipping. The release archive
must never contain the downloaded vendor binaries or a private user profile.
