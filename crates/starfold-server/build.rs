/// What starfold's patches add to x264.h, and the cfg for the code that needs it.
const X264_PATCHES: [(&str, &str); 5] = [
    ("scroll_rows", "x264_scroll_hints"),
    ("kept_pts", "x264_kept_refs"),
    ("b_mb_info_true_qp", "x264_true_qp"),
    ("mb_qp", "x264_coded_qp"),
    ("mb_info_max_bytes", "x264_held"),
];

fn main() {
    for (_, cfg) in X264_PATCHES {
        println!("cargo:rustc-check-cfg=cfg({cfg})");
    }
    let target = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=DOCS_RS");
    if docs_rs() {
        web(&out);
        return;
    }
    let x264 = if target == "windows" {
        windows_libs()
    } else {
        unix_libs(&target)
    };
    #[cfg(feature = "x264")]
    x264_bindings(&x264.expect("x264"), &out);
    #[cfg(not(feature = "x264"))]
    let _ = x264;
    web(&out);
}

/// x264's include paths, with the `x264` feature.
type X264 = Option<Vec<std::path::PathBuf>>;

#[cfg(feature = "x264")]
fn x264_bindings(include_paths: &[std::path::PathBuf], out: &std::path::Path) {
    let mut b = bindgen::Builder::default()
        .header_contents("wrap.h", "#include <stdint.h>\n#include <x264.h>\n")
        .allowlist_function("x264_.*")
        .allowlist_type("x264_.*")
        .allowlist_var("X264_.*")
        .layout_tests(false);
    let mut patched = false;
    for p in include_paths {
        b = b.clang_arg(format!("-I{}", p.display()));
        for header in [p.join("x264.h"), p.join("x264_config.h")] {
            if header.exists() {
                println!("cargo:rerun-if-changed={}", header.display());
                patched |= std::fs::read_to_string(&header)
                    .is_ok_and(|h| h.contains("modified by the starfold project"));
            }
        }
    }
    let mut code = b.generate().expect("bindgen x264").to_string();
    // Whole names: without rustfmt bindgen puts spaces between all tokens.
    let words = || code.split(|c: char| !(c.is_alphanumeric() || c == '_'));
    for (name, cfg) in X264_PATCHES {
        if words().any(|w| w == name) {
            println!("cargo:rustc-cfg={cfg}");
        } else if patched {
            panic!("x264 has other patches than third_party/x264: no {name} in x264.h");
        }
    }
    // x264.h renames x264_encoder_open after the library's build number (a macro
    // bindgen can't follow); alias whichever version this x264 has.
    let open = words()
        .find(|w| {
            w.strip_prefix("x264_encoder_open_")
                .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
        })
        .expect("x264_encoder_open_<build> in x264.h")
        .to_string();
    code.push_str(&format!("\npub use {open} as x264_encoder_open;\n"));
    std::fs::write(out.join("x264.rs"), code).unwrap();
}

/// The bench's software encoders this build has: linked, with their bindings in OUT_DIR.
#[cfg(feature = "sw-arm")]
fn arm_libs() -> Vec<pkg_config::Library> {
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let arms = [
        (
            cfg!(feature = "libvpx"),
            "vpx",
            "#include <vpx/vpx_encoder.h>\n#include <vpx/vp8cx.h>\nstatic const int STARFOLD_VPX_ABI = VPX_ENCODER_ABI_VERSION;\n",
            "(vpx|vp8|vp9|VPX|VP8|VP9|STARFOLD).*",
        ),
        (
            cfg!(feature = "svt-av1"),
            "SvtAv1Enc",
            "#include <EbSvtAv1Enc.h>\n",
            "(svt|Svt|Eb|EB|PredStructure|PrivDataType).*",
        ),
        (
            cfg!(feature = "kvazaar"),
            "kvazaar",
            "#include <kvazaar.h>\n",
            "(kvz|KVZ).*",
        ),
        (
            cfg!(feature = "x265"),
            "x265",
            "#include <stdint.h>\n#include <x265.h>\n",
            "(x265|X265).*",
        ),
    ];
    arms.into_iter()
        .filter(|a| a.0)
        .map(|(_, name, header, allow)| {
            let lib = pkg_config::probe_library(name).unwrap_or_else(|e| panic!("{name}: {e}"));
            let mut b = bindgen::Builder::default()
                .header_contents("wrap.h", header)
                .allowlist_function(allow)
                .allowlist_type(allow)
                .allowlist_var(allow)
                .layout_tests(false);
            for p in &lib.include_paths {
                b = b.clang_arg(format!("-I{}", p.display()));
            }
            let mut code = b.generate().expect("bindgen").to_string();
            // x265.h renames x265_api_get after the library's build number, as x264.h does.
            if let Some(get) = code
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .find(|w| {
                    w.strip_prefix("x265_api_get_")
                        .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
                })
            {
                code.push_str(&format!("\npub use {get} as x265_api_get;\n"));
            }
            std::fs::write(out.join(format!("{name}.rs")), code).unwrap();
            lib
        })
        .collect()
}

#[cfg(not(feature = "sw-arm"))]
fn arm_libs() -> Vec<pkg_config::Library> {
    Vec::new()
}

/// x264 (with the feature), libyuv, Opus and PulseAudio from pkg-config.
fn unix_libs(target: &str) -> X264 {
    let pinned = cfg!(feature = "x264").then(x264_archive).flatten();
    let x264 = (cfg!(feature = "x264") && pinned.is_none())
        .then(|| pkg_config::probe_library("x264").expect("x264"));
    let arms = arm_libs();
    // macOS captures NV12 (no libyuv) and gets audio from ScreenCaptureKit (no PulseAudio).
    let libs: &[&str] = if target == "macos" {
        &["opus"]
    } else {
        &["libyuv", "opus", "libpulse"]
    };
    let others: Vec<_> = libs
        .iter()
        .filter_map(|&l| match pkg_config::probe_library(l) {
            // libyuv's CMake install writes no libyuv.pc, so Arch's and Debian's packages
            // have none: link it from the default library path.
            Err(_) if l == "libyuv" => {
                println!("cargo:rustc-link-lib=yuv");
                None
            }
            lib => Some(lib.expect(l)),
        })
        .collect();
    // Embed library dirs so the binary runs outside the build shell. The link args only
    // reach starfold's own binary, so programs that embed it get the dirs as DEP_STARFOLD_RPATH.
    let dirs: Vec<_> = x264
        .iter()
        .chain(others.iter())
        .chain(arms.iter())
        .flat_map(|lib| &lib.link_paths)
        .collect();
    for p in &dirs {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", p.display());
    }
    let rpath = std::env::join_paths(&dirs).expect("library dirs");
    println!("cargo:rpath={}", rpath.to_string_lossy());
    pinned.or_else(|| x264.map(|l| l.include_paths))
}

/// With STARFOLD_X264_LIB set to a static `libx264.a`, x264 is linked from exactly that file,
/// not looked up by name, and its headers come from the `include` directory beside its `lib`
/// directory. The archive's resolved path is written to OUT_DIR/x264-linked, so a release build
/// can check the archive it linked against the one it attaches the source of.
fn x264_archive() -> Option<Vec<std::path::PathBuf>> {
    println!("cargo:rerun-if-env-changed=STARFOLD_X264_LIB");
    let marker = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("x264-linked");
    let Some(lib) = std::env::var_os("STARFOLD_X264_LIB") else {
        if let Err(e) = std::fs::remove_file(&marker) {
            assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
        }
        return None;
    };
    let lib = std::path::Path::new(&lib)
        .canonicalize()
        .unwrap_or_else(|e| panic!("STARFOLD_X264_LIB={lib:?}: {e}"));
    assert!(
        lib.is_file(),
        "STARFOLD_X264_LIB={} is not a file",
        lib.display()
    );
    println!("cargo:rerun-if-changed={}", lib.display());
    println!("cargo:rustc-link-arg={}", lib.display());
    if std::env::var("CARGO_CFG_TARGET_OS").unwrap() == "linux" {
        println!("cargo:rustc-link-arg=-lm");
    }
    std::fs::write(marker, lib.to_string_lossy().as_bytes()).unwrap();
    let include = lib
        .parent()
        .and_then(|dir| dir.parent())
        .expect("STARFOLD_X264_LIB is in a lib directory")
        .join("include");
    Some(vec![include])
}

/// x264 (with the feature), libyuv and Opus from vcpkg (`vcpkg install x264 libyuv opus`;
/// triplet from VCPKGRS_TRIPLET, e.g. x64-windows-static-md for a self-contained
/// starfold.exe). Capture, audio and input use system DLLs.
fn windows_libs() -> X264 {
    // libaom builds from its submodule on every target; the other arms come from pkg-config.
    if cfg!(any(
        feature = "libvpx",
        feature = "svt-av1",
        feature = "kvazaar",
        feature = "x265"
    )) {
        panic!("the bench's pkg-config encoders (libvpx, svt-av1, kvazaar, x265) build on Linux and macOS only");
    }
    let x264 = cfg!(feature = "x264").then(|| {
        vcpkg::Config::new()
            .find_package("x264")
            .expect("x264 from vcpkg")
            .include_paths
    });
    for lib in ["libyuv", "opus"] {
        vcpkg::Config::new()
            .find_package(lib)
            .unwrap_or_else(|e| panic!("{lib} from vcpkg: {e}"));
    }
    println!("cargo:rerun-if-env-changed=VCPKGRS_TRIPLET");
    x264
}

/// The web client the server embeds, gathered in OUT_DIR/web. In the repository: packages/web's
/// page, icon, font and dav1d.wasm, and its TypeScript bundled with esbuild (on PATH, or
/// ESBUILD; shell.nix and default.nix provide it). A published crate has no packages/web: it
/// carries the same files in web/, taken from a repository build when it was packaged
/// (.github/release/stage-crate-web.sh), so building it needs no esbuild. A repository build
/// never reads web/, staged or not.
const WEB: &str = "../../packages/web";
const STAGED: &str = "web";
const STATIC: [&str; 4] = [
    "index.html",
    "favicon.ico",
    "inter.woff2",
    "dav1d/dav1d.wasm",
];
const BUNDLED: [&str; 5] = ["client.js", "worker.js", "dav1d.js", "audio.js", "mic.js"];

fn web(out: &std::path::Path) {
    let dir = out.join("web");
    std::fs::create_dir_all(&dir).expect("create OUT_DIR/web");
    let copy = |from: std::path::PathBuf| {
        let to = dir.join(from.file_name().expect("a file name"));
        std::fs::copy(&from, &to)
            .unwrap_or_else(|e| panic!("copy {} to {}: {e}", from.display(), to.display()));
    };
    let web = std::path::Path::new(WEB);
    // A crate cargo packaged (it writes .cargo_vcs_info.json) always reads its own web/, even
    // when vendored somewhere that has a packages/web two levels up.
    let packaged = std::path::Path::new(".cargo_vcs_info.json").is_file();
    if !packaged && web.join("src").is_dir() {
        for f in STATIC {
            copy(web.join(f));
            println!("cargo:rerun-if-changed={WEB}/{f}");
        }
        if docs_rs() {
            for f in BUNDLED {
                std::fs::write(dir.join(f), "").expect("write an empty bundle");
            }
        } else {
            bundle_web(&dir);
        }
    } else {
        let staged = std::path::Path::new(STAGED);
        let names = STATIC.iter().map(|f| f.rsplit('/').next().unwrap());
        for f in names.chain(BUNDLED) {
            if !staged.join(f).is_file() {
                panic!(
                    "{STAGED}/{f} is missing: a build outside the repository needs the web client \
                     staged into {STAGED}/ (.github/release/stage-crate-web.sh)"
                );
            }
            copy(staged.join(f));
        }
        println!("cargo:rerun-if-changed={STAGED}");
    }
    gzip(&dir, &out.join("gzip"));
}

/// The scripts and dav1d.wasm gzipped, for browsers that take it (server.rs). The page itself is
/// compressed when the server starts, with its title.
fn gzip(web: &std::path::Path, to: &std::path::Path) {
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;
    std::fs::create_dir_all(to).expect("create OUT_DIR/gzip");
    for f in BUNDLED.iter().chain(&["dav1d.wasm"]) {
        let body = std::fs::read(web.join(f)).expect("read a web file");
        let mut gz = GzEncoder::new(Vec::new(), Compression::best());
        gz.write_all(&body).expect("compress a web file");
        let gz = gz.finish().expect("compress a web file");
        std::fs::write(to.join(f), gz).expect("write a compressed web file");
    }
}

/// docs.rs builds without network, esbuild, cmake or the native libraries; it reads only the API.
fn docs_rs() -> bool {
    std::env::var_os("DOCS_RS").is_some()
}

/// Bundles packages/web/src into `dir`.
fn bundle_web(dir: &std::path::Path) {
    // npm installs esbuild on Windows as a .cmd shim.
    let default = if cfg!(windows) {
        "esbuild.cmd"
    } else {
        "esbuild"
    };
    let esbuild = std::env::var("ESBUILD").unwrap_or_else(|_| default.into());
    let status = std::process::Command::new(&esbuild)
        .args([
            "client=src/client/main.ts",
            "worker=src/worker.ts",
            "dav1d=src/dav1d/index.ts",
            "audio=src/worklets/audio.ts",
            "mic=src/worklets/mic.ts",
            "--bundle",
            "--format=iife",
            "--target=es2022",
            "--minify",
            "--log-level=warning",
        ])
        .arg(format!("--outdir={}", dir.display()))
        .current_dir(WEB)
        .status()
        .unwrap_or_else(|e| {
            panic!(
                "running {esbuild} to bundle {WEB}/src failed ({e}); use nix-shell, or set ESBUILD"
            )
        });
    assert!(status.success(), "esbuild failed to bundle {WEB}/src");
    println!("cargo:rerun-if-changed={WEB}/src");
    println!("cargo:rerun-if-env-changed=ESBUILD");
}
