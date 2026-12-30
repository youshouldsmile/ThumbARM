fn main() {
    println!("cargo:rerun-if-changed=assets/thumbarm.ico");
    println!("cargo:rerun-if-changed=assets/icon_64.png");
    println!("cargo:rerun-if-changed=embedded/ThumbARMProvider.dll");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/thumbarm.ico");
        res.set("ProductName", "ThumbARM");
        res.set(
            "FileDescription",
            "Instant Native Video Thumbnails for Windows 11 ARM64",
        );
        res.set("LegalCopyright", "MIT License — ThumbARM Contributors");
        res.set("OriginalFilename", "ThumbARM.exe");
        if let Err(e) = res.compile() {
            panic!("Failed to compile Windows icon resource: {e}");
        }
    }
}
