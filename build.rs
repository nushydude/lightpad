fn main() {
    println!("cargo:rerun-if-changed=assets/lightpad.ico");
    println!("cargo:rerun-if-changed=assets/lightpad.manifest");
    println!("cargo:rerun-if-changed=Cargo.toml");

    #[cfg(windows)]
    {
        let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".into());
        let core = version.split('-').next().unwrap_or("0.1.0");
        let manifest_version = format!("{core}.0");
        let manifest = std::fs::read_to_string("assets/lightpad.manifest")
            .expect("failed to read assets/lightpad.manifest")
            .replace("0.1.0.0", &manifest_version);

        let mut res = winresource::WindowsResource::new();
        res.set_icon_with_id("assets/lightpad.ico", "1");
        res.set_manifest(&manifest);
        res.set("ProductName", "Lightpad");
        res.set("FileDescription", "Lightpad — Native Windows Text Editor");
        res.set("OriginalFilename", "lightpad.exe");
        res.compile().expect("failed to compile Windows resources");
    }
}
