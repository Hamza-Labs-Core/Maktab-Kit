// SPDX-License-Identifier: MPL-2.0
// The same few lines every app's build script needs to import the kit.
fn main() {
    // Checks the user guide and puts it into the app.
    maktab_kit::guide::embed("docs/guide");
    let kit = std::env::var_os("DEP_MAKTAB_KIT_UI_DIR").expect("maktab-kit is a dependency");
    let config = slint_build::CompilerConfiguration::new()
        .with_library_paths(std::collections::HashMap::from([(
            "maktab-kit".to_string(),
            kit.into(),
        )]))
        // Only for the tests, which find title-bar controls by their labels.
        .with_debug_info(true);
    slint_build::compile_with_config("ui/gallery.slint", config).expect("compile the gallery UI");
}
