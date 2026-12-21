fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/main.slint", config).expect("failed to compile the Slint interface");

    // The icon Explorer and the taskbar show for the .exe lives in a Windows resource.
    println!("cargo:rerun-if-changed=ui/icons/logo.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("ui/icons/logo.ico")
            .compile()
            .expect("failed to embed the application icon");
    }
}
