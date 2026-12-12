fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=Vigil.ico");
    winresource::WindowsResource::new()
        .set_icon("Vigil.ico")
        .compile()
}
