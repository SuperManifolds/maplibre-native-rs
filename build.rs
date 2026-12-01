//! File for defining how we download and link against `MapLibre Native`.
//! Set `MLN_CORE_LIBRARY_PATH` and `MLN_CORE_LIBRARY_HEADERS_PATH` environment variables to use a local version of maplibre
//!
//! If you don't use the AMALGAM library define the env variable `MLN_CORE_LIBRARY_NO_AMALGAM` (value does not matter).
//! In this case all dependent libraries get linked manually
//!
//! IMPORTANT: The library path must point to the amalgam library which contains all the dependent libraries if `MLN_CORE_LIBRARY_NO_AMALGAM` is not set!
//!
//! Set `MLN_CMAKE_CXX_LAUNCHER` to forward a compiler launcher (e.g. `ccache`/`sccache`) to `CMAKE_CXX_COMPILER_LAUNCHER` when building from source.
//!
//! Required libraries:
//! Fedora:
//!     - `sudo dnf install libicu-devel libglslang-devel spirv-tools-devel libpng-devel libjpeg-turbo-devel libuv-devel libwebp-devel`
//! Ubuntu:
//!     - `sudo apt install glslang-dev glslang-tools libicu-dev libpng-dev libjpeg-turbo8-dev libuv1-dev libwebp-dev ccache`
//!
//! To build the amalgam library [armerge](https://github.com/tux3/armerge) is required:
//!     - `cargo install armerge`
//!     - `sudo apt install llvm` llvm-objcopy required
use downloader::{Download, Downloader};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

// We can upstream once https://github.com/maplibre/maplibre-native/pull/4272 is merged
#[cfg(feature = "wgpu")]
const MLN_REPOSITORY_URL: &str = "https://github.com/Murmele/maplibre-native.git";
#[cfg(feature = "wgpu")]
const MLN_COMMIT: &str = "a41aff6a54e01bcd7047561a2e24c0e0de8e4aa3";
#[cfg(not(feature = "wgpu"))]
const MLN_REPOSITORY_URL: &str = "https://github.com/maplibre/maplibre-native.git";
#[cfg(not(feature = "wgpu"))]
const MLN_COMMIT: &str = "125fe6bc9854691dd428c513882d1e29fbc63fea";

const BRIDGE_RS: &str = "src/bridge.rs";
const BRIDGE_CPP_DIR: &str = "src/cpp";

const BRIDGE_INCLUDE_DIRS: &[&str] = &["src/cpp"];

const PRECOMPILED_VENDORED_INCLUDE_DIR: &str = "include";

/// Supported graphics rendering APIs.
#[derive(PartialEq, Eq, Clone, Copy)]
enum GraphicsApi {
    /// [Apple's Metal API](https://developer.apple.com/metal/) (macOS/iOS only)
    Metal,
    /// [OpenGL API](https://www.opengl.org/)
    OpenGl(OpenGlContext),
    /// [Vulkan API](https://www.vulkan.org/)
    Vulkan,
    /// [WGPU API](https://github.com/gfx-rs/wgpu)
    #[expect(clippy::upper_case_acronyms)]
    WGPU,
}

/// Whether to use a GLX context for Linux OpenGL.
fn with_glx() -> bool {
    env::var("CARGO_FEATURE_GLX").is_ok()
}

/// The OpenGL context/platform mbgl will use, derived from features and target OS.
#[derive(PartialEq, Eq, Clone, Copy)]
enum OpenGlContext {
    /// EGL
    Egl,
    /// GLX (Linux, requires X11)
    Glx,
    /// Native WGL (Windows).
    Wgl,
}

/// Resolves the OpenGL context for the given target OS.
///
/// Linux defaults to EGL. Explicit `glx` selects GLX through X11 for
/// compatibility with the previous Linux OpenGL path.
fn opengl_context(target_os: &str) -> OpenGlContext {
    match target_os {
        "linux" => {
            if with_glx() {
                OpenGlContext::Glx
            } else {
                OpenGlContext::Egl
            }
        }
        "windows" => OpenGlContext::Wgl,
        _ => panic!(
            "the OpenGL backend is currently supported only on Linux and Windows; use `metal` on macOS/iOS"
        ),
    }
}

/// Warns about (or rejects) redundant or unsupported feature combinations.
fn check_feature_combinations(target_os: &str, precompiled: bool) {
    // Precompiled cores ship one generic OpenGL amalgam, so the GLX/EGL context
    // choice (a source-build cmake option) cannot apply. Fail loudly instead of
    // silently ignoring `glx`.
    assert!(
        !(with_glx() && precompiled),
        "Feature 'glx' is not supported with precompiled cores (MLN_PRECOMPILE): the OpenGL context is fixed by the prebuilt artifact. Build from source to use GLX, or drop the 'glx' feature."
    );
    if with_glx() && target_os != "linux" {
        println!("cargo::warning=Feature 'glx' currently only affects Linux OpenGL builds.");
    }
}

impl GraphicsApi {
    /// Selects the rendering API based on enabled cargo features and platform.
    ///
    /// - If one feature is enabled, it is used.
    /// - If none are enabled, defaults to Metal on macOS/iOS, Vulkan elsewhere.
    /// - If multiple are enabled, falls back to OpenGL > Metal > Vulkan, with a warning.
    fn from_selected_features() -> Self {
        let with_metal = env::var("CARGO_FEATURE_METAL").is_ok();
        let with_vulkan = env::var("CARGO_FEATURE_VULKAN").is_ok();
        let with_opengl = env::var("CARGO_FEATURE_OPENGL").is_ok();
        let with_wgpu = env::var("CARGO_FEATURE_WGPU").is_ok();

        let target_os = env::var("CARGO_CFG_TARGET_OS").expect("CARGO_CFG_TARGET_OS not set");
        let is_macos = target_os == "ios" || target_os == "macos";

        match (with_metal, with_vulkan, with_opengl, with_wgpu) {
            (true, false, false, false) => Self::Metal,
            (false, true, false, false) => Self::Vulkan,
            (false, false, true, false) => Self::OpenGl(opengl_context(&target_os)),
            (false, false, false, true) => Self::WGPU,
            (false, false, false, false) => {
                if is_macos {
                    Self::Metal
                } else {
                    Self::Vulkan
                }
            }
            _ => {
                // Fallback with a warning. This only applies to (unsupported)
                // multi-backend builds and may change at any time.
                println!("cargo::warning=Features 'metal', 'vulkan', 'opengl', and 'wgpu' are mutually exclusive.");
                let default_choice = if with_opengl {
                    Self::OpenGl(opengl_context(&target_os))
                } else if with_wgpu {
                    Self::WGPU
                } else if is_macos {
                    Self::Metal
                } else {
                    Self::Vulkan
                };
                println!("cargo::warning=Using only '{default_choice}', but this default selection may change in future releases.");
                default_choice
            }
        }
    }
}
impl std::fmt::Display for GraphicsApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Metal => f.write_str("metal"),
            Self::OpenGl(_) => f.write_str("opengl"),
            Self::Vulkan => f.write_str("vulkan"),
            Self::WGPU => f.write_str("webgpu-wgpu"),
        }
    }
}

fn download_static(out_dir: &Path, revision: &str) -> (PathBuf, PathBuf) {
    let graphics_api = GraphicsApi::from_selected_features();

    let target = if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "amalgam-linux-arm64"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "amalgam-linux-x64"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "amalgam-macos-arm64"
    } else {
        panic!(
            "unsupported target: only linux and macos are currently supported by maplibre-native"
        );
    };

    let mut tasks = Vec::new();
    let lib_filename = format!("libmaplibre-native-core-{target}-{graphics_api}.a");
    let library_file = out_dir.join(&lib_filename);
    if !library_file.is_file() {
        let static_url = format!("https://github.com/maplibre/maplibre-native/releases/download/{revision}/{lib_filename}");
        println!("cargo:warning=Downloading precompiled maplibre-native core library from {static_url} into {}", out_dir.display());
        tasks.push(Download::new(&static_url));
    }

    let headers_file = out_dir.join("maplibre-native-headers.tar.gz");
    if !headers_file.is_file() {
        let headers_url = format!("https://github.com/maplibre/maplibre-native/releases/download/{revision}/maplibre-native-headers.tar.gz");
        println!("cargo:warning=Downloading headers for maplibre-native core library from {headers_url} into {}", out_dir.display());
        tasks.push(Download::new(&headers_url));
    }
    fs::create_dir_all(out_dir).expect("Failed to create output directory");
    let mut downloader = Downloader::builder()
        .download_folder(out_dir)
        .parallel_requests(
            u16::try_from(tasks.len()).expect("with the number of tasks, this cannot be exceeded"),
        )
        .build()
        .expect("Failed to create downloader");
    let downloads = downloader
        .download(&tasks)
        .expect("Failed to download maplibre-native static lib")
        .into_iter();
    for download in downloads {
        if let Err(err) = download {
            panic!("Unexpected error from downloader: {err}");
        }
    }

    (library_file, headers_file)
}

struct CargoTomlInformation {
    mln_release: String,
}

/// Reads `[package.metadata.mln].release` from the crate's `Cargo.toml`.
fn determine_cargo_toml_information() -> CargoTomlInformation {
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is not set"));
    let manifest_path = manifest_dir.join("Cargo.toml");
    println!("cargo:rerun-if-changed={}", manifest_path.display());

    let manifest_str = fs::read_to_string(&manifest_path).unwrap_or_else(|err| {
        panic!("Failed to read manifest at {}: {err}", manifest_path.display())
    });

    let manifest: toml::Value = toml::from_str(&manifest_str).unwrap_or_else(|err| {
        panic!("Failed to parse manifest as TOML at {}: {err}", manifest_path.display())
    });

    let mln_release = manifest
        .get("package")
        .and_then(|package| package.get("metadata"))
        .and_then(|metadata| metadata.get("mln"))
        .and_then(|mln| mln.get("release"))
        .and_then(toml::Value::as_str)
        .unwrap_or_else(|| {
            panic!(
                "Missing string key [package.metadata.mln].release in {}",
                manifest_path.display()
            )
        })
        .to_owned();

    CargoTomlInformation { mln_release }
}

/// Extracts the headers from the downloaded tarball
fn extract_headers(headers_from: &Path, headers_to: &Path) {
    println!(
        "cargo:warning=Extracting headers for maplibre-native core library from {} into {}",
        headers_from.display(),
        headers_to.display()
    );
    let headers_file = fs::File::open(headers_from).expect("Failed to open headers file");
    let mut tar = flate2::read::GzDecoder::new(headers_file);

    if !headers_to.is_dir() {
        fs::create_dir_all(headers_to).expect("Failed to create headers directory");
    }
    let mut archive = tar::Archive::new(&mut tar);
    archive.set_overwrite(true);
    archive.unpack(headers_to).expect("Failed to extract headers");
}

/// Get local directory or download maplibre-native into the `OUT_DIR`
///
/// Returns the path to the maplibre-native directory and the include directories.
fn resolve_mln_core() -> (PathBuf, Vec<PathBuf>) {
    let out_dir =
        PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is not set")).join("maplibre-native");
    let mln_release = determine_cargo_toml_information().mln_release;

    println!("cargo:rerun-if-env-changed=MLN_CORE_LIBRARY_PATH");
    println!("cargo:rerun-if-env-changed=MLN_CORE_LIBRARY_HEADERS_PATH");
    let (library_file, headers) = match (env::var_os("MLN_CORE_LIBRARY_PATH"), env::var_os("MLN_CORE_LIBRARY_HEADERS_PATH")) {
      (Some(library_path),Some(headers_path)) => {
        println!("cargo:warning=Local library and headers will be used");
        let _ = headers_path.clone().into_string().inspect(|s| println!("cargo:rerun-if-changed={s}"));
        let _ = library_path.clone().into_string().inspect(|s| println!("cargo:rerun-if-changed={s}"));
        (PathBuf::from(library_path), PathBuf::from(headers_path))
    },
      (Some(_), None) => panic!("MLN_CORE_LIBRARY_HEADERS_PATH is not set. To compile from a local library/headers, both MLN_CORE_LIBRARY_PATH and MLN_CORE_LIBRARY_HEADERS_PATH must be set."),
      (None, Some(_)) => panic!("MLN_CORE_LIBRARY_PATH is not set. To compile from a local library/headers, both MLN_CORE_LIBRARY_PATH and MLN_CORE_LIBRARY_HEADERS_PATH must be set."),
      // Default => to downloading the static library
    (None, None) => download_static(&out_dir, &mln_release),
     };
    assert!(
        library_file.is_file(),
        "The MLN library at {} must be a file. When building locally on Linux it is called libmbgl-core-amalgam.a",
        library_file.display()
    );
    if env::var_os("MLN_CORE_LIBRARY_HEADERS_PATH").is_some() {
        assert!(
            headers.is_file(),
            "The MLN headers at {} must be a gzip (tar.gz) file containing the headers. When building locally checkout <maplibre-native repository>/.github/workflows/core-release.yml commands how to create the header archive",
            headers.display()
        );
    } else {
        assert!(
            headers.is_file(),
            "The MLN headers at {} must be a gzip (tar.gz) file containing the headers.",
            headers.display()
        );
    }

    let extracted_path = out_dir.join("headers");
    extract_headers(&headers, &extracted_path);
    // Returning the downloaded file, bypassing CMakeLists.txt check
    let base = extracted_path.join("vendor").join("maplibre-native-base");
    let deps = base.join("deps");
    let include_dirs = vec![
        base.join("include"),
        deps.join("geometry.hpp").join("include"),
        deps.join("geojson.hpp").join("include"),
        deps.join("variant").join("include"),
        extracted_path.join("include"),
    ];
    (library_file, include_dirs)
}

/// Links the ICU, curl, libuv and image-codec libraries that maplibre-native's
/// Windows build resolves through the vendored vcpkg tree. The `vcpkg` crate reads
/// the install metadata and emits the correct MSVC import-lib names, search paths,
/// and transitive system dependencies.
#[cfg(windows)]
fn link_windows_vcpkg(maplibre_root: &Path) {
    let vcpkg_root = maplibre_root.join("platform").join("windows").join("vendor").join("vcpkg");
    env::set_var("VCPKG_ROOT", &vcpkg_root);
    // The custom triplet is named `x64-windows` (which the vcpkg crate treats as
    // dynamic) but actually builds static libs with a dynamic CRT. VCPKGRS_DYNAMIC
    // acknowledges the "dynamic" triplet so the crate links the libs; because they
    // are really static there are no DLLs to stage at run time.
    env::set_var("VCPKGRS_DYNAMIC", "1");
    let triplet = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64-windows",
        _ => "x64-windows",
    };
    for pkg in ["curl", "libuv", "libjpeg-turbo", "libpng", "libwebp", "icu"] {
        let mut cfg = vcpkg::Config::new();
        cfg.vcpkg_root(vcpkg_root.clone());
        cfg.target_triplet(triplet);
        if let Err(e) = cfg.find_package(pkg) {
            panic!(
                "vcpkg find_package({pkg}) triplet={triplet} root={}: {e}",
                vcpkg_root.display()
            );
        }
    }
}

#[cfg(not(windows))]
fn link_windows_vcpkg(_maplibre_root: &Path) {}

/// Discovers the vendored glslang/SPIRV component static libraries in the CMake
/// build tree and emits their directories and link names. maplibre builds these
/// from its `vendor/glslang` submodule as separate archives (`<name>.lib` on
/// Windows, `lib<name>.a` on Unix) rather than one library that bundles the
/// components, so each must be discovered and linked individually. Returns the
/// number of components linked (0 when the tree has none, e.g. precompiled).
///
/// The libraries are emitted in dependency order — a library appears before the
/// ones that satisfy its undefined symbols (`SPIRV` -> glslang core -> its
/// components) — so single-pass linkers (GNU ld/lld on Linux) resolve them
/// without a `--start-group`.
fn link_vendored_shader_libs(build_dir: &Path) -> usize {
    const SHADER_LIBS: &[&str] = &[
        "SPIRV",
        "glslang",
        "MachineIndependent",
        "GenericCodeGen",
        "OSDependent",
        "OGLCompiler",
        "SPVRemapper",
        "glslang-default-resource-limits",
        "SPIRV-Tools-opt",
        "SPIRV-Tools",
    ];
    let mut dirs: std::collections::HashMap<String, PathBuf> = std::collections::HashMap::new();
    for entry in walkdir::WalkDir::new(build_dir).into_iter().filter_map(Result::ok) {
        let path = entry.path();
        let Some(dir) = path.parent() else { continue };
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        // Component name: `<name>.lib` (Windows) or `lib<name>.a` (Unix).
        let name = match path.extension().and_then(|e| e.to_str()) {
            Some("lib") => stem.to_owned(),
            Some("a") => stem.strip_prefix("lib").unwrap_or(stem).to_owned(),
            _ => continue,
        };
        dirs.entry(name).or_insert_with(|| dir.to_path_buf());
    }
    let mut linked = 0;
    for lib in SHADER_LIBS {
        if let Some(dir) = dirs.get(*lib) {
            println!("cargo:rustc-link-search=native={}", dir.display());
            println!("cargo:rustc-link-lib={lib}");
            linked += 1;
        }
    }
    linked
}

/// Gather include directories and build the C++ bridge using `cxx_build`.
fn build_bridge(lib_name: &str, include_dirs: &[PathBuf], backend: GraphicsApi) {
    // println!("cargo:warning=Include_dirs: {:?}", include_dirs);
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let bridge_include_dirs: Vec<PathBuf> =
        BRIDGE_INCLUDE_DIRS.iter().map(|p| root.join(p)).collect();
    let mut build = cxx_build::bridge(BRIDGE_RS);
    build
        .includes(&bridge_include_dirs)
        .includes(include_dirs)
        // `.std()` picks the compiler-correct flag (`/std:c++20` on MSVC,
        // `-std=c++20` elsewhere); a bare `-std=` flag is dropped by MSVC,
        // leaving the bridge on C++14 where the mbgl headers' std::optional fails.
        .std("c++20")
        .warnings(true)
        // The bridge TU pulls in MapLibre Native's own headers, so `-Wall
        // -Wextra` surfaces warnings from third-party code whose exact set
        // differs across compilers (GCC vs Clang) and versions. Turning those
        // into errors is appropriate for this crate's own CI but breaks
        // downstream source builds on other toolchains, so it is opt-in.
        .warnings_into_errors(env::var_os("MLN_WARNINGS_AS_ERRORS").is_some());

    // Mirror the compile definitions maplibre-native's own CMake sets on Windows
    // so the bridge compiles the mbgl headers identically: expose M_PI from
    // <cmath>, suppress windows.h's min/max macros, keep ghc::filesystem's storage
    // type in sync with mbgl-core's ABI, and define WIN32 as the platform CMake does.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        build
            .define("_USE_MATH_DEFINES", None)
            .define("NOMINMAX", None)
            .define("GHC_WIN_DISABLE_WSTRING_STORAGE_TYPE", None)
            .define("WIN32", None);
    }

    // mbgl-core is always a Release build (see `config.profile`), so it is compiled
    // with NDEBUG. Its public headers change class layouts on NDEBUG (`RunLoop`
    // gains a thread-id member ahead of its `weakFactory`), so the bridge must
    // match. Otherwise its inline copies of those members read the wrong offsets;
    // GCC keeps the bridge's copies, and every actor message is silently dropped.
    build.define("NDEBUG", None);

    // `gfx::Backend::DefaultType` follows the backend macro, so the bridge defines
    // the same one mbgl-core's cmake does.
    if matches!(backend, GraphicsApi::Metal) {
        build.define("MLN_RENDER_BACKEND_METAL", Some("1"));
    }
    if matches!(backend, GraphicsApi::Vulkan) {
        build.define("MLN_RENDER_BACKEND_VULKAN", Some("1"));
    }
    if matches!(backend, GraphicsApi::OpenGl(_)) {
        build.define("MLN_RENDER_BACKEND_OPENGL", Some("1"));
    }
    if matches!(backend, GraphicsApi::WGPU) {
        build.define("MLN_RENDER_BACKEND_WEBGPU", Some("1"));
        build.flag_if_supported("-DMLN_WEBGPU_IMPL_FFI=1");
        build.flag_if_supported("-DMLN_WEBGPU_IMPL_WGPU=1");
    }

    // Watch the Rust side of the cxx bridge.
    println!("cargo:rerun-if-changed={BRIDGE_RS}");
    // Watch the C++ bridge source tree.
    println!("cargo:rerun-if-changed={BRIDGE_CPP_DIR}");

    // Compile C++ bridge sources.
    let mut cpp_files = walkdir::WalkDir::new(root.join(BRIDGE_CPP_DIR))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .map(walkdir::DirEntry::into_path)
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("cpp"))
        .collect::<Vec<_>>();
    cpp_files.sort();
    build.files(cpp_files);

    // Texture FFI bridge is only required for the WebGPU backend.
    if matches!(backend, GraphicsApi::WGPU) {
        println!("cargo:rerun-if-changed=src/cpp/texture.h");
        println!("cargo:rerun-if-changed=src/cpp/texture.cpp");
        build.file("src/cpp/texture.cpp");
    }

    build.compile("maplibre_rust_map_renderer_bindings");

    // Link mbgl-core after the bridge - or else `cargo test` won't be able to find the symbols.
    println!("cargo:rustc-link-lib=static={lib_name}");
}

struct Info {
    lib_name: String,
    include_dirs: Vec<PathBuf>,
    cpp_root: PathBuf,
}

fn bundle_precompiled() -> Info {
    let (cpp_root, mut include_dirs) = resolve_mln_core();

    // The precompiled headers tarball omits `platform/default/` headers
    // (e.g. `mbgl/gfx/headless_frontend.hpp`), so add vendored fallbacks.
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    include_dirs.push(root.join(PRECOMPILED_VENDORED_INCLUDE_DIR));
    // Editing a vendored fallback header must trigger a rebuild of the bridge.
    println!("cargo:rerun-if-changed={PRECOMPILED_VENDORED_INCLUDE_DIR}");

    println!(
        "cargo:warning=Using precompiled maplibre-native static library from {}",
        cpp_root.display()
    );
    println!("cargo:rustc-link-search=native={}", cpp_root.parent().unwrap().display());

    // These `cargo:rustc-link-lib` must be done before curl and GL,
    // especially on Linux before 1.90 (1.90 introduced new linker on Linux)
    let lib_name = cpp_root
        .file_name()
        .expect("static library base has a file name")
        .to_string_lossy()
        .to_string()
        .replacen("lib", "", 1)
        .replace(".a", "");

    Info { lib_name, include_dirs, cpp_root }
}

fn clone_repository<P: AsRef<Path>>(
    clone_dir: P,
    folder_name: &str,
    repository_url: &str,
    commit: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // `git clone --revision` only exists in git >= 2.49 (March 2025); use
    // init + fetch + checkout so older git works too.
    let repository_dir = clone_dir.as_ref().join(folder_name);
    fs::create_dir_all(&repository_dir)?;
    let git = |args: &[&str]| -> Result<(), Box<dyn std::error::Error>> {
        let status = Command::new("git").current_dir(&repository_dir).args(args).status()?;
        if !status.success() {
            return Err(format!("git {} failed: {status}", args.join(" ")).into());
        }
        Ok(())
    };
    git(&["init", "--quiet"])?;
    git(&["remote", "add", "origin", repository_url])?;
    git(&["fetch", "--depth", "1", "origin", commit])?;
    git(&["checkout", "--quiet", "FETCH_HEAD"])?;
    Ok(())
}

fn submodule_update<P: AsRef<Path>>(repository: P) -> Result<(), Box<dyn std::error::Error>> {
    let submodule_status = Command::new("git")
        .current_dir(repository)
        .args(["submodule", "update", "--init", "--recursive"])
        .status()?;
    if !submodule_status.success() {
        return Err(
            format!("Failed to initialize maplibre-native submodules: {submodule_status}").into()
        );
    }
    Ok(())
}

/// Applies the source patches under `patches/` to the maplibre-native checkout.
/// Patches that are already applied (detected via a reverse dry-run) are skipped,
/// so re-running the build against an existing checkout is a no-op.
fn apply_patches<P: AsRef<Path>>(repository: P) -> Result<(), Box<dyn std::error::Error>> {
    let patches_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("patches");
    println!("cargo:rerun-if-changed={}", patches_dir.display());
    if !patches_dir.is_dir() {
        return Ok(());
    }
    let mut patches: Vec<PathBuf> = fs::read_dir(&patches_dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "patch"))
        .collect();
    patches.sort();
    for patch in patches {
        let git = |args: &[&str]| -> std::io::Result<bool> {
            Ok(Command::new("git")
                .current_dir(repository.as_ref())
                .arg("apply")
                .args(args)
                .arg(&patch)
                .status()?
                .success())
        };
        if git(&["--reverse", "--check"])? {
            continue;
        }
        if !git(&[])? {
            return Err(format!("failed to apply {}", patch.display()).into());
        }
        println!("cargo:warning=Applied source patch {}", patch.display());
    }
    Ok(())
}

/// Whether the default C++ compiler is GCC 16 or newer — the versions that
/// miscompile mapbox's WeakPtr atomic refcounting. Any Clang (which reports
/// "clang" in its banner) and older GCC return false, so they are left as-is.
fn default_cxx_is_gcc_16_plus() -> bool {
    let Ok(banner) = Command::new("c++").arg("--version").output() else {
        return false;
    };
    if String::from_utf8_lossy(&banner.stdout).to_lowercase().contains("clang") {
        return false;
    }
    let Ok(dump) = Command::new("c++").arg("-dumpversion").output() else {
        return false;
    };
    String::from_utf8_lossy(&dump.stdout)
        .trim()
        .split('.')
        .next()
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major >= 16)
}

fn configure_local_build(
    config: &mut cmake::Config,
    api: GraphicsApi,
    amalgam_lib: bool,
    target_os: &str,
) {
    // maplibre-native's Windows builds are developed and tested with Ninja; the
    // Visual Studio multi-config generator interacts poorly with the vendored
    // vcpkg toolchain. Requires an MSVC environment (vcvars / VS dev prompt).
    if target_os == "windows" {
        config.generator("Ninja");
    }

    // maplibre-native's platform/darwin/darwin.cmake calls enable_language(Swift),
    // which the default "Unix Makefiles" generator does not support. Switch to Ninja.
    if target_os == "macos" || target_os == "ios" {
        config.generator("Ninja");

        // darwin.cmake hard-requires bazel, but only to generate the Cocoa
        // MLN*StyleLayer wrapper code, which the `mbgl-core` target never
        // builds. Pre-seeding the cache variable satisfies the REQUIRED
        // find_program when bazel is not installed.
        let bazel_available =
            Command::new("bazel").arg("--version").output().is_ok_and(|out| out.status.success());
        if !bazel_available {
            config.define("BAZEL", "/usr/bin/true");
        }
    }

    // GCC 16 miscompiles the atomic ref-counting in mapbox's WeakPtr
    // (maplibre-native-base): std::weak_ptr::lock() spuriously fails on a live
    // control block, so every actor's scheduler weak-ref reads as expired and the
    // Mailbox silently drops cross-thread messages. In headless rendering this
    // breaks file-source dispatch — resource requests are issued but never reach
    // the loader thread, so any network-backed style hangs. Clang compiles it
    // correctly, so switch to it — but ONLY when the default compiler is actually
    // an affected GCC (>= 16). Forcing Clang unconditionally would drag in an old
    // distro Clang (e.g. on Ubuntu CI) that can't compile the newer libstdc++
    // <ranges> headers. Older GCC and any Clang are left untouched.
    if target_os == "linux"
        && env::var_os("CC").is_none()
        && env::var_os("CXX").is_none()
        && default_cxx_is_gcc_16_plus()
        && Command::new("clang++").arg("--version").output().is_ok_and(|o| o.status.success())
    {
        // Set CC/CXX rather than CMAKE_*_COMPILER cache entries: the cmake crate
        // derives its own compiler from these, and a conflicting cache define is
        // not reliably honored for every translation unit.
        env::set_var("CC", "clang");
        env::set_var("CXX", "clang++");
    }

    // The core is always built optimized, independent of the cargo profile: a
    // Debug mbgl is ~8x slower at vector tile layout, which makes headless
    // raster rendering unusable in dev builds.
    config.profile("Release");

    match api {
        GraphicsApi::Metal => {
            config.configure_arg("-DMLN_WITH_METAL=ON");
        }
        GraphicsApi::OpenGl(context) => {
            config.configure_arg("-DMLN_WITH_OPENGL=ON");
            // OpenGL context / windowing options, mapped ~1:1 to mbgl's MLN_WITH_*.
            // EGL is the default OpenGL context on Linux; GLX is selected with X11.
            // Windows OpenGL uses native WGL.
            if context == OpenGlContext::Egl {
                config.configure_arg("-DMLN_WITH_EGL=ON");
            }
            if target_os == "linux" {
                config.configure_arg(if context == OpenGlContext::Glx {
                    "-DMLN_WITH_X11=ON"
                } else {
                    "-DMLN_WITH_X11=OFF"
                });
            }
        }
        GraphicsApi::Vulkan => {
            config.configure_arg("-DMLN_WITH_VULKAN=ON");
            if target_os == "linux" {
                // Vulkan has no X11 dependency.
                config.configure_arg("-DMLN_WITH_X11=OFF");
            }
        }
        #[cfg(feature = "wgpu")]
        GraphicsApi::WGPU => {
            config.configure_arg("-DMLN_WITH_WEBGPU=ON");
            config.configure_arg("-DMLN_WEBGPU_IMPL_FFI=ON");
            config.configure_arg("-DMLN_WEBGPU_IMPL_WGPU=ON");
            if target_os == "linux" {
                // Use EGL here to avoid an X11/GLX dependency for WGPU.
                config.configure_arg("-DMLN_WITH_EGL=ON");
                config.configure_arg("-DMLN_WITH_X11=OFF");
            }
            config.configure_arg(format!(
                "-DMLN_WEBGPU_IMPL_WEBGPU_HEADER_DIR={}",
                webgpu_shim::WEBGPU_HEADER_INCLUDE_DIR
            ));
        }
        #[cfg(not(feature = "wgpu"))]
        GraphicsApi::WGPU => {
            panic!("The `wgpu` feature must be enabled to use WGPU rendering.");
        }
    }
    if amalgam_lib {
        config.configure_arg("-DMLN_CREATE_AMALGAMATION:BOOL=ON");
    }
    if target_os == "linux" {
        config.configure_arg("-DMLN_WITH_WAYLAND=OFF");
    }

    // We only build the `mbgl-core` target, so skip configuring the GLFW demo app.
    config.configure_arg("-DMLN_WITH_GLFW=OFF");

    // Forward an optional compiler launcher (sccache/ccache) so downstream CI can
    // cache the C++ objects without patching this crate.
    println!("cargo:rerun-if-env-changed=MLN_CMAKE_CXX_LAUNCHER");
    if let Ok(launcher) = env::var("MLN_CMAKE_CXX_LAUNCHER") {
        if !launcher.trim().is_empty() {
            config.define("CMAKE_CXX_COMPILER_LAUNCHER", launcher.trim());
            config.define("CMAKE_C_COMPILER_LAUNCHER", launcher.trim());
        }
    }
}

fn build_local(
    respository_dir: &Path,
    name: &str,
    amalgam_lib: bool,
    target_os: &str,
) -> Result<Info, Box<dyn std::error::Error>> {
    const TARGET_NAME: &str = "mbgl-core";
    let maplibre_native_dir = respository_dir.join(name);

    // Some CI cache restores may leave an incomplete directory tree.
    // Require files that prove this is a usable maplibre-native checkout.
    let has_required_checkout_files = maplibre_native_dir.join("CMakeLists.txt").is_file()
        && maplibre_native_dir.join("include").is_dir();

    if maplibre_native_dir.exists() && !has_required_checkout_files {
        println!(
            "cargo:warning=Removing incomplete cached maplibre-native checkout at {}",
            maplibre_native_dir.display()
        );
        fs::remove_dir_all(&maplibre_native_dir)?;
    }

    // Clone Repository
    if !maplibre_native_dir.exists() {
        println!("cargo:warning=Cloning maplibre-native.");
        clone_repository(respository_dir, name, MLN_REPOSITORY_URL, MLN_COMMIT)?;
    }
    println!("cargo:rerun-if-changed={}", maplibre_native_dir.as_os_str().to_str().unwrap());

    // Update submodules
    submodule_update(&maplibre_native_dir)?;

    // Apply local source patches (e.g. the MLN_BACKGROUND_THREADS pool-size knob).
    apply_patches(&maplibre_native_dir)?;

    let mut config = cmake::Config::new(maplibre_native_dir.clone());
    config.build_target(TARGET_NAME);
    let api = GraphicsApi::from_selected_features();
    configure_local_build(&mut config, api, amalgam_lib, target_os);

    // mbgl's Windows platform resolves its dependencies (curl, icu, libpng, …)
    // through the vcpkg vendored in the checkout; this toolchain file wires it
    // up. It requires an MSVC environment (VCINSTALLDIR set, e.g. vcvars64).
    if target_os == "windows" {
        config.define(
            "CMAKE_TOOLCHAIN_FILE",
            maplibre_native_dir.join("platform").join("windows").join("custom-toolchain.cmake"),
        );
    }

    let dest = config.build();
    println!("cargo:rustc-link-search=native={}", dest.join("build").display());
    println!(
        "cargo:rustc-link-search=native={}",
        dest.join("build").join("vendor").join("maplibre-tile-spec").join("cpp").display()
    );
    // The Vulkan backend's glslang/SPIRV-Tools are built as vendored static
    // component libraries nested throughout the CMake tree (Windows keeps each
    // component in its own .lib rather than one shared object). Discover them and
    // add each directory + link name; the top-level build dir alone misses them.
    if target_os == "windows" && matches!(api, GraphicsApi::Vulkan) {
        link_vendored_shader_libs(&dest.join("build"));
    }
    if target_os == "windows" {
        link_windows_vcpkg(&maplibre_native_dir);
    }
    // println!("cargo:warning=Building maplibre-native done.");

    // maplibre-native include directories
    let mut include_dirs = Vec::new();
    let maplibre_native_include_dirs = vec![
        "include",
        "src", // contains offscreen_texture.hpp
        "platform/default/include",
        "vendor/maplibre-native-base/include",
        "vendor/maplibre-native-base/deps/variant/include",
        "vendor/maplibre-native-base/deps/geometry.hpp/include",
        "vendor/maplibre-native-base/deps/geojson.hpp/include",
        "vendor/metal-cpp",
        "vendor/expected-lite/include",
    ];
    #[cfg(feature = "wgpu")]
    if matches!(api, GraphicsApi::WGPU) {
        include_dirs.push(maplibre_native_dir.join("vendor/webgpu-cpp"));
        include_dirs.push(dest.join("build").join("webgpu-cpp"));
        include_dirs.push(PathBuf::from(webgpu_shim::WEBGPU_HEADER_INCLUDE_DIR));
    }

    // maplibre-rs include dirs
    for i in BRIDGE_INCLUDE_DIRS {
        include_dirs.push(Path::new(i).to_path_buf());
    }

    // Move maplibre-native include dirs into maplibre-rs include dirs
    include_dirs.append(
        &mut maplibre_native_include_dirs
            .into_iter()
            .map(|path| maplibre_native_dir.clone().join(path))
            .collect::<Vec<PathBuf>>(),
    );

    Ok(Info {
        lib_name: format!("{TARGET_NAME}{}", if amalgam_lib { "-amalgam" } else { "" }),
        include_dirs,
        cpp_root: maplibre_native_dir,
    })
}

#[allow(clippy::too_many_lines)]
fn build_mln() {
    println!("cargo:rerun-if-env-changed=MLN_SYSTEM");
    println!("cargo:rerun-if-env-changed=MLN_PRECOMPILE");
    println!("cargo:rerun-if-env-changed=MLN_CORE_LIBRARY_USE_AMALGAM");
    println!("cargo:rerun-if-env-changed=MLN_LOCAL_REPOSITORY");

    let precompiled = !env::var("MLN_PRECOMPILE").unwrap_or("0".to_string()).eq("0");
    let amalgam_lib =
        precompiled || !env::var("MLN_CORE_LIBRARY_USE_AMALGAM").unwrap_or("0".to_string()).eq("0");
    let system_lib = !env::var("MLN_SYSTEM").unwrap_or("0".to_string()).eq("0");
    let local_repository = env::var("MLN_LOCAL_REPOSITORY").unwrap_or_default();

    if !local_repository.is_empty() {
        println!("cargo:warning=Using local repository from: {local_repository}");
        println!("cargo:rerun-if-env-changed={local_repository}");
    }

    // Add system library search paths for macOS
    let target_os = env::var("CARGO_CFG_TARGET_OS").expect("CARGO_CFG_TARGET_OS not set");
    check_feature_combinations(&target_os, precompiled);
    if target_os == "macos" {
        // Check for Homebrew installation paths
        if let Ok(homebrew_prefix) = env::var("HOMEBREW_PREFIX") {
            println!("cargo:rustc-link-search=native={homebrew_prefix}/lib");
        } else if Path::new("/opt/homebrew").exists() {
            println!("cargo:rustc-link-search=native=/opt/homebrew/lib");
        } else if Path::new("/usr/local").exists() {
            println!("cargo:rustc-link-search=native=/usr/local/lib");
        }

        // macOS system library paths
        println!("cargo:rustc-link-search=native=/usr/lib");
        println!("cargo:rustc-link-search=native=/System/Library/Frameworks");

        // Add pkg-config paths if available
        if let Ok(pkgconfig_path) = env::var("PKG_CONFIG_PATH") {
            for path in pkgconfig_path.split(':') {
                let lib_path = Path::new(path).parent().map(|p| p.join("lib"));
                if let Some(lib_path) = lib_path {
                    if lib_path.exists() {
                        println!("cargo:rustc-link-search=native={}", lib_path.display());
                    }
                }
            }
        }
    }

    let info = if precompiled {
        bundle_precompiled()
    } else if system_lib {
        // Using pkg config
        // let mut cfg = pkg_config::Config::new();
        panic!("Not implemented")
    } else {
        const MAPLIBRE_NATIVE_DIR_NAME: &str = "maplibre-native";
        let respository_dir = if local_repository.is_empty() {
            let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
            root.join("target")
        } else {
            assert!(
                local_repository.ends_with(MAPLIBRE_NATIVE_DIR_NAME),
                "The repository must be called: {MAPLIBRE_NATIVE_DIR_NAME}"
            );
            PathBuf::from(local_repository.clone()).parent().unwrap().to_path_buf()
        };

        match build_local(&respository_dir, MAPLIBRE_NATIVE_DIR_NAME, amalgam_lib, &target_os) {
            Err(e) => {
                if respository_dir.join(MAPLIBRE_NATIVE_DIR_NAME).exists()
                    && local_repository.is_empty()
                {
                    // let _ = fs::remove_dir_all(clone_dir.join(MAPLIBRE_NATIVE_DIR_NAME));
                }
                panic!("Failed to build maplibre native: {e}")
            }
            Ok(info) => info,
        }
    };

    let backend = GraphicsApi::from_selected_features();
    build_bridge(&info.lib_name, &info.include_dirs, backend);
    let is_apple = target_os == "macos" || target_os == "ios";
    if !amalgam_lib {
        // The dependent libs are not bundled in the core lib, so we have to link manually
        // Required for mlt-cpp. Cpp root link search was already added above
        println!(
            "cargo:rustc-link-search=native={}",
            info.cpp_root
                .parent()
                .unwrap()
                .join("vendor")
                .join("maplibre-tile-spec")
                .join("cpp")
                .display()
        );
        println!("cargo:rustc-link-lib=mbgl-harfbuzz");
        println!("cargo:rustc-link-lib=mbgl-freetype");
        println!("cargo:rustc-link-lib=mbgl-vendor-parsedate");
        println!("cargo:rustc-link-lib=mbgl-vendor-csscolorparser");
        println!("cargo:rustc-link-lib=mlt-cpp"); // provided with maplibre-native
                                                  // mlt-cpp's integer codec (int.cpp) calls FastPFor's __fastpackwithoutmask*,
                                                  // which live in the separate fastpfor-lib archive. Link it after mlt-cpp so a
                                                  // single-pass linker resolves those references.
        println!("cargo:rustc-link-lib=fastpfor-lib");
        if is_apple {
            // darwin builds vendored ICU (system sqlite3 is linked below for all darwin builds)
            println!("cargo:rustc-link-lib=mbgl-vendor-icu");
        } else if target_os == "windows" {
            // maplibre vendors nunicode + sqlite (collator/string code uses nunicode);
            // ICU, image codecs, curl and libuv are linked from vcpkg in build_local.
            println!("cargo:rustc-link-lib=mbgl-vendor-nunicode");
            println!("cargo:rustc-link-lib=mbgl-vendor-sqlite");
        } else {
            println!("cargo:rustc-link-lib=mbgl-vendor-nunicode");
            println!("cargo:rustc-link-lib=mbgl-vendor-sqlite");
            // println!("cargo:rustc-link-lib=utf8proc"); // sudo dnf install utf8proc-devel
            println!("cargo:rustc-link-lib=icuuc"); //sudo dnf install libicu-devel
            println!("cargo:rustc-link-lib=icudata"); //sudo dnf install libicu-devel
            println!("cargo:rustc-link-lib=icui18n"); //sudo dnf install libicu-devel
        }
        // Vulkan translates GLSL to SPIR-V at runtime via glslang; OpenGL/Metal
        // don't. maplibre builds glslang from its vendored submodule; link those
        // component archives here, after mbgl-core, so single-pass linkers
        // resolve mbgl's references into them. The system glslang is only a
        // fallback for precompiled cores (which ship no vendored build tree); it
        // is unusable on distros whose glslang predates `GetDefaultResources`
        // (e.g. Ubuntu 22.04's glslang 11.8), which is why the source build must
        // link the vendored copy.
        if backend == GraphicsApi::Vulkan && target_os != "windows" {
            let build_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).join("build");
            if link_vendored_shader_libs(&build_dir) == 0 {
                println!("cargo:rustc-link-lib=glslang"); //sudo dnf install libglslang-devel
                println!("cargo:rustc-link-lib=glslang-default-resource-limits"); //sudo dnf install libglslang-devel
                                                                                  // `SPIRV-Tools-opt` depends on symbols from `SPIRV-Tools`.
                println!("cargo:rustc-link-lib=SPIRV-Tools-opt"); //sudo dnf install spirv-tools-devel
                println!("cargo:rustc-link-lib=SPIRV-Tools"); //sudo dnf install spirv-tools-devel
            }
        }
        // Windows links png/jpeg/webp via vcpkg above.
        if target_os != "windows" {
            println!("cargo:rustc-link-lib=png"); // sudo dnf install libpng-devel
            println!("cargo:rustc-link-lib=jpeg"); // sudo dnf install libjpeg-turbo-devel
            println!("cargo:rustc-link-lib=webp"); // sudo dnf install libwebp-devel
        }
    }
    if !is_apple && target_os != "windows" {
        println!("cargo:rustc-link-lib=uv"); // sudo dnf install libuv-devel
    }
    // curl and zlib come from vcpkg on Windows (linked above).
    if target_os != "windows" {
        println!("cargo:rustc-link-lib=curl");
        println!("cargo:rustc-link-lib=z");
    }

    if is_apple {
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-lib=framework=CoreGraphics");
        // darwin uses the system sqlite3 (both source and precompiled builds).
        println!("cargo:rustc-link-lib=sqlite3");
    }
    match backend {
        GraphicsApi::Vulkan if is_apple => {
            println!("cargo:rustc-link-lib=framework=CoreText");
            println!("cargo:rustc-link-lib=framework=ImageIO");
        }
        GraphicsApi::OpenGl(context) => {
            match context {
                // Windows native OpenGL. Not yet exercised in CI.
                OpenGlContext::Wgl => println!("cargo:rustc-link-lib=opengl32"),
                // EGL-based context links libEGL alongside libGL.
                OpenGlContext::Egl => {
                    println!("cargo:rustc-link-lib=GL");
                    println!("cargo:rustc-link-lib=EGL");
                }
                OpenGlContext::Glx => println!("cargo:rustc-link-lib=GL"),
            }
            if target_os == "linux" && context == OpenGlContext::Glx {
                // The GLX context uses X11 symbols such as XInitThreads.
                println!("cargo:rustc-link-lib=X11");
            }
        }
        GraphicsApi::Metal => {
            // macOS Metal framework dependencies
            println!("cargo:rustc-link-lib=framework=Metal");
            println!("cargo:rustc-link-lib=framework=MetalKit");
            println!("cargo:rustc-link-lib=framework=QuartzCore");
            println!("cargo:rustc-link-lib=framework=AppKit");
            println!("cargo:rustc-link-lib=framework=CoreLocation");
        }
        GraphicsApi::Vulkan | GraphicsApi::WGPU => {}
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=DOCS_RS");
    if env::var("DOCS_RS").is_ok() {
        println!("cargo:warning=Skipping build.rs when building for docs.rs");
        println!("cargo::rustc-cfg=docsrs");
        println!("cargo:rustc-check-cfg=cfg(docsrs)");
    } else {
        build_mln();
    }
}
