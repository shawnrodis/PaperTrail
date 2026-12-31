// Embed VERSIONINFO into the Windows update helper exe:
// an unsigned helper with no CompanyName/ProductName is a
// Defender false-positive shape. compile() links binaries
// only, so the core DLL is untouched.
fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=build.rs");
    // PT_BUILD is read via option_env! in lib.rs; without this
    // a cached target/ (CI cache) would keep the old build
    // stamp when only the commit changed.
    println!("cargo:rerun-if-env-changed=PT_BUILD");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("assets/app.rc", embed_resource::NONE);
    }
}
