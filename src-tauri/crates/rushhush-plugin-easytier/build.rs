fn main() {
    // Embed the same Windows icon resource as the main app (preserves the
    // pre-workspace behaviour, where both binaries shared `src-tauri/build.rs`).
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=../../icons/app.rc");
        println!("cargo:rerun-if-changed=../../icons/icon.ico");
        let _ = embed_resource::compile("../../icons/app.rc", embed_resource::NONE);
    }
}
