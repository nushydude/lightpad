fn main() {
    const FILE_ICONS: &[(&str, &str)] = &[
        ("assets/icons/file_txt.ico", "101"),
        ("assets/icons/file_md.ico", "102"),
        ("assets/icons/file_json.ico", "103"),
        ("assets/icons/file_jsonc.ico", "104"),
        ("assets/icons/file_xml.ico", "105"),
        ("assets/icons/file_html.ico", "106"),
        ("assets/icons/file_css.ico", "107"),
        ("assets/icons/file_js.ico", "108"),
        ("assets/icons/file_ts.ico", "109"),
        ("assets/icons/file_rs.ico", "110"),
        ("assets/icons/file_py.ico", "111"),
        ("assets/icons/file_toml.ico", "112"),
        ("assets/icons/file_yaml.ico", "113"),
        ("assets/icons/file_sh.ico", "114"),
        ("assets/icons/file_sql.ico", "115"),
    ];

    println!("cargo:rerun-if-changed=assets/lightpad.ico");
    println!("cargo:rerun-if-changed=assets/lightpad.manifest");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    for &(path, _) in FILE_ICONS {
        println!("cargo:rerun-if-changed={path}");
    }

    #[cfg(windows)]
    {
        let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".into());
        let core = version.split(['-', '+']).next().unwrap_or("0.1.0");
        let manifest_version = format!("{core}.0");
        let manifest_raw = std::fs::read_to_string("assets/lightpad.manifest")
            .expect("failed to read assets/lightpad.manifest");
        assert!(
            manifest_raw.contains("0.1.0.0"),
            "assets/lightpad.manifest must contain 0.1.0.0 version placeholder"
        );
        let manifest = manifest_raw.replace("0.1.0.0", &manifest_version);

        let mut res = winresource::WindowsResource::new();
        res.set_icon_with_id("assets/lightpad.ico", "1");
        for &(path, id) in FILE_ICONS {
            res.set_icon_with_id(path, id);
        }
        res.set_manifest(&manifest);
        res.set("ProductName", "Lightpad");
        res.set("FileDescription", "Lightpad — Native Windows Text Editor");
        res.set("OriginalFilename", "lightpad.exe");
        res.compile().expect("failed to compile Windows resources");
    }
}
