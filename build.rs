use std::env;
use std::path::{Path, PathBuf};

const ENGINE_SOURCES: &[&str] = &[
    "config.cpp",
    "memstore.cpp",
    "evict.cpp",
    "stream.cpp",
    "registry.cpp",
    "status.cpp",
    "link.cpp",
    "persist.cpp",
    "life.cpp",
    "alerts.cpp",
    "runtime.cpp",
    "engine_ffi.cpp",
    "engine_ffi_config.cpp",
    "trackers.cpp",
    "announce.cpp",
    "sources.cpp",
    "lt_plugin.cpp",
    "metadata_peek.cpp",
];

fn lt_prefix() -> PathBuf {
    for var in ["BITLUMEN_LT_PREFIX", "LT_PREFIX"] {
        if let Ok(p) = env::var(var) {
            let trimmed = p.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
    }
    PathBuf::from("/opt/lt")
}

fn compile_engine_core(
    engine_src_dir: &Path,
    lt_include: &Path,
    static_deps: bool,
    target_os: &str,
) {
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++20")
        .include(engine_src_dir)
        .include(lt_include);

    for inc_var in [
        "BITLUMEN_BOOST_INCLUDE_DIR",
        "BITLUMEN_NLOHMANN_INCLUDE_DIR",
    ] {
        if let Ok(inc) = env::var(inc_var) {
            let trimmed = inc.trim();
            if !trimmed.is_empty() {
                build.include(trimmed);
            }
        }
    }
    if target_os == "macos" {
        for fallback in ["/opt/homebrew/include", "/usr/local/include"] {
            if Path::new(fallback).is_dir() {
                build.include(fallback);
            }
        }
    }
    build
        .flag_if_supported("-Wall")
        .flag_if_supported("-Wextra")
        .define("BOOST_ASIO_ENABLE_CANCELIO", None)
        .define("BOOST_ASIO_NO_DEPRECATED", None)
        .define("TORRENT_NO_DEPRECATE", None)
        .define("TORRENT_USE_OPENSSL", None)
        .define("TORRENT_USE_LIBCRYPTO", None)
        .define("TORRENT_SSL_PEERS", None)
        .define("OPENSSL_NO_SSL2", None)
        .define("OPENSSL_NO_SSL3", None)
        .define("OPENSSL_NO_TLS1", None)
        .define("OPENSSL_NO_TLS1_1", None)
        .define("OPENSSL_NO_DTLS1", None);

    if static_deps && target_os != "macos" {
        // Static C++ stdlib is emitted explicitly via linker args below so libc remains dynamic.
        build.cpp_link_stdlib(None);
    }

    let mut watched: Vec<PathBuf> = std::fs::read_dir(engine_src_dir)
        .expect("read vendor/engine/src")
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| {
            matches!(
                p.extension().and_then(|s| s.to_str()),
                Some("h" | "hpp" | "cpp")
            )
        })
        .collect();
    watched.sort();
    for path in watched {
        println!("cargo:rerun-if-changed={}", path.display());
    }

    for file in ENGINE_SOURCES {
        build.file(engine_src_dir.join(file));
    }

    build.compile("engine_core");
}

fn add_openssl_search_path(default_candidates: &[&str]) {
    if let Ok(ssl_dir) = env::var("BITLUMEN_OPENSSL_LIB_DIR") {
        let trimmed = ssl_dir.trim();
        if !trimmed.is_empty() {
            println!("cargo:rustc-link-search=native={trimmed}");
            return;
        }
    }
    for candidate in default_candidates {
        if Path::new(candidate).join("libssl.a").is_file() {
            println!("cargo:rustc-link-search=native={candidate}");
            break;
        }
    }
}

fn add_compiler_lib_search_paths(cxx: &str, libs: &[&str]) {
    for lib in libs {
        if let Ok(out) = std::process::Command::new(cxx)
            .arg(format!("-print-file-name={lib}"))
            .output()
        {
            if out.status.success() {
                let raw = String::from_utf8_lossy(&out.stdout);
                let trimmed = raw.trim();
                if let Some(dir) = Path::new(trimmed)
                    .parent()
                    .filter(|_| Path::new(trimmed).is_file())
                {
                    println!("cargo:rustc-link-search=native={}", dir.display());
                }
            }
        }
    }
}

fn link_linux(static_deps: bool) {
    if static_deps {
        add_openssl_search_path(&[
            "/usr/lib/x86_64-linux-gnu",
            "/usr/lib/aarch64-linux-gnu",
            "/usr/lib",
        ]);
        println!("cargo:rustc-link-lib=static=ssl");
        println!("cargo:rustc-link-lib=static=crypto");

        let cxx = env::var("CXX").unwrap_or_else(|_| "c++".to_string());
        add_compiler_lib_search_paths(&cxx, &["libstdc++.a", "libgcc_eh.a", "libgcc.a"]);
        // Static stdc++/gcc_eh/gcc BEFORE rustc's `-Wl,-Bdynamic -lgcc_s` so
        // `--as-needed` drops libgcc_s.so.1 completely.
        println!("cargo:rustc-link-lib=static=stdc++");
        println!("cargo:rustc-link-lib=static:+whole-archive=gcc_eh");
        println!("cargo:rustc-link-lib=static=gcc");
    } else {
        println!("cargo:rustc-link-lib=ssl");
        println!("cargo:rustc-link-lib=crypto");
    }

    println!("cargo:rustc-link-lib=pthread");
    println!("cargo:rustc-link-lib=dl");
    println!("cargo:rustc-link-lib=m");
}

fn link_android() {
    add_openssl_search_path(&[]);
    println!("cargo:rustc-link-lib=static=ssl");
    println!("cargo:rustc-link-lib=static=crypto");
    println!("cargo:rustc-link-lib=static=c++_static");
    println!("cargo:rustc-link-lib=static=c++abi");
    println!("cargo:rustc-link-lib=m");
    println!("cargo:rustc-link-lib=dl");
    println!("cargo:rustc-link-lib=log");
    println!("cargo:rustc-cdylib-link-arg=-Wl,-z,max-page-size=16384");
}

fn link_windows(manifest_dir: &Path) {
    add_openssl_search_path(&[]);
    println!("cargo:rustc-link-lib=static=ssl");
    println!("cargo:rustc-link-lib=static=crypto");

    let cxx = env::var("CXX_x86_64_pc_windows_gnu")
        .or_else(|_| env::var("CXX"))
        .unwrap_or_else(|_| "x86_64-w64-mingw32-g++-posix".to_string());
    add_compiler_lib_search_paths(
        &cxx,
        &["libstdc++.a", "libgcc_eh.a", "libgcc.a", "libwinpthread.a"],
    );
    println!("cargo:rustc-link-lib=static=stdc++");
    println!("cargo:rustc-link-lib=static=gcc_eh");
    println!("cargo:rustc-link-lib=static=gcc");
    println!("cargo:rustc-link-lib=static=winpthread");

    for syslib in [
        "ws2_32", "iphlpapi", "crypt32", "mswsock", "bcrypt", "advapi32", "userenv", "shell32",
        "gdi32",
    ] {
        println!("cargo:rustc-link-lib={syslib}");
    }

    let res_path = manifest_dir.join("scripts/bitlumen.res");
    println!("cargo:rerun-if-changed={}", res_path.display());
    if res_path.is_file() {
        println!("cargo:rustc-link-arg-bins={}", res_path.display());
    }
}

fn link_macos(static_deps: bool) {
    add_openssl_search_path(&[
        "/opt/homebrew/opt/openssl@3/lib",
        "/usr/local/opt/openssl@3/lib",
    ]);
    if static_deps {
        println!("cargo:rustc-link-lib=static=ssl");
        println!("cargo:rustc-link-lib=static=crypto");
    } else {
        println!("cargo:rustc-link-lib=ssl");
        println!("cargo:rustc-link-lib=crypto");
    }
    println!("cargo:rustc-link-lib=c++");
    println!("cargo:rustc-link-lib=framework=CoreFoundation");
    println!("cargo:rustc-link-lib=framework=Security");
    println!("cargo:rustc-link-lib=framework=SystemConfiguration");
}

fn main() {
    for var in [
        "BITLUMEN_LT_PREFIX",
        "LT_PREFIX",
        "BITLUMEN_STATIC_DEPS",
        "BITLUMEN_OPENSSL_LIB_DIR",
        "BITLUMEN_BOOST_INCLUDE_DIR",
        "BITLUMEN_NLOHMANN_INCLUDE_DIR",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }

    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set"));
    let engine_src_dir = manifest_dir.join("vendor/engine/src");
    let prefix = lt_prefix();
    let lt_include = prefix.join("include");
    let lt_lib = prefix.join("lib");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_else(|_| "linux".to_string());
    let static_deps =
        env::var("BITLUMEN_STATIC_DEPS").as_deref() == Ok("1") || target_os != "linux";

    compile_engine_core(&engine_src_dir, &lt_include, static_deps, &target_os);

    println!("cargo:rustc-link-search=native={}", lt_lib.display());
    println!("cargo:rustc-link-lib=static=torrent-rasterbar");

    match target_os.as_str() {
        "android" => link_android(),
        "windows" => link_windows(&manifest_dir),
        "macos" => link_macos(static_deps),
        _ => link_linux(static_deps),
    }
}
