//! Embed the freestanding Linux test service at build time. Cargo never downloads a VM.
use std::{env, fs, path::PathBuf, process::Command};
const TARGET: &str = "aarch64-unknown-linux-musl";
fn main() {
    let src = "../../fixtures/service/src/main.rs";
    println!("cargo:rerun-if-changed={src}");
    println!("cargo:rerun-if-env-changed=CRADLE_GUEST_SYSROOT");
    println!("cargo:rerun-if-env-changed=CRADLE_REQUIRE_GUEST");
    let rustc = env::var_os("RUSTC").unwrap();
    let sysroot = Command::new(&rustc)
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    let native = PathBuf::from(String::from_utf8(sysroot.stdout).unwrap().trim());
    println!("cargo:rerun-if-env-changed=CARGO_TARGET_DIR");
    let local_target = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let version = Command::new(&rustc).arg("-V").output().unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    let cached = local_target.join(format!(
        "guest-{}",
        version.split_whitespace().nth(1).unwrap()
    ));
    let guest = env::var_os("CRADLE_GUEST_SYSROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            if native.join("lib/rustlib").join(TARGET).exists() || !cached.is_dir() {
                native.clone()
            } else {
                cached
            }
        });
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let tar = out.join("fixture.tar");
    if !guest.join("lib/rustlib").join(TARGET).join("lib").exists() {
        assert!(
            env::var_os("CRADLE_REQUIRE_GUEST").is_none(),
            "Install {TARGET} first or set CRADLE_GUEST_SYSROOT."
        );
        println!(
            "cargo:warning=Linux fixture disabled. For the Lighter test, build with tools/build-mac.sh."
        );
        fs::write(tar, []).unwrap();
        return;
    }
    let linker = native
        .join("lib/rustlib")
        .join(env::var("HOST").unwrap())
        .join("bin/rust-lld");
    assert!(
        Command::new(rustc)
            .arg("--sysroot")
            .arg(guest)
            .args([
                "--edition",
                "2024",
                "--target",
                TARGET,
                "-C",
                &format!("linker={}", linker.display()),
                "-C",
                "opt-level=s",
                "-C",
                "strip=symbols",
                "-C",
                "panic=abort"
            ])
            .arg(src)
            .arg("-o")
            .arg(out.join("fixture"))
            .status()
            .unwrap()
            .success()
    );
    // The archive is root-owned, but the lab runs most services as UID 65534.
    // A restrictive host umask must not make the guest executable root-only.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(out.join("fixture"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert!(
        Command::new("/usr/bin/tar")
            .env("COPYFILE_DISABLE", "1")
            .current_dir(&out)
            .args([
                "--format",
                "ustar",
                "--uid",
                "0",
                "--gid",
                "0",
                "-cf",
                "fixture.tar",
                "fixture"
            ])
            .status()
            .unwrap()
            .success()
    );
}
