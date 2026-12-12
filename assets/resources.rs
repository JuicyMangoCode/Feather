// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

// Shared by the binaries' build scripts with `include!`: embeds assets/feather.rc (the app
// icon and version details) into a Windows executable. `description` is what Windows shows
// as the program's name, for example in the tray icon settings and Task Manager.

fn embed_windows_resources(description: &str) {
    println!("cargo::rerun-if-changed=../../assets/feather.rc");
    println!("cargo::rerun-if-changed=../../assets/feather.ico");
    println!("cargo::rerun-if-changed=../../assets/feather-recording.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let name = var("CARGO_PKG_NAME");
    // The values go in a generated header: resource compilers pass `-D` values through a
    // shell, which splits strings with spaces.
    let header = format!(
        "#define FILE_DESCRIPTION \"{description}\"\n\
         #define INTERNAL_NAME \"{name}\"\n\
         #define ORIGINAL_FILENAME \"{name}.exe\"\n\
         #define VERSION_TEXT \"{}\"\n\
         #define VERSION_MAJOR {}\n\
         #define VERSION_MINOR {}\n\
         #define VERSION_PATCH {}\n",
        var("CARGO_PKG_VERSION"),
        var("CARGO_PKG_VERSION_MAJOR"),
        var("CARGO_PKG_VERSION_MINOR"),
        var("CARGO_PKG_VERSION_PATCH"),
    );
    let out_dir = var("OUT_DIR");
    if let Err(error) = std::fs::write(format!("{out_dir}/feather-version.h"), header) {
        panic!("writing the version header: {error}");
    }
    let assets = format!("{}/../../assets", var("CARGO_MANIFEST_DIR"));
    let result = embed_resource::compile(
        format!("{assets}/feather.rc"),
        embed_resource::ParamsIncludeDirs([assets.as_str(), out_dir.as_str()]),
    );
    // The icon and details are cosmetic, but a broken resource file should not go unnoticed.
    if let embed_resource::CompilationResult::Failed(error) = result {
        panic!("embedding the Windows resources failed: {error}");
    }
}
