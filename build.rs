fn main() {
    println!("cargo:rerun-if-changed=assets/oxidezap.ico");

    #[cfg(windows)]
    {
        // GPUI embeds its own application manifest; adding a second MANIFEST
        // resource makes the linker fail with CVT1100 (duplicate resource).
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/oxidezap.ico");
        resource.set("ProductName", "OxideZap");
        resource.set(
            "FileDescription",
            "WhatsApp Web desktop client for Linux and Windows",
        );
        resource.set("LegalCopyright", "MIT License");
        resource.set("OriginalFilename", "oxidezap.exe");
        if let Err(error) = resource.compile() {
            // The executable still builds without resources; surface the reason
            // so a missing Windows SDK resource compiler is visible.
            println!("cargo:warning=could not embed Windows resources: {error}");
        }
    }
}
