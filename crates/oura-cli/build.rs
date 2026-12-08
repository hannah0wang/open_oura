//! Embed an Info.plist in the macOS binary.
//!
//! macOS attributes Bluetooth access to the process that is "responsible" for it.
//! Run from Terminal, that is Terminal, whose permission covers `oura`. Run from
//! launchd, it is `oura` itself, and CoreBluetooth requires the binary to declare
//! `NSBluetoothAlwaysUsageDescription` before it will ask for (or grant) access.
//! A bare CLI has no app bundle, so the plist goes into the `__TEXT,__info_plist`
//! section, where the system looks for it.

/// Also used by `scripts/install-launchd.sh` as the code-signing identifier, so
/// Bluetooth and Keychain approvals attach to a stable name.
const BUNDLE_ID: &str = "io.github.open-oura.cli";

fn main() {
    println!("cargo:rerun-if-changed=assets/Info.plist");
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let template = std::path::Path::new(&manifest_dir).join("assets/Info.plist");
    let contents = std::fs::read_to_string(template)
        .expect("read assets/Info.plist")
        .replace("@VERSION@", &std::env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION"))
        .replace("@BUNDLE_ID@", BUNDLE_ID);
    let out = std::path::Path::new(&std::env::var("OUT_DIR").expect("OUT_DIR")).join("Info.plist");
    std::fs::write(&out, contents).expect("write Info.plist");
    println!(
        "cargo:rustc-link-arg-bin=oura=-Wl,-sectcreate,__TEXT,__info_plist,{}",
        out.display()
    );
}
