# Game detection and artwork audit (MVP)

Scope: game_detection.rs and game_artwork.rs, starting with the 0.10.1 source snapshot. No recordings, profiles, credentials, or Roblox logs were accessed.

## Existing functionality

- Foreground HWND/PID only, read-only Windows process image/package query; no injection, process list scan, private window titles, or log scraping.
- Curated retail executable IDs for Roblox, Riot, Blizzard/Battle.net, EA, Ubisoft, and standalone titles. Launcher/helpers/browsers are excluded.
- Exact local Steam/Epic manifest identification and Microsoft Store/GDK package and manifest matching. Conflicting manifests are not guessed.
- User-supplied local mappings for games not covered by curated or installed metadata; only explicit, sanitized clip IDs and titles are retained.
- Two observations confirm a game; an eight-second grace period survives a short Alt+Tab. Longer foreground absence is deliberately classified Desktop, to avoid labeling private desktop activity as a game.
- Native executable/game icon, asynchronous official Steam artwork lookup by numeric app ID, bounded PNG/JPEG validation, cached artwork, local manual artwork selection and neutral fallback.

## Changes

- Reuse the current foreground and confirmed game's opened Windows process identity, instead of allocating/querying the 32K-word image path on every steady-state foreground poll.
- Use owned process handles and nonblocking termination checks. The synchronization privilege is requested alongside limited query only; if denied, fall back to the original limited-query access. Clear a confirmed exited game immediately rather than waiting the entire desktop grace period.
- Validate each artwork directory component against Windows reparse points, and reject reparse-point files. Apply to manual selection/marker, legacy overrides, and Steam read/write cache. Check directory type again after creation.
- Add native self-process liveness and state-reset tests, plus confinement creation/type regression test.
- Add a local manual game registration/removal backend for the native executable picker and title field. It checks a bounded PE header without loading or running the file, rejects nonlocal/redirected paths and launcher names, uses stable UUID identity for exact-path updates, preserves unrelated mappings and edits the mapping file atomically. The returned GameInfo contains only the explicit title and custom ID. Mapping file contents stay local, and same-process cache invalidation takes effect at the next foreground poll.
- Add registration/replacement/removal, malformed mapping preservation, privacy return-value, invalid path and malformed executable regression tests. UI integration is owned by the UI specialist.

## Remaining scope and verification

- The detector uses a throttled foreground observation (not a global foreground-event hook). No continuous process enumeration is required. The sample interval and debounce remain unchanged.
- Roblox experience identification is deliberately conservative: no reliable public/installed experience identity is extracted from the client. Show Roblox (with executable/icon or local override) instead of reading private logs, authentication links, access codes, process command lines, or guessing experience names from ambiguous windows.
- Unknown launcher/standalone titles require explicit manual mapping. A custom label applies to the selected executable's sessions, not an individual Roblox experience. Artwork is downloaded only for numeric Steam app IDs; other titles use an executable icon, user-selected local art or neutral fallback. No external API key or unverified provider is used.
- Confinement checks reduce ordinary junction/symlink redirection risk; they do not promise safety against a malicious same-user process racing filesystem mutations.
- No network, live Roblox, other-game runtime, actual exit/Alt+Tab UX, or performance benchmark was executed by this specialist until coordinated integration QA approves. New unit tests should be run with the integrated Windows build.


## Technical references

- Windows process access: https://learn.microsoft.com/en-us/windows/win32/ProcThread/process-security-and-access-rights
- Windows process lifetime: https://learn.microsoft.com/en-us/windows/win32/procthread/terminating-a-process
- Windows PE header recognition: https://learn.microsoft.com/en-us/windows/win32/debug/pe-format
