# Public release preparation and privacy gate

The public candidate is a ZIP containing the native `RustyClip.exe`, its icon, public docs, the exact allowlisted optional Setup-VoicePack.ps1 source helper, verified third-party notice files, and checksums. Extract it and launch `RustyClip.exe` directly. It uses the current user's Windows profile. It does not carry a private portable `Data` directory, batch launcher, PATH modification, bundled FFmpeg executables, recordings, OAuth grants, debug symbols, or a developer's settings. First-run media dependency setup is native, explicit, and downloads the trusted pinned upstream archive once when requested; an internet connection is needed for that initial setup. Afterwards local recording requires no account or internet. The app is unconfigured for production Google OAuth; do not make a public-authentication claim or package a personal OAuth credential.

## Build privacy-preserving executable

Build only the source intended for distribution. Keep the approved Rust/Cargo lockfile and target toolchain. On Windows, Rust panic/source-location strings can retain the user's absolute Cargo registry and workspace paths even when symbols are stripped. A ZIP content check alone does not remove them. Use a fresh release target and remap all relevant source path prefixes before compilation. In PowerShell, for example:

```powershell
$env:CARGO_TARGET_DIR = Join-Path (Get-Location) 'target-sanitized'
$pairs = @(
    @($env:USERPROFILE, '/redacted/home'),
    @((Get-Location).Path, '/rustyclip/source'),
    @($env:CARGO_TARGET_DIR, '/rustyclip/build')
)
if ($env:CARGO_HOME) { $pairs += ,@($env:CARGO_HOME, '/cargo') }
else { $pairs += ,@((Join-Path $env:USERPROFILE '.cargo'), '/cargo') }
if ($env:RUSTUP_HOME) { $pairs += ,@($env:RUSTUP_HOME, '/rustup') }
else { $pairs += ,@((Join-Path $env:USERPROFILE '.rustup'), '/rustup') }
$flags = [System.Collections.Generic.List[string]]::new()
foreach ($pair in $pairs) {
    $from = [string]$pair[0]; $to = [string]$pair[1]
    foreach ($variant in @($from, $from.Replace('\','/'), ('\\?\' + $from))) {
        $flags.Add('--remap-path-prefix'); $flags.Add("$variant=$to")
    }
}
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
cargo build --locked --release --target x86_64-pc-windows-msvc
```

Rust uses the last matching prefix, so broad paths are mapped first and specific ones last. Remapping is textual, not separator-aware. Paths emitted by external tools are not necessarily affected; the postbuild audit is mandatory. Release builds should use no debuginfo and strip symbols. Never ship `.pdb`, `rlib`, compiler logs, or build cache. If a linker embeds an absolute PDB reference despite these settings, use the appropriate MSVC `/PDBALTPATH:RustyClip.pdb` linker flag and retest. See [rustc path remapping](https://doc.rust-lang.org/rustc/remap-source-paths.html) and [Cargo environment flags](https://doc.rust-lang.org/cargo/reference/environment-variables.html).

Before packaging, optionally set `RUSTYCLIP_PRIVACY_TERMS_JSON` in the local build environment to a JSON array containing additional **distinctive** names, handles, personal email addresses, device names, previous project paths and other private identifiers that must not appear. Use private build-time environment input, not a file in the source tree, command line in public CI logs, or source-code constants. The audit automatically includes local Windows username, profile-leaf and computer-name terms when non-generic. It reports category counts, not matched strings or paths. It also checks private Windows/Unix home paths, embedded credentials/token patterns, absolute PE CodeView/PDB paths, and forbidden archive entries. Pattern scanning does not replace manual review of images/artwork, legal metadata, public support contact or GitHub account profile/signing identity. Release provenance must use the approved neutral project identity, and publisher signing (if added) can expose the certificate's subscriber identity. Do not circumvent Windows safety checks; unsigned packages may display SmartScreen warnings.

## Locked dependency notices

Run `cargo fetch --locked --target x86_64-pc-windows-msvc` if the exact crate archives are absent. The package script walks the selected **normal and build** dependencies of target-filtered Cargo metadata, not every unrelated platform in the lockfile. It requires each crates.io `.crate` archive's SHA-256 to match the committed Cargo.lock checksum. Notice texts are copied from those exact archives, including nested font license resources. The 18 crates whose published archives were missing root license text have an explicit pinned upstream commit license set in `docs/release-notices/index.json`, using only original license text, SHA-256, and public upstream URLs. Their files are copied only for selected dependency versions and verified by hash. Adding/updating a dependency with unavailable notices blocks packaging until its license materials and obligations are reviewed and sourced. The inventory and provenance file contain public crate/version/checksum/notice information, not build-machine paths. The selected-license check is a release gate, not a declaration of legal compliance; review atypical terms and retain all required copyright, license and font notices.

## Package and audit

After tests and safe local capture verification, run (using the actual tested executable path):

```powershell
python package_public_release.py --exe target-sanitized/x86_64-pc-windows-msvc/release/rimfall-clip.exe --output release-output
```

The script runs the target-filtered `cargo metadata --locked --offline --format-version 1 --filter-platform x86_64-pc-windows-msvc` command unless you pass previously captured output via `--metadata`. A passed metadata file must come from that exact command against the same locked source. Do not share that raw metadata file because it contains local absolute paths. The output directory must be unused. The archive is initially named `.pending.zip` and renamed only after the entry allowlist, contents, binary privacy checks, and internal checksums pass. An independent SHA-256 checksum file is then written and the final ZIP re-audited. A blocked candidate is not for distribution.

To audit a separate public or source ZIP, keep its adjacent `.sha256` file and run:

```powershell
python audit_release.py --archive RustyClip-0.9.0-win64-Portable.zip --kind public
python audit_release.py --archive RustyClip-0.9.0-Source.zip --kind source
```

Source archives must consist only of the reviewed source/assets/docs/workflow files and exact upstream text notice bundle; no source-control metadata, build cache, IDE files, personal settings, account grants, or logs. Validate the public ZIP against the actual candidate in a clean Windows profile and obtain owner approval before any publication. A zero-pattern result reduces accidental disclosure risk but cannot prove anonymity against account metadata or all possible identity clues.

## Optional voice component boundary

The only additional portable voice entry is Setup-VoicePack.ps1. The source helper verifies pinned upstream artifacts and installed files; it must never ship with the downloaded VoicePack, native DLLs, model data, archives or voice fixtures. Runtime provisioning is manual and opt-in. The existing app-only distribution remains unchanged in scope.

## FFmpeg distribution boundary

The native first-run helper fetches the published third-party archive directly with explicit confirmation and verifies the pinned SHA-256 before extraction; this release does not redistribute FFmpeg. For a future fully offline package, a separately verified exact GPL/LGPL build and its full corresponding source, enabled dependency source provenance, build configuration/scripts and relevant notices must be prepared and retained with equivalent source access. Avoid non-redistributable builds. Merely copying three EXE files, a license banner, or a generic upstream download link is not a sufficient corresponding-source plan. See [official FFmpeg download sources](https://ffmpeg.org/download.html), [FFmpeg licensing](https://ffmpeg.org/legal.html), and [GNU GPLv3 section 6(d)](https://www.gnu.org/licenses/gpl-3.0.html).
