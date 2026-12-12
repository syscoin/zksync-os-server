use std::env;

fn main() {
    // Environment rustflags replace the target configuration. Use the same
    // explicit backend selection that dalek 4.1.3 reads in its build script.
    for key in [
        "CARGO_CFG_TARGET_OS",
        "CARGO_CFG_TARGET_ARCH",
        "CARGO_CFG_CURVE25519_DALEK_BACKEND",
    ] {
        println!("cargo:rerun-if-env-changed={key}");
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
        && env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86_64")
    {
        assert_eq!(
            env::var("CARGO_CFG_CURVE25519_DALEK_BACKEND").as_deref(),
            Ok("serial"),
            "Linux x86-64 server builds require the serial dalek backend (RUSTSEC-2026-0620)"
        );
    }
}
