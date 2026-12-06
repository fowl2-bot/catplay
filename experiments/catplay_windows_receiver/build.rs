mod icon_resource;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=icon_resource.rs");
    println!("cargo:rerun-if-changed=assets/catplay.ico");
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
    let icon = fs::read("assets/catplay.ico").expect("read CatPlay ICO");
    let resource = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("catplay-icon.res");
    fs::write(&resource, icon_resource::compile_icon(&icon).expect("compile CatPlay icon")).expect("write icon resource");
    println!("cargo:rustc-link-arg-bins={}", resource.display());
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
/// `<build_dir>/libopus_sys-*/out/{bin,lib}`, if any.
///
/// libopus-sys installs with CMake, which places the DLL in `CMAKE_INSTALL_BINDIR`
/// (`bin`) on Windows. The import library stays in `lib`, so both are searched.
fn newest_opus_dll(build_dir: &Path) -> Option<PathBuf> {
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    for entry in fs::read_dir(build_dir).ok()?.flatten() {
        for subdir in ["bin", "lib"] {
            let candidate = entry.path().join("out").join(subdir).join("opus.dll");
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
    }
    newest.map(|(_, path)| path)
}

#[cfg(test)]
mod tests {
    use super::newest_opus_dll;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("catplay-opus-stage-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn place_dll(build_dir: &Path, package: &str, subdir: &str) -> PathBuf {
        let out = build_dir.join(package).join("out").join(subdir);
        fs::create_dir_all(&out).unwrap();
        let dll = out.join("opus.dll");
        fs::write(&dll, b"MZ").unwrap();
        dll
    }

    #[test]
    fn finds_dll_in_cmake_bin_directory() {
        let build = scratch("bin");
        let dll = place_dll(&build, "libopus_sys-0.3.3-abc", "bin");
        assert_eq!(newest_opus_dll(&build), Some(dll));
        let _ = fs::remove_dir_all(build);
    }

    #[test]
    fn finds_dll_in_lib_directory() {
        let build = scratch("lib");
        let dll = place_dll(&build, "libopus_sys-0.3.3-abc", "lib");
        assert_eq!(newest_opus_dll(&build), Some(dll));
        let _ = fs::remove_dir_all(build);
    }

    #[test]
    fn prefers_the_newest_dll_across_layouts() {
        let build = scratch("newest");
        let old = place_dll(&build, "libopus_sys-old", "lib");
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        let new = place_dll(&build, "libopus_sys-new", "bin");
        assert_eq!(newest_opus_dll(&build), Some(new));
        let _ = fs::remove_dir_all(build);
    }

    #[test]
    fn returns_none_without_a_dll() {
        let build = scratch("none");
        fs::create_dir_all(build.join("libopus_sys-0.3.3-abc").join("out").join("bin")).unwrap();
        assert_eq!(newest_opus_dll(&build), None);
        let _ = fs::remove_dir_all(build);
    }
}
