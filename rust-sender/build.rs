// Build the optional native PipeWire capture shim when PipeWire development
// files are available. Without them, the sender still builds and falls back to
// parec at runtime.
use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=src/pipewire_capture.c");
    println!("cargo:rustc-check-cfg=cfg(has_pipewire)");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }

    let has_pkg = Command::new("pkg-config")
        .args(["--exists", "libpipewire-0.3"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !has_pkg {
        return;
    }

    let cflags = match Command::new("pkg-config")
        .args(["--cflags", "libpipewire-0.3"])
        .output()
    {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => return,
    };
    let libs = match Command::new("pkg-config")
        .args(["--libs", "libpipewire-0.3"])
        .output()
    {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => return,
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let obj = out_dir.join("pipewire_capture.o");
    let lib = out_dir.join("libpsr_pw.a");
    let cc = env::var("CC").unwrap_or_else(|_| "cc".to_string());

    let mut cmd = Command::new(&cc);
    cmd.args([
        "-std=gnu11",
        "-O3",
        "-fPIC",
        "-pthread",
        "-c",
        "src/pipewire_capture.c",
        "-o",
    ]);
    cmd.arg(&obj);
    for flag in cflags.split_whitespace() {
        cmd.arg(flag);
    }
    let status = match cmd.status() {
        Ok(s) => s,
        Err(e) => {
            println!("cargo:warning=cc not available ({e}); building without native PipeWire capture");
            return;
        }
    };
    if !status.success() {
        panic!("failed to compile src/pipewire_capture.c");
    }

    let ar = env::var("AR").unwrap_or_else(|_| "ar".to_string());
    let status = Command::new(&ar)
        .args(["crs"])
        .arg(&lib)
        .arg(&obj)
        .status()
        .expect("failed to run ar");
    if !status.success() {
        panic!("failed to archive libpsr_pw.a");
    }

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=psr_pw");
    for flag in libs.split_whitespace() {
        if let Some(name) = flag.strip_prefix("-l") {
            println!("cargo:rustc-link-lib={name}");
        } else if let Some(path) = flag.strip_prefix("-L") {
            println!("cargo:rustc-link-search=native={path}");
        }
    }
    println!("cargo:rustc-cfg=has_pipewire");
    println!("cargo:rerun-if-changed=build.rs");
}
