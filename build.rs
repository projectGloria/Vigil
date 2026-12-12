fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=Vigil.ico");
    winresource::WindowsResource::new()
        .set("FileDescription", "Vigil")
        .set("ProductName", "Vigil")
        .set_icon("Vigil.ico")
        .compile()
}
