fn main() {
    println!("cargo:rerun-if-changed=assets/logo.ico");
    println!("cargo:rerun-if-changed=assets/windows.rc");
    println!("cargo:rerun-if-env-changed=EVERYRUST_INSTALLER_PAYLOAD");
    println!("cargo:rustc-check-cfg=cfg(has_embedded_payload)");
    if let Some(payload) = std::env::var_os("EVERYRUST_INSTALLER_PAYLOAD") {
        if !payload.is_empty() {
            println!("cargo:rerun-if-changed={}", payload.to_string_lossy());
            println!("cargo:rustc-cfg=has_embedded_payload");
        }
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile_for(
            "assets/windows.rc",
            ["everyrust-gui", "everyrust-installer"],
            embed_resource::NONE,
        )
        .manifest_required()
        .expect("embed EveryRust icon");
    }
}
