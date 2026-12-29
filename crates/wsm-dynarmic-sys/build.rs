use std::path::{Path, PathBuf};

fn find_vs_ninja() -> Option<PathBuf> {
    let candidates = [
        r"C:\Program Files (x86)\Microsoft Visual Studio\2026\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe",
        r"C:\Program Files\Microsoft Visual Studio\2026\Community\Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe",
        r"C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe",
        r"C:\Program Files\Microsoft Visual Studio\2022\Community\Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe",
        r"C:\Program Files\Microsoft Visual Studio\2022\Enterprise\Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe",
    ];
    for c in candidates {
        let p = Path::new(c);
        if p.exists() {
            return Some(p.to_path_buf());
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=CMakeLists.txt");
    println!("cargo:rerun-if-changed=block_cache.cmake");
    println!("cargo:rerun-if-changed=counted_links.cmake");
    println!("cargo:rerun-if-changed=cpp/block_cache.inc");
    println!("cargo:rerun-if-changed=cpp/block_capture.h");
    println!("cargo:rerun-if-changed=../../vendor/dynarmic/externals/xbyak/xbyak/xbyak.h");
    println!("cargo:rerun-if-changed=cpp/wsm_dynarmic.h");
    println!("cargo:rerun-if-changed=cpp/wsm_dynarmic.cpp");
    println!("cargo:rerun-if-changed=boost_shim/boost/variant.hpp");
    println!("cargo:rerun-if-changed=boost_shim/boost/icl/interval_set.hpp");
    println!("cargo:rerun-if-changed=../../vendor/dynarmic/CMakeLists.txt");
    println!("cargo:rerun-if-changed=../../vendor/dynarmic/src");

    let mut cfg = cmake::Config::new(".");
    cfg.define(
        "MIMALLOC_INCLUDE_DIR",
        std::env::var_os("DEP_MIMALLOC_INCLUDE_DIR").expect("libmimalloc-sys header directory"),
    );
    cfg.profile("Release");
    if cfg!(windows) {
        if let Some(ninja) = find_vs_ninja() {
            cfg.generator("Ninja");
            cfg.define("CMAKE_MAKE_PROGRAM", ninja);
        } else {
            cfg.generator("NMake Makefiles");
        }
        // Use cl.exe explicitly so CMake does not need full Visual Studio IDE registry entries
        cfg.define("CMAKE_C_COMPILER", "cl");
        cfg.define("CMAKE_CXX_COMPILER", "cl");
    }

    let dst = cfg.build();

    let lib_dir = PathBuf::from(&dst).join("lib");
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static=wsm_dynarmic_bridge");
    println!("cargo:rustc-link-lib=static=dynarmic");
    println!("cargo:rustc-link-lib=static=fmt");
    println!("cargo:rustc-link-lib=static=mcl");
    println!("cargo:rustc-link-lib=static=Zydis");
    println!("cargo:rustc-link-lib=static=Zycore");
}
