#![cfg(unix)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn compile_and_run(
    test_source: &str,
    implementation: Option<&str>,
    binary_name: &str,
    expected: &str,
) {
    let root = workspace();
    let temporary =
        std::env::temp_dir().join(format!("harmonios-{binary_name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&temporary);
    fs::create_dir_all(&temporary).expect("create renderer test directory");
    let binary = temporary.join(binary_name);
    let compiler = &mut Command::new("c++");
    compiler
        .args([
            "-std=c++17",
            "-pthread",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-I",
        ])
        .arg(root.join("native/graphics"))
        .arg(root.join("tests").join(test_source));
    if let Some(implementation) = implementation {
        // This isolated test needs session identity, not guest wait hooks or
        // the time-shared cache arena. Discard unused functions from the
        // session translation unit rather than supplying fake slot operations.
        // An actual reference to a wait hook will still require its real link.
        #[cfg(target_os = "linux")]
        compiler.args([
            "-ffunction-sections",
            "-fdata-sections",
            "-Wl,--gc-sections",
        ]);
        #[cfg(target_os = "macos")]
        compiler.arg("-Wl,-dead_strip");
        compiler
            .arg(root.join("native/graphics").join(implementation))
            .arg(root.join("native/platform/execution_probe/session_state.cpp"))
            .arg(root.join("native/platform/execution/core/code_registry.cpp"));
    }
    compiler.arg(runtime_archive());
    #[cfg(target_os = "macos")]
    compiler.args(["-framework", "Security", "-framework", "CoreFoundation"]);
    let compiler = compiler
        .arg("-o")
        .arg(&binary)
        .output()
        .expect("invoke C++ compiler");
    assert!(
        compiler.status.success(),
        "C++ compilation failed: {}{}",
        String::from_utf8_lossy(&compiler.stdout),
        String::from_utf8_lossy(&compiler.stderr)
    );
    let result = Command::new(&binary)
        .output()
        .expect("run native renderer test");
    let _ = fs::remove_dir_all(&temporary);
    assert!(
        result.status.success(),
        "renderer test failed: {}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), expected);
}

fn runtime_archive() -> &'static Path {
    static ARCHIVE: OnceLock<PathBuf> = OnceLock::new();
    ARCHIVE.get_or_init(|| {
        let root = workspace();
        let status = Command::new("cargo")
            .args(["build", "--locked", "--no-default-features", "--manifest-path"])
            .arg(root.join("runtime/Cargo.toml"))
            .arg("--lib")
            .status()
            .expect("build Rust runtime");
        assert!(status.success(), "Rust runtime build failed");
        root.join("runtime/target/debug/libharmonios_runtime.a")
    })
}

#[test]
fn bgra_submission_copies_rows_with_destination_stride() {
    compile_and_run(
        "native_bgra_frame.cpp",
        None,
        "native-bgra-frame",
        "BGRA frame: stride, bounds and row copies passed",
    );
}

#[test]
fn frame_diagnostics_provenance_and_hashing() {
    compile_and_run(
        "native_frame_diagnostics.cpp",
        Some("frame_diagnostics.cpp"),
        "native-frame-diagnostics",
        "Frame diagnostics: recording, provenance, hashing, JSON and bounded history passed",
    );
}
