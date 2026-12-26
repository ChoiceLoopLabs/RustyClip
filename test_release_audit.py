import hashlib
import tempfile
import unittest
import zipfile
from pathlib import Path
from audit_release import (
    PUBLIC_FILES, allowed_public, allowed_source, audit_archive, scan_data,
    safe_relative, digest_file, pe_debug_counts, notice_name,
)
from package_public_release import selected_dependencies, crate_notices
import io, tarfile


class ReleaseAuditTests(unittest.TestCase):
    def test_identity_paths_secret_patterns(self):
        data=b"Sample Owner\x00C:"+b"\\Users"+b"\\sample-private\\build\\x.rs\x00"+"Sample Owner".encode("utf-16le")
        findings=scan_data(data,["Sample Owner"],binary=True)
        self.assertGreaterEqual(findings["personal-identity"],2)
        self.assertEqual(findings["private-home-path"],1)
        self.assertFalse(scan_data(b"C:\\Users\\you\\Downloads\\example.json",[],False))
        self.assertEqual(scan_data(b"ghp_"+b"X"*35,[])["github-access-token"],1)
        self.assertFalse(scan_data(b"contact support@example.test",["Other Name"]))

    def test_entry_names_and_allowlist(self):
        for path in ("../x.exe","C:/Users/x","foo\\foo","a/../b","a/CON.txt","a/x.","/root","a/x:ads"):
            self.assertFalse(safe_relative(path),path)
        self.assertTrue(allowed_public("Third-party notices/epaint_default_fonts-0.33.3/fonts/UFL.txt"))
        self.assertTrue(allowed_source("docs/release-notices/emilk-egui-deadbeef/LICENSE-MIT"))
        for name in ("Tools/ffmpeg.exe","Data/config.toml","private.pdb","auth.json","user.mp4","docs/private.json"):
            self.assertFalse(allowed_public(name))
        self.assertFalse(allowed_source(".git/config"))
        self.assertFalse(allowed_source("docs/game-mappings.json"))
        self.assertTrue(notice_name("fonts/emoji-icon-font-mit-license.txt"))

    def test_only_exact_voice_setup_helper_is_allowed(self):
        self.assertTrue(allowed_public("Setup-VoicePack.ps1"))
        self.assertTrue(allowed_source("Setup-VoicePack.ps1"))
        for name in ("Other.ps1", "bin/Setup-VoicePack.ps1", "VoicePack/bin/libvosk.dll", "VoicePack/model/am/final.mdl", "fixture.wav", "Third-party notices/voice-1.0/LICENSE.ps1"):
            self.assertFalse(allowed_public(name))
            self.assertFalse(allowed_source(name))

    def test_source_zip_checksum_and_private_archive(self):
        with tempfile.TemporaryDirectory() as d:
            p=Path(d)/"source.zip"
            def write(entries):
                with zipfile.ZipFile(p,"w") as z:
                    for n,v in entries: z.writestr(n,v)
                p.with_suffix(".zip.sha256").write_text(f"{digest_file(p)}  {p.name}\n")
            write([("README.md","safe"),("src/main.rs","fn main() {}")])
            findings,n=audit_archive(p,"source",[])
            self.assertFalse(findings); self.assertEqual(n,2)
            write([("README.md","Sample Owner"),("src/main.rs","ok"),("src/MAIN.rs","dup"),("recordings/clip.mp4","private")])
            findings,_=audit_archive(p,"source",["Sample Owner"])
            self.assertEqual(findings["personal-identity"],1)
            self.assertEqual(findings["duplicate-entry"],1)
            self.assertEqual(findings["unexpected-entry"],1)
            p.with_suffix(".zip.sha256").write_text("bad hash")
            findings,_=audit_archive(p,"source",[])
            self.assertEqual(findings["external-checksum"],1)

    def test_invalid_pe_blocks(self):
        self.assertEqual(pe_debug_counts(b"not a PE",[])["invalid-windows-executable"],1)

    def test_target_graph_skips_unused_dev_package(self):
        with tempfile.TemporaryDirectory() as d:
            root=Path(d); source="registry+https://github.com/rust-lang/crates.io-index"
            p0={"id":"root","name":"root","version":"0.1.0","manifest_path":str(root/"Cargo.toml")}
            p1={"id":"win","name":"win-crate","version":"1.0.0","source":source}
            p2={"id":"dev","name":"dev-crate","version":"2.0.0","source":source}
            md={"packages":[p0,p1,p2],"resolve":{"root":"root","nodes":[{"id":"root","deps":[{"pkg":"win","dep_kinds":[{"kind":None}]},{"pkg":"dev","dep_kinds":[{"kind":"dev"}]}]},{"id":"win","deps":[]},{"id":"dev","deps":[]}]}}
            lock={"package":[{"name":"win-crate","version":"1.0.0","source":source,"checksum":"a"*64}]}
            self.assertEqual(selected_dependencies(md,lock,root),[(p1,"a"*64)])
            lock["package"][0]["checksum"]="invalid"
            with self.assertRaises(ValueError): selected_dependencies(md,lock,root)

    def test_nested_notice_tar_no_extraction_or_traversal(self):
        with tempfile.TemporaryDirectory() as d:
            path=Path(d)/"fixture.crate"
            def archive(entries):
                with tarfile.open(path,"w:gz") as tar:
                    for name,data in entries:
                        member=tarfile.TarInfo(name); member.size=len(data); tar.addfile(member,io.BytesIO(data))
            archive([("fixture-1.0.0/LICENSE-MIT",b"mit"),("fixture-1.0.0/fonts/UFL.txt",b"font"),("fixture-1.0.0/src/lib.rs",b"code")])
            result=crate_notices(path,"fixture-1.0.0",None)
            self.assertEqual(result,{"LICENSE-MIT":b"mit","fonts/UFL.txt":b"font"})
            archive([("fixture-1.0.0/../LICENSE-MIT",b"malicious")])
            with self.assertRaises(ValueError): crate_notices(path,"fixture-1.0.0",None)


if __name__=="__main__": unittest.main()
