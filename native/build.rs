//! Embed the RustyNeko logo in Windows executables.
//!
//! The `.ico` carries 16 to 256 px variants so Explorer and the taskbar pick a
//! crisp size. Non-Windows hosts skip the resource step entirely.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/rustyneko.ico");

    #[cfg(target_os = "windows")]
    {
        let mut resource = winres::WindowsResource::new();
        resource.set_icon("assets/rustyneko.ico");
        resource.set("ProductName", "RustyNeko");
        resource.set("CompanyName", "Arlangue");
        resource.set("OriginalFilename", "RustyNeko-windows-x86_64.exe");
        resource.set(
            "FileDescription",
            "RustyNeko - native manga library and downloader",
        );
        resource.set("LegalCopyright", "Public domain (Unlicense)");
        resource
            .compile()
            .expect("failed to compile Windows resources");
    }
}
