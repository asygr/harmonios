#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{fs, path::Path, process::Command};

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn native_vm_compiler(root: &Path) -> Command {
    let mut compile = Command::new("c++");
    compile.args([
        "-std=c++17",
        "-O2",
        "-ffunction-sections",
        "-fdata-sections",
    ]);
    if cfg!(target_os = "macos") {
        compile.arg("-Wl,-dead_strip");
    } else {
        compile.args(["-Wl,--gc-sections", "-pthread"]);
    }
    compile
        .arg("-I")
        .arg(root.join("include"))
        .arg("-I")
        .arg(root.join("native/include"))
        .arg("-I")
        .arg(root.join("native/platform"))
        // Keep the same split pager translation units as the native CMake targets.
        .arg(root.join("native/platform/data_pager.cpp"))
        .arg(root.join("native/platform/data_pager_reclaim.cpp"))
        .arg(root.join("native/platform/data_pager_stats.cpp"));
    compile
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn native_vm_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
}

// Independent of Apple VM APIs: a host must link Reset to the real reclaim
// implementation, release an empty pager twice, and reject an unmapped fault.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn pager_reset_links_split_translation_units() {
    let root = native_vm_root();
    let binary = std::env::temp_dir().join(format!("harmonios-pager-reset-{}", std::process::id()));
    let compile = native_vm_compiler(root)
        .arg(root.join("tests/native_pager_reset_link.cpp"))
        .arg("-o")
        .arg(&binary)
        .output()
        .unwrap();
    assert!(
        compile.status.success(),
        "{}",
        String::from_utf8_lossy(&compile.stderr)
    );
    let result = Command::new(&binary).output().unwrap();
    fs::remove_file(&binary).unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn purgeable_initial_allocations_preserve_ownership_and_lifetime() {
    let root = native_vm_root();
    let binary = std::env::temp_dir().join(format!("harmonios-vm-initial-{}", std::process::id()));
    let compile = native_vm_compiler(root)
        .arg(root.join("tests/native_vm_initial_allocation.cpp"))
        .arg("-o")
        .arg(&binary)
        .output()
        .unwrap();
    assert!(
        compile.status.success(),
        "{}",
        String::from_utf8_lossy(&compile.stderr)
    );
    let result = Command::new(&binary).output().unwrap();
    fs::remove_file(&binary).unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&result.stdout).trim(),
        "Purgeable initial VM: zero fill, ownership, split and release passed"
    );
}
