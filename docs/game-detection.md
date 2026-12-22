# Game recognition (Windows)

RustyClip reads only the foreground process identity. It asks Windows for the executable path and, when available, the package family name using the read-only, limited-query process handle. It does not inject DLLs, inspect process memory, intercept game traffic, elevate privileges, enumerate all running processes, or record window titles. Recognition checks are throttled to once per second; a game must be observed twice, and short Alt+Tab interruptions retain the current title for eight seconds. Only the resolved game ID/title/art key are stored with clips, not executable paths or package publisher details. Unknown applications remain Desktop rather than being guessed from their titles.

## Recognition sources

- **EA, Ubisoft, Riot, Battle.net, Roblox, standalone, and other launchers:** a conservative built-in table of distinctive gameplay executable names. This includes EA Sports FC 24–26, Battlefield 1/V/2042, The Sims 4, Need for Speed Heat/Unbound, Rainbow Six Siege, several Assassin's Creed titles, Far Cry 5/6, The Division 2, Diablo III/IV, World of Warcraft/Classic, StarCraft II, Hearthstone, Forza Horizon 4/5, Halo Infinite, Sea of Thieves, and additional standalone games. Actual executable names can vary by version and storefront. No publisher-folder name or launcher by itself is considered proof of gameplay; arbitrary games with generic executable names are not automatically recognized. A user mapping is the fallback.
- **Steam:** a matching local appmanifest associated with the foreground executable's exact Steam library installation folder. Steam utilities/launchers are excluded, but a game that ships an unusually named utility in its install folder may still be ambiguous. No network lookup is required for classification.
- **Epic:** the existing local `.item` manifest format is used only if it identifies a complete game and its exact `InstallLocation` plus `LaunchExecutable` matches the foreground executable. This is a conservative best-effort schema, not a public Epic API. Missing metadata, launcher-stub mismatch, or unrecognized schema means no automatic Epic classification.
- **Xbox app/Microsoft Store:** the documented Win32 package-family query identifies known packages (currently legacy Minecraft UWP on its gameplay executable) and user-defined package mappings. A package identity alone does **not** make an unknown app a game. The detector also recognizes eligible local GDK `MicrosoftGame.config` manifests. It checks at most six ancestor directories of the foreground executable for that fixed file, reads at most 128 KiB from ordinary non-reparse local files, and matches an exact relative `ExecutableList/Executable Name` of a PC retail (not `IsDevOnly`) binary. Unqualified UTF-8 XML using GDK config versions 0/1 is supported. A valid package `Identity Name` and literal shell title are required; executable-level literal `OverrideDisplayName` is accepted. `ms-resource:` strings, other encodings, ambiguous duplicate entries, malformed XML, DTDs, developer/console-only executables, network or traversal paths, and inaccessible package files are not resolved. Manifest identity supplies a version-independent `gdk:` ID, not signed proof of ownership. Publisher/game config files are never executed. RustyClip does not enumerate installed Windows apps or take ownership of WindowsApps. Legacy UWP apps whose foreground window is owned by ApplicationFrameHost rather than the game may not be recognized automatically.

Sources: [Microsoft GetPackageFamilyName API](https://learn.microsoft.com/en-us/windows/win32/api/appmodel/nf-appmodel-getpackagefamilyname), [MicrosoftGame.config schema](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/microsoftgameconfig/microsoftgameconfig-schema), [GDK Executable element](https://learn.microsoft.com/en-us/gaming/gdk/docs/reference/system/microsoftgameconfig/elements/microsoftgameconfig-element-executable), [Minecraft UWP/GDK migration](https://learn.microsoft.com/en-us/minecraft/creator/documents/gdkpcprojectfolder).

## Optional local game mappings

For unrecognized games, create a **local-only** `game-mappings.json` file in `%LOCALAPPDATA%\RimfallClip` (or the absolute directory set in `RIMFALL_CLIP_HOME` for portable/isolated profiles). This file does not exist by default, is never generated automatically, and should not be shared because it can contain your installation paths. It is reloaded at most once per minute; normal launcher/browser exclusions still take priority. JSON example:

```json
{
  "games": [
    {
      "path": "D:\\Games\\Example\\Game.exe",
      "id": "example-game",
      "title": "Example Game"
    },
    {
      "package_family": "Publisher.Example_8wekyb3d8bbwe",
      "id": "example-store-game",
      "title": "Example Store Game"
    }
  ]
}
```

Each record must contain exactly one of `path` (an exact absolute local `.exe` path, case-insensitive, not a glob or basename) or `package_family` (the exact version-independent package family name reported by Windows). The latter is an explicit opt-in assertion that the package is a game, not a general installed-app lookup; only use it for an actual game package. Each `id` must be a non-empty lowercase ASCII slug (letters, digits, hyphens, underscores; up to 64 characters), and each title is a nonempty literal of at most 96 characters, with no slashes, control/bidi marks, or resource URI. Use the same ID/title for multiple known executable paths of the same game. Valid custom labels override inferred labels. Distinct conflicting labels for the same path or family do not select an arbitrary winner; non-custom recognition is still available. Unknown JSON fields or malformed JSON cause the custom file to be ignored. Oversized files (>128 KiB), more than 256 entries, and reparse/network files are ignored. Individual invalid records do not broaden matching. No executable is launched by this file.

Custom clip IDs are `custom:<id>`; they can use an optional local artwork override with file name `game-custom+<id>.jpg` or `.png` under `game_artwork/overrides/`. GDK IDs are `gdk:<lowercase package name with dots converted to underscores>` and likewise support local overrides. No custom path, publisher DN, or package family string is copied into clip metadata or uploaded as telemetry by recognition. The label/title selected by the user may be used for game organization in their own Drive if enabled.

## Local executable icons

A recognized foreground game's exact local executable can supply its embedded icon. RustyClip uses Windows `ExtractIconExW` to extract one icon resource and `DrawIconEx` to render it to an in-memory 48×48 PNG; there is no shell association/generic-icon fallback or game execution. The source must be a regular local executable on a fixed or removable local drive, with no detected reparse directory/file. The generated PNG is kept under the profile's `game_artwork/icons` folder, using only the sanitized game identifier (`game-<id>` with `:` encoded as `+`). Icons are never uploaded automatically or represented as a network-verified official asset. The cache uses the first successfully extracted icon per game ID; delete that specific generated PNG if a game update changes its icon, then restart RustyClip or allow the five-minute recheck. Invalid/unreadable caches and missing/unsupported resources use the neutral UI fallback; failures are negatively cached. This optional extraction remains on the background detection worker, not the recorder or UI rendering thread. During short Alt+Tab grace periods the previous game's icon remains; unrelated foreground applications cannot overwrite it.

Sources: [Windows icon extraction](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-extracticonexw), [icon rendering](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-drawiconex), [GDI bitmap memory](https://learn.microsoft.com/en-us/windows/win32/api/wingdi/nf-wingdi-createdibsection).

## Verification limits

The included fixtures test exact path comparisons, package-family validation, conservative executable mapping, invalid/ambiguous custom records, GDK manifest validation and fixed-file ancestor lookup. They do not prove every retail game's launcher path or package format. Actual game detection and anti-cheat compatibility still need runtime testing with installed titles and hardware.
