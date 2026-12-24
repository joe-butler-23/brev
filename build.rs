use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn pkg_config(flag: &str, pkg: &str, prefix: &str) -> Option<PathBuf> {
    let out = Command::new("pkg-config").args([flag, pkg]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    s.split_whitespace()
        .find_map(|tok| tok.strip_prefix(prefix))
        .map(PathBuf::from)
        .filter(|p| p.exists())
}

/// Dev-only fallback when running bare `cargo build` outside `nix-shell`:
/// queries the active booted `/run/current-system` closure via `ldd` rather than sorting `/nix/store` hashes.
fn booted_system_lib(soname: &str) -> Option<(PathBuf, String)> {
    for bin in ["/run/current-system/sw/bin/Hyprland", "/run/current-system/sw/bin/kitty"] {
        let Ok(real) = fs::canonicalize(bin) else { continue };
        let fname = real.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let wrapped = real.with_file_name(format!(".{fname}-wrapped"));
        let elf = if wrapped.is_file() { wrapped } else { real };
        let out = Command::new("ldd").arg(&elf).output().ok()?;
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if line.contains(soname)
                && let Some((_, rhs)) = line.split_once("=>")
                && let Some(p_str) = rhs.split_whitespace().next()
            {
                let p = PathBuf::from(p_str);
                let dir = p.parent()?.to_path_buf();
                let store_name = dir.parent()?.file_name()?.to_str()?.to_owned();
                return Some((dir, store_name));
            }
        }
    }
    None
}

fn matching_dev_inc(store_pkg_ver: &str, sub: &str) -> Option<PathBuf> {
    let suffix = store_pkg_ver.split_once('-').map(|(_, rest)| rest)?;
    let want = format!("-{suffix}-dev");
    fs::read_dir("/nix/store")
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|s| s.ends_with(&want)))
        .map(|p| p.join("include").join(sub))
        .filter(|inc| inc.is_dir())
}

fn main() {
    println!("cargo:rerun-if-changed=src/os_shim.c");
    println!("cargo:rerun-if-env-changed=BREV_SANITIZE");
    println!("cargo:rerun-if-env-changed=BREV_NIX_BUILD");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");

    let nix_strict = env::var_os("BREV_NIX_BUILD").is_some();

    let xkb_lib = env::var_os("BREV_XKB_LIBDIR")
        .map(PathBuf::from)
        .or_else(|| pkg_config("--libs-only-L", "xkbcommon", "-L"))
        .or_else(|| (!nix_strict).then(|| booted_system_lib("libxkbcommon.so.0").map(|(d, _)| d)).flatten());

    let fc_lib = env::var_os("BREV_FC_LIBDIR")
        .map(PathBuf::from)
        .or_else(|| pkg_config("--libs-only-L", "fontconfig", "-L"))
        .or_else(|| (!nix_strict).then(|| booted_system_lib("libfontconfig.so.1").map(|(d, _)| d)).flatten());

    let (ft_lib, ft_pkg) = env::var_os("BREV_FT_LIBDIR")
        .map(|d| (Some(PathBuf::from(d)), None))
        .or_else(|| pkg_config("--libs-only-L", "freetype2", "-L").map(|d| (Some(d), None)))
        .unwrap_or_else(|| {
            if nix_strict {
                panic!("pkg-config failed to locate freetype2 under BREV_NIX_BUILD=1");
            }
            match booted_system_lib("libfreetype.so.6") {
                Some((d, pkg)) => (Some(d), Some(pkg)),
                None => (None, None),
            }
        });

    let ft_inc = env::var_os("BREV_FT_INCDIR")
        .map(PathBuf::from)
        .or_else(|| pkg_config("--cflags-only-I", "freetype2", "-I"))
        .or_else(|| ft_pkg.as_deref().and_then(|pkg| matching_dev_inc(pkg, "freetype2")))
        .unwrap_or_else(|| PathBuf::from("/usr/include/freetype2"));
    assert!(Path::new(&ft_inc).join("ft2build.h").is_file(), "ft2build.h not found in {}", ft_inc.display());

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let obj = out_dir.join("os_shim.o");
    let lib = out_dir.join("libos_shim.a");

    let sanitize = env::var_os("BREV_SANITIZE").is_some();
    let mut cc = Command::new("cc");
    cc.args(["-std=c11", "-D_GNU_SOURCE", "-O2", "-Wall", "-Wextra", "-Werror", "-fPIC"])
        .arg(format!("-I{}", ft_inc.display()));
    if sanitize {
        cc.args(["-fsanitize=address,undefined", "-fno-omit-frame-pointer", "-g"]);
    }
    let st = cc.args(["-c", "src/os_shim.c", "-o"]).arg(&obj).status().expect("failed to run cc");
    assert!(st.success(), "os_shim.c compilation failed");

    let st = Command::new("ar").arg("crs").arg(&lib).arg(&obj).status().expect("failed to run ar");
    assert!(st.success(), "ar failed");

    if sanitize {
        if let Ok(out) = Command::new("cc").arg("--print-file-name=libasan.so").output()
            && let Some(dir) = Path::new(String::from_utf8_lossy(&out.stdout).trim()).parent()
            && dir.is_dir()
        {
            println!("cargo:rustc-link-search=native={}", dir.display());
            println!("cargo:rustc-link-arg=-Wl,-rpath,{}", dir.display());
        }
        println!("cargo:rustc-link-lib=dylib=asan");
        println!("cargo:rustc-link-lib=dylib=ubsan");
    }
    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=os_shim");
    println!("cargo:rustc-link-lib=dylib=xkbcommon");
    println!("cargo:rustc-link-lib=dylib=dl");

    let mut rpaths = Vec::new();
    if let Some(d) = xkb_lib {
        println!("cargo:rustc-link-search=native={}", d.display());
        rpaths.push(d.display().to_string());
    }
    if let Some(d) = ft_lib {
        rpaths.push(d.display().to_string());
    }
    if let Some(d) = fc_lib {
        rpaths.push(d.display().to_string());
    }
    if !rpaths.is_empty() {
        println!("cargo:rustc-link-arg=-Wl,--disable-new-dtags,-rpath,{}", rpaths.join(":"));
    }
}
