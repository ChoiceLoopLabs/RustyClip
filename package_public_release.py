"""Create the unconfigured, privacy-audited public Windows candidate (no publication).

The native app provisions FFmpeg after explicit first-run consent; these binaries
are NOT redistributed. All dependency notices come from the selected locked
Windows dependency graph, verified crate archives and pinned upstream notices.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import tarfile
import tomllib
import zipfile

from audit_release import (
    DOCS, ROOT_DOCS, audit_archive, audit_bytes, digest_file, identity_terms,
    notice_name, report, safe_relative,
)

TARGET = "x86_64-pc-windows-msvc"
MAX_NOTICE = 2 * 1024 * 1024
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"


def selected_dependencies(metadata: dict, lock: dict, root: Path) -> list[tuple[dict, str]]:
    """Walk only selected normal/build dependency edges, not unused lock platforms."""
    packages = {p["id"]: p for p in metadata["packages"]}
    resolved = metadata["resolve"]
    root_id = resolved["root"]
    if root_id not in packages or Path(packages[root_id]["manifest_path"]).resolve() != (root / "Cargo.toml").resolve():
        raise ValueError("Cargo metadata root does not match package source.")
    nodes = {n["id"]: n for n in resolved["nodes"]}
    locked = {(p["name"], p["version"], p.get("source")): p.get("checksum") for p in lock["package"]}
    stack=[root_id]; seen=set(); selected=[]
    while stack:
        id=stack.pop()
        if id in seen: continue
        seen.add(id)
        node=nodes[id]
        for dep in node["deps"]:
            if any(k.get("kind") in (None,"build") for k in dep["dep_kinds"]):
                stack.append(dep["pkg"])
        if id==root_id: continue
        p=packages[id]
        name=f"{p['name']}-{p['version']}"
        source=p.get("source")
        expected=locked.get((p["name"],p["version"],source))
        if source != REGISTRY or not re.fullmatch(r"[0-9a-f]{64}",expected or "") or not re.fullmatch(r"[A-Za-z0-9_-]+-\d[A-Za-z0-9_.+-]*",name):
            raise ValueError("Selected dependency is not a checksummed crates.io package.")
        selected.append((p,expected))
    names=[(p['name'],p['version']) for p,_ in selected]
    if len(set(names)) != len(names):
        raise ValueError("Duplicate selected dependency names/versions.")
    return sorted(selected,key=lambda p:(p[0]["name"],p[0]["version"]))


def load_metadata(root: Path, override: Path|None) -> dict:
    if override is not None:
        # For offline audited builds, accept output of the exact documented command.
        return json.loads(override.read_text(encoding="utf-8-sig"))
    result=subprocess.run(["cargo","metadata","--locked","--offline","--format-version","1","--filter-platform",TARGET],cwd=root,stdout=subprocess.PIPE,stderr=subprocess.PIPE,check=False,timeout=120)
    if result.returncode:
        # Cargo errors may include a developer's absolute profile path.
        raise ValueError("Cannot enumerate the locked Windows graph offline. Fetch locked target dependencies first.")
    return json.loads(result.stdout)


def source_notice_archive(cargo_home: Path, name: str, expected: str) -> Path:
    candidates=sorted((cargo_home/"registry"/"cache").glob("*/"+name+".crate"))
    for path in candidates:
        if path.is_file() and not path.is_symlink() and digest_file(path)==expected:
            return path
    raise ValueError("Missing or mismatched checksummed crate archive.")


def checked_text(raw: bytes) -> bytes:
    if not raw or len(raw)>MAX_NOTICE or b"\x00" in raw:
        raise ValueError("Dependency notice was empty, oversized, or binary.")
    raw.decode("utf-8-sig")
    return raw


def crate_notices(crate: Path, name: str, explicit: str|None) -> dict[str,bytes]:
    """Read exact lock-verified tar members; never extract the untrusted archive."""
    found={}
    if explicit and not safe_relative(explicit):
        raise ValueError("Cargo manifest license-file path is unsafe.")
    with tarfile.open(crate,"r:gz") as tar:
        for m in tar:
            if not m.name.startswith(name+"/"): continue
            rel=m.name[len(name)+1:]
            is_explicit=explicit is not None and rel==explicit
            if not (is_explicit or notice_name(rel)) or m.isdir(): continue
            if not safe_relative(rel) or not m.isfile() or not 1<=m.size<=MAX_NOTICE or rel in found:
                raise ValueError("Unsafe or duplicated crate notice member.")
            # Some metadata licenses are embedded in a source/nonstandard filename.
            # Use a fixed text label so only allowlisted notice files enter archives.
            out=rel if notice_name(rel) else "LICENSE-FILE.txt"
            if out in found: raise ValueError("Conflicting crate notices.")
            f=tar.extractfile(m)
            if f is None: raise ValueError("Cannot read selected crate notice.")
            raw=f.read(MAX_NOTICE+1)
            if len(raw)!=m.size: raise ValueError("Incomplete crate notice.")
            found[out]=checked_text(raw)
    return found


def upstream_notices(root: Path, name: str) -> tuple[dict[str,bytes],list[dict]]:
    base=root/"docs"/"release-notices"
    index=json.loads((base/"index.json").read_text(encoding="utf-8"))
    entry=index.get(name)
    if entry is None: return {},[]
    commit=entry["commit"]
    if not re.fullmatch(r"[0-9a-f]{40}",commit): raise ValueError("Unpinned upstream notice commit.")
    files={}; provenance=[]
    for item in entry["files"]:
        rel=item["file"]
        url=item["url"]
        digest=item["sha256"]
        if not safe_relative(rel) or not notice_name(rel) or not re.fullmatch(r"[0-9a-f]{64}",digest) or not url.startswith("https://raw.githubusercontent.com/") or f"/{commit}/" not in url:
            raise ValueError("Invalid upstream notice provenance.")
        path=base.joinpath(*PurePosixPath(rel).parts)
        if not path.is_file() or path.is_symlink() or digest_file(path)!=digest: raise ValueError("Pinned upstream notice checksum mismatch.")
        dest="upstream/"+path.name
        if dest in files: raise ValueError("Duplicate upstream notice name.")
        files[dest]=checked_text(path.read_bytes()); provenance.append({"path":dest,"sha256":digest,"upstream_url":url,"commit":commit})
    return files,provenance


def collect_notices(root: Path, metadata: dict, destination: Path, cargo_home: Path) -> set[str]:
    lock=tomllib.loads((root/"Cargo.lock").read_text(encoding="utf-8-sig"))
    selected=selected_dependencies(metadata,lock,root)
    rows=[]; provenance=[]; paths=set(); gaps=[]
    for p,checksum in selected:
        name=f"{p['name']}-{p['version']}"
        license_expression=p.get("license") or ""
        if not license_expression and not p.get("license_file"):
            gaps.append(name); continue
        try:
            crate=source_notice_archive(cargo_home,name,checksum)
            explicit=p.get("license_file")
            if explicit:
                # Cargo metadata may give absolute path or crate-relative string.
                explicit_path=Path(explicit)
                if explicit_path.is_absolute():
                    explicit=explicit_path.relative_to(Path(p["manifest_path"]).parent).as_posix()
                else:
                    explicit=PurePosixPath(explicit.replace("\\","/")).as_posix()
            files=crate_notices(crate,name,explicit)
            upstream,upstream_info=upstream_notices(root,name)
            if set(files)&set(upstream): raise ValueError("Conflicting notice destinations.")
            files.update(upstream)
            if not files: raise ValueError("No exact license/copyright notice found.")
            if p["name"]=="epaint_default_fonts":
                required={"fonts/OFL.txt","fonts/UFL.txt","fonts/Hack-Regular.txt","fonts/emoji-icon-font-mit-license.txt","upstream/LICENSE-APACHE","upstream/LICENSE-MIT"}
                if not required.issubset(files): raise ValueError("Missing font or code license notices.")
        except (ValueError,OSError,tarfile.TarError,UnicodeError,KeyError):
            gaps.append(name); continue
        for rel,data in sorted(files.items()):
            path=destination/name/PurePosixPath(rel)
            path.parent.mkdir(parents=True,exist_ok=True)
            path.write_bytes(data)
            paths.add("Third-party notices/"+name+"/"+rel)
        rows.append(f"{name}\t{license_expression or 'see LICENSE-FILE.txt'}\t{', '.join(sorted(files))}")
        provenance.append({"dependency":name,"registry":p["source"],"crate_sha256":checksum,"license_expression":license_expression,"files":[{"path":rel,"sha256":hashlib.sha256(data).hexdigest()} for rel,data in sorted(files.items())],"upstream":upstream_info})
    if gaps:
        # Crate identifiers are public, selected checksummed dependency identifiers;
        # never print local paths, private environment terms, or parser exceptions.
        print("Notice completeness gate failed for public dependency packages: "+", ".join(gaps))
        raise ValueError("Incomplete dependency notices; public package blocked.")
    destination.mkdir(parents=True,exist_ok=True)
    (destination/"inventory.tsv").write_text("Dependency\tLicense expression\tVerified notice files\n"+"\n".join(rows)+"\n",encoding="utf-8")
    (destination/"PROVENANCE.json").write_text(json.dumps({"target":TARGET,"scope":"normal and build dependency edges from locked, target-filtered Cargo metadata","dependencies":provenance},sort_keys=True,indent=2)+"\n",encoding="utf-8")
    paths.update({"Third-party notices/inventory.tsv","Third-party notices/PROVENANCE.json"})
    print(f"Verified complete notice files for {len(rows)} selected locked dependencies ({len(paths)-2} files).")
    return paths


def main() -> None:
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe",required=True,type=Path)
    parser.add_argument("--output",required=True,type=Path)
    parser.add_argument("--metadata",type=Path,help="Optional saved output of cargo metadata --locked --format-version 1 --filter-platform x86_64-pc-windows-msvc")
    args=parser.parse_args()
    root=Path(__file__).resolve().parent
    try:
        exe=args.exe.resolve(strict=True); out=args.output.resolve()
        if out.exists(): raise ValueError("Choose a new output directory.")
        if exe.suffix.lower()!=".exe" or not exe.is_file() or exe.is_symlink(): raise ValueError("Select the tested Windows executable.")
        terms=identity_terms()
        findings=audit_bytes("RustyClip.exe",exe.read_bytes(),terms)
        if findings: report(findings,1)  # fail before creating output
        version=tomllib.loads((root/"Cargo.toml").read_text(encoding="utf-8-sig"))["package"]["version"]
        if not re.fullmatch(r"\d+\.\d+\.\d+",version): raise ValueError("Unsupported public release version format.")
        meta=load_metadata(root,args.metadata)
        package=out/f"RustyClip-{version}-win64"
        package.mkdir(parents=True)
        expected=set()
        def add(source: Path,name: str) -> None:
            if not safe_relative(name) or not source.is_file() or source.is_symlink(): raise ValueError("Unexpected source package entry.")
            dest=package/PurePosixPath(name)
            dest.parent.mkdir(parents=True,exist_ok=True)
            dest.write_bytes(source.read_bytes()); expected.add(name)
        add(exe,"RustyClip.exe"); add(root/"assets"/"rimfall_clip.ico","RustyClip.ico")
        for name in sorted(ROOT_DOCS|DOCS|{"Setup-VoicePack.ps1"}): add(root/PurePosixPath(name),name)
        expected.update(collect_notices(root,meta,package/"Third-party notices",Path(os.environ.get("CARGO_HOME",str(Path.home()/".cargo")))))
        (package/"START HERE.txt").write_text(
            "Extract all files to a local SSD, then double-click RustyClip.exe. No installation or PATH changes are required.\n"
            "On a clean PC RustyClip offers a one-time, explicitly confirmed download of compatible FFmpeg tools from their upstream provider. Internet is required for this first setup; no separate manual FFmpeg install should be needed. After verified setup, local recording needs no account or internet.\n"
            "Before enabling capture, review the recording settings. Google Drive is optional and disabled by default; this candidate has no production Google sign-in configured. No user OAuth grants or recordings are included. Your account data and recordings stay in your Windows profile, not in this extracted distribution.\n"
            "Optional voice clipping is disabled by default. Run Setup-VoicePack.ps1 explicitly beside RustyClip.exe to acquire and verify upstream voice components, then enable and test voice clipping in Settings. No VoicePack binaries are included.\n"
            "Retain bundled third-party notices. Verify the SHA256 checksum against the independently published checksum. An unsigned executable may trigger Windows SmartScreen; do not disable security protections or bypass a warning just to run it.\n",encoding="utf-8")
        expected.add("START HERE.txt")
        manifest=[f"{digest_file(package/PurePosixPath(name))}  {name}" for name in sorted(expected)]
        (package/"SHA256.txt").write_text("\n".join(manifest)+"\n",encoding="utf-8")
        expected.add("SHA256.txt")
        actual={p.relative_to(package).as_posix() for p in package.rglob("*") if p.is_file()}
        if actual!=expected: raise ValueError("Package contains unexpected files.")
        # Deterministic entry metadata; does not encode original filesystem path,
        # user ACLs, NTFS timestamps or owner information.
        pending=out/(package.name+"-Portable.pending.zip")
        with zipfile.ZipFile(pending,"w",compression=zipfile.ZIP_DEFLATED,compresslevel=5) as archive:
            for name in sorted(expected):
                entry=zipfile.ZipInfo(package.name+"/"+name,(2020,1,1,0,0,0))
                entry.compress_type=zipfile.ZIP_DEFLATED; entry.external_attr=0o100644<<16; entry.create_system=3
                archive.writestr(entry,(package/PurePosixPath(name)).read_bytes(),compress_type=zipfile.ZIP_DEFLATED,compresslevel=5)
        findings,count=audit_archive(pending,"public",terms,expected,verify_external=False)
        if findings: report(findings,count)
        archive=out/(package.name+"-Portable.zip")
        pending.rename(archive)
        archive.with_suffix(archive.suffix+".sha256").write_text(f"{digest_file(archive)}  {archive.name}\n",encoding="ascii")
        findings,count=audit_archive(archive,"public",terms,expected,verify_external=True)
        report(findings,count)
        print(f"Candidate archived: {archive.name}; {len(manifest)} verified content files.")
    except (OSError,ValueError,KeyError,subprocess.SubprocessError,zipfile.BadZipFile) as error:
        # Fail closed without exposing machine paths or raw Cargo/provider results.
        raise SystemExit("Public packaging blocked. Resolve privacy, locked dependency notices, or package integrity before retrying in a new output directory.") from None


if __name__ == "__main__":
    main()
