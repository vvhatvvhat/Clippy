fn main() {
    println!("cargo:rerun-if-changed=assets/clippy.rc");
    println!("cargo:rerun-if-changed=assets/clippy.ico");
    embed_resource::compile("assets/clippy.rc", embed_resource::NONE)
        .manifest_required()
        .expect("could not embed the Clippy icon");
}
