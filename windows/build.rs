fn main() {
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=app.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/app.ico");
        res.set("ProductName", "LSS Offline");
        res.set("FileDescription", "LSS Offline - Неофициальный оффлайн-клиент Long Story Short");
        res.set("LegalCopyright", "Community open-source client (not affiliated with Long Story Short)");
        res.set_manifest_file("app.manifest");
        res.compile().expect("Failed to compile Windows resources");
    }
}
