fn main() {
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=../../icons/app.rc");
        println!("cargo:rerun-if-changed=../../icons/icon.ico");
        let _ = embed_resource::compile("../../icons/app.rc", embed_resource::NONE);
    }
}
