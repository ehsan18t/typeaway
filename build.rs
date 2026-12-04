fn main() {
    // GPUI's windows and the exe in Explorer take their icon from resource 1.
    embed_resource::compile("assets/icon.rc", embed_resource::NONE)
        .manifest_optional()
        .expect("the app icon compiles into the exe");
}
