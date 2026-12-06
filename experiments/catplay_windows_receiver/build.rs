use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=app.manifest");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }
    let manifest = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("app.manifest");
    let manifest = manifest.to_string_lossy();
    // Embed the application manifest so Common Controls v6 (themed controls)
    // is activated in the single portable executable. Keep asInvoker (no UAC
    // elevation) and do not set DPI-awareness fields (runtime behavior unchanged).
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{manifest}");
    stage_dynamic_opus_dll();
}

/// When Opus is linked dynamically (the `vendored-native` feature builds
/// `opus.dll` through libopus-sys' CMake build), the built executable cannot
/// load Opus unless `opus.dll` sits beside it or on `PATH`. Copy the freshly
/// built DLL into the profile output directory so dev iteration launches
/// without manual staging. Static Opus builds (for example `LIBOPUS_STATIC=1`
/// release packaging) produce no DLL; then this is a no-op.
fn stage_dynamic_opus_dll() {
    let profile = env::var("PROFILE").unwrap_or_default();
    let target = env::var("TARGET").unwrap_or_default();
    let host = env::var("HOST").unwrap_or_default();
    if profile.is_empty() || target.is_empty() {
        return;
    }

    let mut target_roots: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = env::var("CARGO_TARGET_DIR") {
        if !dir.is_empty() {
            target_roots.push(PathBuf::from(dir));
        }
    }
    if let Ok(dir) = env::var("CARGO_MANIFEST_DIR") {
        target_roots.push(Path::new(&dir).join("target"));
    }
    target_roots.push(PathBuf::from("target"));

    for root in target_roots {
        // `--target <triple>` builds place artifacts under <root>/<triple>/<profile>;
        // builds without --target (only possible when the target is the host)
        // place them under <root>/<profile>.
        let mut build_dirs = vec![root.join(&target).join(&profile).join("build")];
        if target == host {
            build_dirs.push(root.join(&profile).join("build"));
        }
        for build_dir in build_dirs {
            let Some(dll) = newest_opus_dll(&build_dir) else {
                continue;
            };
            let mut destinations = vec![root.join(&target).join(&profile)];
            if target == host {
                destinations.push(root.join(&profile));
            }
            for destination in destinations {
                if fs::create_dir_all(&destination).is_ok() {
                    let staged = destination.join("opus.dll");
                    if fs::copy(&dll, &staged).is_ok() {
                        println!("cargo:rerun-if-changed={}", dll.display());
                        println!("cargo:info=Staged {} to {}", dll.display(), staged.display());
                    }
                }
            }
            return;
        }
    }

    if env::var("LIBOPUS_STATIC").is_err() && env::var("OPUS_STATIC").is_err() {
        println!(
            "cargo:warning=No built opus.dll was found to stage; a dynamically \
             linked Opus build will not start unless opus.dll is on PATH or \
             beside the executable. Build with LIBOPUS_STATIC=1 to link Opus \
             statically."
        );
    }
}

/// Return the most recently built `opus.dll` under
/// `<build_dir>/libopus_sys-*/out/lib`, if any.
fn newest_opus_dll(build_dir: &Path) -> Option<PathBuf> {
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    for entry in fs::read_dir(build_dir).ok()?.flatten() {
        let candidate = entry.path().join("out").join("lib").join("opus.dll");
        let Ok(metadata) = fs::metadata(&candidate) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if newest.as_ref().is_none_or(|(time, _)| modified > *time) {
            newest = Some((modified, candidate));
        }
    }
    newest.map(|(_, path)| path)
}
