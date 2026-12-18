fn main() {
    embed_resource::compile("res/app.rc", embed_resource::NONE).manifest_optional().unwrap();
    // Delay-load Media Foundation so QRShare still launches cleanly even on Windows N/KN/Server without Media Feature Pack.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-lib=delayimp");
        println!("cargo:rustc-link-arg=/DELAYLOAD:mfplat.dll");
    }
    println!("cargo:rerun-if-changed=res/app.rc");
    println!("cargo:rerun-if-changed=res/app.ico");
}
