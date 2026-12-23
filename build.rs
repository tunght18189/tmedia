//! Nhúng icon và thông tin file (tên, phiên bản, mô tả) vào exe Windows.
//! Phiên bản và mô tả lấy từ `Cargo.toml`.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/tmedia.ico");
    println!("cargo:rerun-if-changed=Cargo.toml");

    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/tmedia.ico")
        .set("FileDescription", env!("CARGO_PKG_DESCRIPTION"))
        .set("ProductName", "TMedia")
        .set("InternalName", "TMedia")
        .set("OriginalFilename", "TMedia.exe");
    if let Err(e) = res.compile() {
        panic!("không nhúng được icon và thông tin file: {e}");
    }
}
