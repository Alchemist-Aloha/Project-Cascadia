fn main() {
    // Material 3 widgets (std-widgets in the "material" style).
    let config = slint_build::CompilerConfiguration::new().with_style("material".into());
    slint_build::compile_with_config("ui/app.slint", config).unwrap();
}
