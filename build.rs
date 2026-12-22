use std::{env, path::PathBuf};
fn main() {
    println!("cargo:rerun-if-changed=assets/rimfall_clip.res");
    println!("cargo:rerun-if-changed=assets/rimfall_clip.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let base = env::var_os("CARGO_MANIFEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_default();
        let res = base.join("assets").join("rimfall_clip.res");
        println!("cargo:rustc-link-arg={}", res.display());
    }
}
