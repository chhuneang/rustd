use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=DUCKDB_LIB_DIR");
    println!("cargo:rerun-if-env-changed=DEP_DUCKDB_INCLUDE");

    // Stage duckdb.dll only on non-GNU Windows targets when not building with `bundled`.
    let is_windows = env::var_os("CARGO_CFG_WINDOWS").is_some();
    let is_gnu = env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|v| v == "gnu");
    let is_bundled = env::var_os("CARGO_FEATURE_BUNDLED").is_some();
    if is_windows && is_gnu {
        // GNU ld.bfd cannot merge multiple Rust `raw-dylib` import descriptors for the same DLL
        // (e.g. `kernel32.dll` across `libloading` and `parking_lot_core`), leaving unpatched IAT
        // entries in release binaries. Direct GCC to use Rust's bundled `ld.lld`.
        if let (Ok(rustc), Ok(target)) = (env::var("RUSTC"), env::var("TARGET")) {
            if let Ok(out) = std::process::Command::new(rustc)
                .args(["--print", "sysroot"])
                .output()
            {
                if out.status.success() {
                    let sysroot = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    let gcc_ld = Path::new(&sysroot)
                        .join("lib")
                        .join("rustlib")
                        .join(&target)
                        .join("bin")
                        .join("gcc-ld");
                    if gcc_ld.join("ld.lld.exe").is_file() {
                        println!("cargo:rustc-link-arg=-B{}", gcc_ld.display());
                        println!("cargo:rustc-link-arg=-fuse-ld=lld");
                        println!("cargo:rustc-link-arg=-fno-use-linker-plugin");
                    }
                }
            }
        }
        return;
    }
    if !is_windows || is_bundled {
        return;
    }

    let Ok(out_dir_str) = env::var("OUT_DIR") else {
        return;
    };
    let out_dir = PathBuf::from(out_dir_str);
    // Support both classic `target/<profile>/build/<pkg>-<hash>/out`
    // and Cargo 1.100+ `target/<profile>/build/<pkg>/<hash>/out`.
    let Some(profile_dir) = out_dir
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
    else {
        return;
    };

    let Some(src_dll) = find_duckdb_dll(&profile_dir) else {
        println!("cargo:warning=build.rs could not locate duckdb.dll to stage beside executable");
        return;
    };

    let dest_dll = profile_dir.join("duckdb.dll");
    if should_copy(&src_dll, &dest_dll) {
        if let Err(e) = fs::copy(&src_dll, &dest_dll) {
            println!(
                "cargo:warning=Failed copying {} to {}: {e}",
                src_dll.display(),
                dest_dll.display()
            );
        }
    }
}

fn find_duckdb_dll(profile_dir: &Path) -> Option<PathBuf> {
    // 1. Direct DEP_DUCKDB_INCLUDE emitted by libduckdb-sys when download-lib or DUCKDB_LIB_DIR is used
    if let Ok(inc_dir) = env::var("DEP_DUCKDB_INCLUDE") {
        let cand = Path::new(&inc_dir).join("duckdb.dll");
        if cand.is_file() {
            return Some(cand);
        }
    }

    // 2. Explicit DUCKDB_LIB_DIR
    if let Ok(lib_dir) = env::var("DUCKDB_LIB_DIR") {
        let cand = Path::new(&lib_dir).join("duckdb.dll");
        if cand.is_file() {
            return Some(cand);
        }
    }

    // 3. Fallback: <profile_dir>/build/libduckdb-sys-*/out/duckdb.dll (classic)
    //    or <profile_dir>/build/libduckdb-sys/*/out/duckdb.dll (Cargo 1.100+)
    let build_dir = profile_dir.join("build");
    if let Ok(entries) = fs::read_dir(&build_dir) {
        let mut best: Option<(SystemTime, PathBuf)> = None;
        let mut consider = |cand: PathBuf| {
            if cand.is_file() {
                let mtime = fs::metadata(&cand)
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
                    best = Some((mtime, cand));
                }
            }
        };
        for entry in entries.flatten() {
            let name_str = entry.file_name().to_string_lossy().into_owned();
            if name_str.starts_with("libduckdb-sys-") {
                consider(entry.path().join("out").join("duckdb.dll"));
            } else if name_str == "libduckdb-sys" {
                if let Ok(sub_entries) = fs::read_dir(entry.path()) {
                    for sub in sub_entries.flatten() {
                        consider(sub.path().join("out").join("duckdb.dll"));
                    }
                }
            }
        }
        if let Some((_, path)) = best {
            return Some(path);
        }
    }

    None
}

fn should_copy(src: &Path, dst: &Path) -> bool {
    let Ok(src_meta) = fs::metadata(src) else {
        return false;
    };
    let Ok(dst_meta) = fs::metadata(dst) else {
        return true;
    };
    if src_meta.len() != dst_meta.len() {
        return true;
    }
    match (src_meta.modified(), dst_meta.modified()) {
        (Ok(sm), Ok(dm)) => sm != dm,
        _ => true,
    }
}
