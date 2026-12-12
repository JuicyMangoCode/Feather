// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Compiles the `.slint` UI into Rust, for Windows targets only (the UI is Windows-only;
//! on other hosts the crate builds just its platform-free logic and tests).

fn main() {
    println!("cargo::rerun-if-changed=ui");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    if let Err(error) = slint_build::compile_with_config("ui/app.slint", config) {
        panic!("failed to compile the UI: {error}");
    }
}
