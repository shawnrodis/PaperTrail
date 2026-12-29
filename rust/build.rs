// Embed VERSIONINFO into the Windows update helper exe:
// an unsigned helper with no CompanyName/ProductName is a
// Defender false-positive shape. compile() links binaries
// only, so the core DLL is untouched.
fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("assets/app.rc", embed_resource::NONE);
    }
}
