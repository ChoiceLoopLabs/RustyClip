"""Fail-closed, count-only audit of a RustyClip source or public Windows ZIP.

Private identity terms are supplied only in the build environment (JSON list),
never embedded in a source distribution or printed in diagnostics.
"""
from __future__ import annotations

import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat
import struct
import zipfile

ROOT_DOCS = frozenset({"README.md", "LICENSE", "THIRD_PARTY.md", "SECURITY.md", "CONTRIBUTING.md", "OAUTH.md", "PRIVACY.md", "CHANGELOG.md"})
DOCS = frozenset({"docs/index.html", "docs/privacy.html", "docs/style.css", "docs/game-detection.md", "docs/feature-limitations.md", "docs/drive-privacy.md", "docs/release-packaging.md", "docs/media-setup.md", "docs/game-detection-mvp.md", "docs/troubleshooting.md", "docs/detected-game-target.md"})
PUBLIC_FILES = ROOT_DOCS | DOCS | {"Setup-VoicePack.ps1", "RustyClip.exe", "RustyClip.ico", "START HERE.txt", "SHA256.txt", "Third-party notices/inventory.tsv", "Third-party notices/PROVENANCE.json"}
SOURCE_ROOT = ROOT_DOCS | {"Setup-VoicePack.ps1", "Cargo.toml", "Cargo.lock", "build.rs", "config.example.toml", "DESIGN.md", "PRODUCT.md", ".gitignore", ".gitattributes", "package_public_release.py", "package_verified_release.py", "audit_release.py", "test_release_audit.py", "test_release_packaging.py", "SHA256.txt"}
SOURCE_ASSETS = frozenset({"assets/build_icon.py", "assets/google_signin_light_pill_4x.png", "assets/icon-preview.png", "assets/rimfall_clip.ico", "assets/rimfall_clip.png", "assets/rimfall_clip.rc", "assets/rimfall_clip.res", "assets/tray.rgba"})
SOURCE_WORKFLOW = frozenset({".github/workflows/windows-release.yml"})
MAX_ENTRY = 64 * 1024 * 1024  # No large executables/media belonged in this public package.
MAX_TOTAL = 96 * 1024 * 1024
MAX_FILES = 4000
GENERIC_HOME = {"public", "yourname", "you", "username", "user", "example", "runner", "runneradmin", "default", "administrator"}
WINDOWS_HOME = re.compile(r"(?i)[a-z]:[\\/]+users[\\/]+([^\\/\x00\r\n\s\"<>]{2,64})[\\/]")
POSIX_HOME = re.compile(r"(?i)(?:^|[\x00\s\"(=])/(?:home|Users)/([^/\x00\r\n\s\"<>]{2,64})/")
SECRET_PATTERNS = {
    "google-desktop-client": re.compile(r"\d{6,}-[A-Za-z0-9_-]{10,}\.apps\.googleusercontent\.com"),
    "google-secret": re.compile(r"GOCSPX-[A-Za-z0-9_-]{15,}|ya29\.[A-Za-z0-9_-]{20,}|1//[A-Za-z0-9_-]{24,}|AIza[A-Za-z0-9_-]{32,40}"),
    "github-access-token": re.compile(r"gh[pousr]_[A-Za-z0-9]{28,}|github_pat_[A-Za-z0-9_]{40,}"),
    "aws-access-key": re.compile(r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b"),
    "private-key-pem": re.compile(r"-----BEGIN (?:RSA |EC |OPENSSH |ENCRYPTED )?PRIVATE KEY-----\s*[A-Za-z0-9+/=\r\n]{48,}"),
}


def identity_terms() -> list[str]:
    """Use local build owner/project terms without persisting or showing them."""
    try:
        extra = json.loads(os.environ.get("RUSTYCLIP_PRIVACY_TERMS_JSON", "[]"))
    except json.JSONDecodeError:
        raise ValueError("Invalid identity-term input (JSON list required).") from None
    if not isinstance(extra, list) or not all(isinstance(t, str) and 3 <= len(t.strip()) <= 200 for t in extra):
        raise ValueError("Invalid identity-term input (nonempty text terms required).")
    terms = [t.strip() for t in extra]
    for key in ("USERNAME", "USER", "COMPUTERNAME"):
        value = os.environ.get(key, "").strip()
        if len(value) >= 4 and value.lower() not in GENERIC_HOME and value.lower() != "system":
            terms.append(value)
    home = os.environ.get("USERPROFILE", "")
    if home:
        leaf = re.split(r"[\\/]", home.rstrip("\\/"))[-1]
        if len(leaf) >= 4 and leaf.lower() not in GENERIC_HOME:
            terms.append(leaf)
    return sorted(set(terms), key=str.casefold)


def safe_relative(name: str) -> bool:
    parts = name.split("/")
    if not name or len(name) > 400 or "\\" in name or name.startswith("/") or any(not p or p in {".", ".."} for p in parts):
        return False
    for p in parts:
        if p.endswith((".", " ")) or any(ord(c) < 32 or c in '<>:"|?*' for c in p):
            return False
        if p.split(".", 1)[0].upper() in {"CON", "PRN", "AUX", "NUL", *(f"COM{i}" for i in range(1,10)), *(f"LPT{i}" for i in range(1,10))}:
            return False
    return True


def notice_name(name: str) -> bool:
    base = PurePosixPath(name).name.lower()
    if base in {"hack-regular.txt", "ofl.txt", "ufl.txt", "emoji-icon-font-mit-license.txt"}:
        return True
    if not re.search(r"(^|[-_. ])(?:licen[cs]e|copying|notice|copyright|unlicense|ofl|ufl)(?:$|[-_. ])", base):
        return False
    return not base.endswith((".rs", ".exe", ".dll", ".ttf", ".zip", ".tar", ".gz", ".7z", ".png", ".pdb", ".key", ".ps1"))


def allowed_public(name: str) -> bool:
    if name in PUBLIC_FILES:
        return True
    p = PurePosixPath(name)
    return len(p.parts) >= 3 and p.parts[0] == "Third-party notices" and re.fullmatch(r"[A-Za-z0-9_-]+-\d[A-Za-z0-9_.+-]*", p.parts[1]) is not None and (notice_name(name) or p.parts[-1] == "LICENSE-FILE.txt")


def allowed_source(name: str) -> bool:
    if name in SOURCE_ROOT or name in SOURCE_ASSETS or name in SOURCE_WORKFLOW or name in DOCS:
        return True
    p = PurePosixPath(name)
    if p.parts[0] == "src" and len(p.parts) in (2, 3) and p.suffix == ".rs" and all(re.fullmatch(r"[A-Za-z0-9_-]+", part) for part in p.parts[1:-1]):
        return bool(re.fullmatch(r"[A-Za-z0-9_-]+\.rs", p.name))
    if name == "docs/release-notices/index.json":
        return True
    return len(p.parts) == 4 and p.parts[:2] == ("docs", "release-notices") and re.fullmatch(r"[a-z0-9_-]+-[0-9a-f]{8}",p.parts[2]) is not None and notice_name(name)


def scan_data(data: bytes, terms: list[str], binary: bool = False) -> Counter:
    result: Counter = Counter()
    # Windows PE resources and CodeView paths may be UTF-16LE at either alignment.
    texts = [data.decode("utf-8", "ignore")]
    if binary:
        texts.extend(data[k:].decode("utf-16le", "ignore") for k in (0,1))
    term_patterns = [re.compile(re.escape(t) if binary else r"(?<!\w)" + re.escape(t) + r"(?!\w)", re.I) for t in terms]
    for text in texts:
        result["private-home-path"] += sum(m.group(1).lower() not in GENERIC_HOME for p in (WINDOWS_HOME,POSIX_HOME) for m in p.finditer(text))
        result["personal-identity"] += sum(len(p.findall(text)) for p in term_patterns)
        for category, regex in SECRET_PATTERNS.items():
            result[category] += len(regex.findall(text))
    return +result


def pe_debug_counts(data: bytes, terms: list[str]) -> Counter:
    """Inspect PE debug directory; an absolute PDB location is not allowed."""
    result: Counter = Counter()
    try:
        if data[:2] != b"MZ": raise ValueError
        pe = struct.unpack_from("<I", data, 0x3c)[0]
        if data[pe:pe+4] != b"PE\0\0": raise ValueError
        machine,nsections,_,_,_,optsize,_ = struct.unpack_from("<HHIIIHH",data,pe+4)
        optional = pe+24
        if machine != 0x8664 or struct.unpack_from("<H",data,optional)[0] != 0x20b or not 1<=nsections<=96: raise ValueError
        directories = optional+112
        count = struct.unpack_from("<I",data,directories-4)[0]
        if count<=6: return result
        rva,size=struct.unpack_from("<II",data,directories+6*8)
        if not rva and not size: return result
        if size%28 or size>28*512: raise ValueError
        sections=[]
        for i in range(nsections):
            vs,va,rs,rp=struct.unpack_from("<IIII",data,optional+optsize+i*40+8)
            sections.append((va,max(vs,rs),rp,rs))
        off=next((rp+rva-va for va,s,rp,rs in sections if va<=rva<va+s and rva-va+size<=rs),None)
        if off is None or off+size>len(data): raise ValueError
        for i in range(size//28):
            _,_,_,_,typ,nbytes,_,ptr=struct.unpack_from("<IIHHIIII",data,off+i*28)
            if typ!=2: continue
            if ptr+nbytes>len(data) or nbytes<16: raise ValueError
            cv=data[ptr:ptr+nbytes]
            index=24 if cv.startswith(b"RSDS") else 16 if cv.startswith(b"NB10") else None
            if index is None or index>=len(cv): raise ValueError
            path=cv[index:].split(b"\0",1)[0]
            if re.match(rb"(?i)[a-z]:[\\/]|[\\/]{1,2}",path): result["absolute-pdb-path"]+=1
            result.update(scan_data(path,terms))
        return +result
    except (ValueError,struct.error,OverflowError):
        result["invalid-windows-executable"]+=1
        return result


def audit_bytes(name: str, data: bytes, terms: list[str]) -> Counter:
    binary = name.lower().endswith((".exe", ".dll", ".ico", ".png", ".res", ".rgba"))
    found = scan_data(data,terms,binary=binary)
    if name.lower().endswith(".exe"):
        found.update(pe_debug_counts(data, terms))
    return found


def digest_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def digest_file(path: Path) -> str:
    with path.open("rb") as file:
        return hashlib.file_digest(file,"sha256").hexdigest()


def audit_archive(path: Path, kind: str, terms: list[str], expected: set[str] | None = None, verify_external: bool = True) -> tuple[Counter,int]:
    """Audit archive structure, entry allowlist, contents and internal/external checksums."""
    failures: Counter = Counter()
    external=path.with_suffix(path.suffix+".sha256")
    if verify_external:
        if not external.is_file() or external.read_text(encoding="utf-8-sig").split()!=[digest_file(path),path.name]:
            failures["external-checksum"]+=1
    with zipfile.ZipFile(path) as archive:
        members=archive.infolist()
        if not members or len(members)>MAX_FILES or sum(m.file_size for m in members)>MAX_TOTAL:
            failures["archive-size-limit"]+=1
            return failures,len(members)
        common_root=None
        if kind=="public":
            roots={m.filename.split("/",1)[0] for m in members}
            if len(roots)!=1 or not re.fullmatch(r"RustyClip-[0-9]+\.[0-9]+\.[0-9]+-win64",next(iter(roots))):
                failures["archive-root"]+=1
                return failures,len(members)
            common_root=next(iter(roots))+"/"
        seen=set(); fingerprints={}; manifest_bytes=None
        for member in members:
            raw=member.filename
            if not safe_relative(raw) or member.is_dir() or stat.S_ISLNK(member.external_attr>>16) or member.flag_bits&1:
                failures["unsafe-entry"]+=1
                continue
            name=raw[len(common_root):] if common_root and raw.startswith(common_root) else raw
            folded=name.casefold()
            if folded in seen:
                failures["duplicate-entry"]+=1
                continue
            seen.add(folded)
            allowed=allowed_public(name) if kind=="public" else allowed_source(name)
            if not allowed or member.file_size>MAX_ENTRY:
                failures["unexpected-entry"]+=1
                continue
            try:
                data=archive.read(member)
            except (zipfile.BadZipFile,RuntimeError,NotImplementedError):
                failures["archive-data-integrity"]+=1
                continue
            # Don't print member names: they may themselves contain private terms.
            failures.update(scan_data(name.encode("utf-8"),terms))
            failures.update(audit_bytes(name,data,terms))
            if name=="SHA256.txt": manifest_bytes=data
            else: fingerprints[name]=digest_bytes(data)
        if expected is not None and seen!={n.casefold() for n in expected}:
            failures["entry-plan-mismatch"]+=1
        if kind=="public" and not PUBLIC_FILES.issubset(set(fingerprints)|({"SHA256.txt"} if manifest_bytes is not None else set())):
            failures["missing-required-entry"]+=1
        if kind=="public" or manifest_bytes is not None:
            try:
                if manifest_bytes is None: raise ValueError
                manifest={}
                for line in manifest_bytes.decode("utf-8").splitlines():
                    checksum,name=line.split("  ",1)
                    if not re.fullmatch(r"[0-9a-f]{64}",checksum) or not safe_relative(name) or name in manifest: raise ValueError
                    manifest[name]=checksum
                if manifest!=fingerprints: raise ValueError
            except (UnicodeError,ValueError):
                failures["internal-checksum"]+=1
    return +failures,len(members)


def report(failures: Counter, count: int) -> None:
    print(f"Audited {count} archive entries.")
    if failures:
        print("Privacy/release audit FAILED (counts only): " + json.dumps(dict(sorted(failures.items()))))
        raise SystemExit(1)
    print("Privacy/release audit PASS (zero forbidden-path, identity, credential, allowlist or integrity findings).")


def main() -> None:
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive",type=Path,required=True)
    parser.add_argument("--kind",choices=("public","source"),required=True)
    args=parser.parse_args()
    try:
        failures,n=audit_archive(args.archive,args.kind,identity_terms())
    except (OSError,ValueError,zipfile.BadZipFile):
        # Avoid echoing raw paths, parser diagnostics or any user-supplied values.
        raise SystemExit("Release audit failed to read/validate the artifact or identity-term input.") from None
    report(failures,n)


if __name__=="__main__":
    main()
