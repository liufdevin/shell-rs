//! On Windows, the logo is the executables' icon: Explorer and the taskbar
//! show it, and GPUI gives its windows icon resource 1, which `set_icon`
//! fills. Other platforms take the icon from their package (`packaging/`).

fn main() {
    let display_version = match env!("CARGO_PKG_VERSION") {
        "0.1.26-beta-1" => "01.26-beta-1",
        version => version,
    };
    println!("cargo:rustc-env=SHELLLF_DISPLAY_VERSION={display_version}");
    println!("cargo:rerun-if-changed=build.rs");
    // The text `rust_i18n::i18n!` reads while compiling, which the macro
    // does not tell Cargo about.
    println!("cargo:rerun-if-changed=locales");
    println!("cargo:rerun-if-changed=assets/logo/shelllf.ico");
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut resource = winresource::WindowsResource::new();
        resource
            .set_icon("assets/logo/shelllf.ico")
            .set("ProductName", "ShellLF")
            .set("FileVersion", display_version)
            .set("ProductVersion", display_version)
            .set("FileDescription", "ShellLF")
            // Bastion launchers identify Xshell and WinSCP through this resource.
            .set("OriginalFilename", "ShellLF-Xshell-WinSCP.exe");
        if let Err(error) = resource.compile() {
            panic!("cannot embed the icon: {error}");
        }
    }
}
