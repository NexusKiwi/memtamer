// Embeds the icon and version info (assets/memtamer.res, prebuilt from
// assets/memtamer.rc) into Windows builds. Both GNU (lld/ld) and MSVC link
// accept a .res file directly.
fn main() {
    println!("cargo:rerun-if-changed=assets/memtamer.res");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let res = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("assets/memtamer.res");
        println!("cargo:rustc-link-arg-bins={}", res.display());
    }
}
