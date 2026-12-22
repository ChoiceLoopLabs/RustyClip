"""Package an explicitly selected, tested binary; never touch installed app or user profiles."""
import argparse, hashlib, os, shutil, subprocess, tomllib, zipfile
from pathlib import Path

root = Path(__file__).resolve().parent
parser = argparse.ArgumentParser()
parser.add_argument("--exe", type=Path, required=True)
parser.add_argument("--tools", type=Path, required=True)
parser.add_argument("--output", type=Path, required=True)
args = parser.parse_args()
exe = args.exe.resolve(strict=True)
tools = args.tools.resolve(strict=True)
output = args.output.resolve()
if output.exists():
    raise SystemExit("Output already exists; choose an empty new path.")
version = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8-sig"))["package"]["version"]
required = [tools / name for name in ("ffmpeg.exe", "ffprobe.exe", "ffplay.exe")]
for item in required:
    if not item.is_file():
        raise SystemExit(f"Missing runtime: {item.name}")
package = output / f"RustyClip {version}"
for folder in ("App", "Tools", "Data", "Source"):
    (package / folder).mkdir(parents=True, exist_ok=True)
shutil.copy2(exe, package / "App" / "RustyClip.exe")
shutil.copy2(root / "assets" / "rimfall_clip.ico", package / "App" / "RustyClip.ico")
for name in ("README.md", "DESIGN.md", "PRODUCT.md", "Cargo.toml", "Cargo.lock", "config.example.toml", "build.rs", "package_verified_release.py", "package_public_release.py", "LICENSE", "THIRD_PARTY.md", "SECURITY.md", "CONTRIBUTING.md", "OAUTH.md", "PRIVACY.md", "CHANGELOG.md", ".gitignore"):
    shutil.copy2(root / name, package / "Source" / name)
for name in ("src", "assets", "docs", ".github"):
    shutil.copytree(root / name, package / "Source" / name)
for item in required:
    shutil.copy2(item, package / "Tools" / item.name)
# Preserve dependency license notices already available in Cargo cache.
lock = tomllib.loads((root / "Cargo.lock").read_text(encoding="utf-8-sig"))
cache = Path(os.environ.get("CARGO_HOME", str(Path.home() / ".cargo"))) / "registry" / "src"
indexes = list(cache.glob("*"))
for dep in lock.get("package", []):
    if not dep.get("source", "").startswith("registry+"):
        continue
    name = dep["name"] + "-" + dep["version"]
    if Path(name).name != name or ":" in name or "\\" in name:
        continue
    for index in indexes:
        package_dir = index / name
        if package_dir.is_dir():
            for notice in package_dir.iterdir():
                if notice.is_file() and notice.name.lower().startswith(("license", "licence", "copying", "notice", "copyright", "unlicense")):
                    dest = package / "Third-party notices" / name / notice.name
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copy2(notice, dest)
            break
license_text = subprocess.run([str(tools / "ffmpeg.exe"), "-L"], capture_output=True, text=True, errors="replace", timeout=15, check=True)
(package / "Tools" / "FFmpeg-license.txt").write_text(license_text.stdout + license_text.stderr, encoding="utf-8")
shutil.copy2(root / "config.example.toml", package / "Data" / "config.toml")
# Don't auto-start a screen recorder on an unfamiliar machine from removable media.
config = package / "Data" / "config.toml"
cfg = config.read_text(encoding="utf-8-sig").replace("start_buffer_on_launch = true", "start_buffer_on_launch = false")
config.write_text(cfg, encoding="utf-8")
(package / "Launch RustyClip.cmd").write_text('@echo off\nsetlocal\nset "RIMFALL_CLIP_HOME=%~dp0Data"\nset "PATH=%~dp0Tools;%PATH%"\ncd /d "%~dp0App"\nstart "" "RustyClip.exe"\n', encoding="ascii")
(package / "START HERE.txt").write_text(
    "Copy the complete folder to a local SSD, then double-click Launch RustyClip.cmd.\n"
    "This starts a private local profile, initially paused. Enable capture in the app when ready.\n"
    "The bundled Windows FFmpeg, FFprobe, and FFplay are copied from your trusted local build for private use. Do not redistribute this private package without checking the exact FFmpeg license obligations.\n"
    "The current candidate has no registered publisher client; developer testing requires your own dedicated Desktop OAuth JSON and consent. RustyClip never changes sharing permissions; copied links obey existing access. Share explicitly in Google Drive. No user tokens or recordings ship.\n"
    "Never unplug a removable drive while the app is running from it.\n",
    encoding="utf-8")
manifest = []
for item in sorted(package.rglob("*")):
    if item.is_file():
        manifest.append(f"{hashlib.file_digest(item.open('rb'), 'sha256').hexdigest()}  {item.relative_to(package).as_posix()}")
(package / "SHA256.txt").write_text("\n".join(manifest) + "\n", encoding="utf-8")
archive = output / f"RustyClip {version} Portable.zip"
with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED, compresslevel=5, strict_timestamps=False) as z:
    for item in sorted(package.rglob("*")):
        if item.is_file():
            z.write(item, item.relative_to(output).as_posix())
with zipfile.ZipFile(archive) as z:
    if z.testzip() is not None:
        raise SystemExit("ZIP integrity check failed")
print("PACKAGE", package)
print("ZIP", archive)
print("Files", len(manifest))
