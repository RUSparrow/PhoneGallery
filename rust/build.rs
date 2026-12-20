// Встраивает иконку и сведения о версии в PhoneGallery.exe.
// Иконка лежит в ../assets/PhoneGallery.ico (общая с Python-сборкой).
use std::path::PathBuf;

fn main() {
    let ico = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("..")
        .join("assets")
        .join("PhoneGallery.ico");
    println!("cargo:rerun-if-changed={}", ico.display());
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon(ico.to_str().expect("путь к иконке не в UTF-8"));
    res.set("ProductName", "PhoneGallery");
    res.set("FileDescription", "PhoneGallery");
    res.compile().expect("не удалось встроить иконку (нужен rc.exe из Windows SDK)");
}
