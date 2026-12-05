fn main() {
        // Embed the app icon (jyutping.ico) and manifest.
        embed_resource::compile("tray.rc", embed_resource::NONE)
                .manifest_required()
                .unwrap();
        println!("cargo:rerun-if-changed=tray.rc");
        println!("cargo:rerun-if-changed=tray.manifest");
        println!("cargo:rerun-if-changed=../rcantonese/resources/jyutping.ico");
}
