fn main() {
    // Fluent is stated, not defaulted: the UI follows the system light/dark
    // theme through `Palette` (checked by tests/repo_rules.rs).
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config)
        .expect("failed to compile ui/app.slint");
}
