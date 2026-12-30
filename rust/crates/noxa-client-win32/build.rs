//! Embeds the reproducible `opus.dll` (`tools/libopus/build.sh`) into Windows
//! builds, so the one signed exe and its updater patches carry it. Without the
//! DLL a debug build still works, only without voice. A release build, or any
//! build with `NOXA_REQUIRE_OPUS=1`, fails instead.

use std::path::Path;
use std::{env, fs, io};

use sha2::{Digest as _, Sha256};

fn main() {
    println!("cargo:rerun-if-env-changed=NOXA_REQUIRE_OPUS");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let source = Path::new(&env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
        .join("../../../client/internal/nativecapture/libopus");
    let (dll, pin) = (source.join("opus.dll"), source.join("opus.dll.sha256"));
    println!("cargo:rerun-if-changed={}", dll.display());
    println!("cargo:rerun-if-changed={}", pin.display());

    let out = env::var("OUT_DIR").expect("OUT_DIR");
    let bundle = match fs::read(&dll) {
        Ok(bytes) => {
            let pin = fs::read_to_string(&pin).expect("read opus.dll.sha256");
            let actual = hex::encode(Sha256::digest(&bytes));
            assert_eq!(
                pin.split_whitespace().next(),
                Some(actual.as_str()),
                "{} does not match opus.dll.sha256; rebuild it with tools/libopus/build.sh",
                dll.display()
            );
            // Embed the bytes that were checked, not the file again.
            fs::write(Path::new(&out).join("opus.dll"), bytes).expect("copy opus.dll");
            r#"Some(include_bytes!(concat!(env!("OUT_DIR"), "/opus.dll")))"#
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let required = env::var("NOXA_REQUIRE_OPUS").is_ok_and(|v| !v.is_empty() && v != "0");
            assert!(
                !required && env::var("PROFILE").as_deref() != Ok("release"),
                "{} is missing and a release client needs it; build it with tools/libopus/build.sh",
                dll.display()
            );
            println!("cargo:warning=opus.dll not found; this build has no voice");
            "None"
        }
        Err(error) => panic!("read {}: {error}", dll.display()),
    };
    fs::write(Path::new(&out).join("opus_bundle.rs"), bundle).expect("write opus_bundle.rs");
}
