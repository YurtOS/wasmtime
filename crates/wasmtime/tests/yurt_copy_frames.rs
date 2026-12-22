//! `Config::yurt_copy_frames`.

#![cfg(all(
    unix,
    feature = "cranelift",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use wasmtime::{Config, Engine, Inlining, Strategy};

#[track_caller]
fn refused(config: &Config, reason: &str) {
    let error = Engine::new(config).err().expect("accepted").to_string();
    assert!(error.contains(reason), "`{reason}` is not in: {error}");
}

#[test]
fn unsupported_settings() {
    let mut config = Config::new();
    config.yurt_copy_frames(false);
    Engine::new(&config).unwrap();
    config.yurt_copy_frames(true);
    refused(&config, "not complete in this version");

    config.compiler_inlining(Inlining::No);
    refused(&config, "not complete in this version");
    config.compiler_inlining(Inlining::Yes);
    refused(&config, "cannot enable compiler inlining");
    config.compiler_inlining(Inlining::No);

    if cfg!(feature = "winch") {
        config.strategy(Strategy::Winch);
        refused(&config, "not supported with Winch");
        config.strategy(Strategy::Cranelift);
    }

    config.target("riscv64gc-unknown-linux-gnu").unwrap();
    refused(&config, "not supported on riscv64");
}
