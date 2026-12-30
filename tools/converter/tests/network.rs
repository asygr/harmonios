#![cfg(unix)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn native_network_loopback_and_darwin_abi() {
    let root = workspace();
    let temporary = std::env::temp_dir().join(format!(
        "harmonios-native-network-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&temporary);
    fs::create_dir_all(&temporary).expect("create native-network test directory");
    let binary = temporary.join("native-network");
    let compiler = Command::new("c++")
        .args(["-std=c++17", "-Wall", "-Wextra", "-Werror", "-pthread", "-I"])
        .arg(root.join("native/platform"))
        .arg("-I")
        .arg(root.join("native/include"))
        .arg("-I")
        .arg(root.join("include"))
        .arg(root.join("tests/native_network.cpp"))
        .arg(root.join("native/platform/guest_network.cpp"))
        .arg(root.join("native/platform/guest_files.cpp"))
        .arg(root.join("native/platform/rootfs_pack.cpp"))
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
        .expect("run native network test");
    print!("{}", String::from_utf8_lossy(&result.stdout));
    eprint!("{}", String::from_utf8_lossy(&result.stderr));
    let _ = fs::remove_dir_all(&temporary);
    assert!(
        result.status.success(),
        "native network test failed with status {}",
        result.status
    );
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        stdout.contains("Nonblocking connect observed:"),
        "missing real nonblocking connect observation: {stdout}"
    );
    assert!(
        stdout.contains(
            "Native readiness: revents, POLLNVAL, negative fd, asynchronous SO_ERROR=61 and read-clear passed"
        ),
        "missing native readiness result: {stdout}"
    );
    assert!(
        stdout.trim_end().ends_with(
            "Native network: loopback echo=16384 bytes; refused=61; address conversion, partial send/recv, backend read/write and close passed"
        ),
        "unexpected native network output: {stdout}"
    );
}

#[test]
fn native_network_ipv6_datagrams_and_connected_peer() {
    let root = workspace();
    let temporary = std::env::temp_dir().join(format!(
        "harmonios-native-network-ipv6-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&temporary);
    fs::create_dir_all(&temporary).expect("create native IPv6 network test directory");
    let binary = temporary.join("native-network-ipv6");
    let compiler = Command::new("c++")
        .args(["-std=c++17", "-Wall", "-Wextra", "-Werror", "-I"])
        .arg(root.join("native/platform"))
        .arg("-I")
        .arg(root.join("native/include"))
        .arg(root.join("tests/native_network_ipv6.cpp"))
        .arg(root.join("native/platform/guest_network.cpp"))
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
        .expect("run native IPv6 loopback");
    let _ = fs::remove_dir_all(&temporary);
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success(),
        "native IPv6 loopback failed: {}{}",
        stdout,
        String::from_utf8_lossy(&result.stderr)
    );
    for marker in [
        "IPv6 explicit sendto PASS",
        "IPv6 recvfrom / empty datagram / EAGAIN PASS",
        "IPv6 connected peer recvfrom PASS",
        "IPv4 UDP / invalid scope and family PASS",
    ] {
        assert!(stdout.contains(marker), "missing loopback result: {marker}");
    }
    print!("{stdout}");
}
