// SPDX-License-Identifier: MPL-2.0
fn main() {
    // Checks the user guide and puts it into the app.
    maktab_kit::guide::embed("docs/guide");
    // Some apps build with Slint's newest language edition, which reads a few
    // names more strictly. Compile the same files that way too, so a file that
    // only the older rules accept fails here and not in the app. The result is
    // not used.
    let out = std::env::var_os("OUT_DIR").expect("run by cargo");
    slint_build::compile_with_output_path(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/gallery.slint"),
        std::path::Path::new(&out).join("edition-1.19.rs"),
        config().with_edition((1, 19)),
    )
    .expect("compile the gallery UI with edition 1.19");

    // Only for a test of what an app with one cashmere has in it.
    slint_build::compile_with_output_path(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/one-cashmere.slint"),
        std::path::Path::new(&out).join("one-cashmere.rs"),
        config(),
    )
    .expect("compile the app with one cashmere");

    slint_build::compile_with_config("ui/gallery.slint", config()).expect("compile the gallery UI");
}

// The same few lines every app's build script needs to import the kit.
fn config() -> slint_build::CompilerConfiguration {
    let kit = std::env::var_os("DEP_MAKTAB_KIT_UI_DIR").expect("maktab-kit is a dependency");
    slint_build::CompilerConfiguration::new()
        .with_library_paths(std::collections::HashMap::from([(
            "maktab-kit".to_string(),
            kit.into(),
        )]))
        // Only for the tests, which find title-bar controls by their labels.
        .with_debug_info(true)
}
