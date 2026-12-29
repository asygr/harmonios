#!/usr/bin/env python3
"""Wrap an Apple TV full OTA as a local Harmonios import on macOS.

Uses a separately installed fwprep. The resulting ZIP is not a restore image.
"""
import argparse
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import tempfile
import zipfile


TREE = "DeviceTree.j255ap.im4p"
IMAGE = "System.dmg"


def read_manifest(root):
    root = root.resolve()
    with (root / "System/Library/CoreServices/SystemVersion.plist").open("rb") as f:
        info = plistlib.load(f)
    if info.get("ProductName") != "Apple TVOS":
        raise ValueError("Expected Apple TVOS")
    for key in ("ProductVersion", "ProductBuildVersion"):
        if not isinstance(info.get(key), str) or not info[key].strip():
            raise ValueError(f"Missing {key}")
    for name in ("sbin/launchd", "System/Library/xpc/launchd.plist",
                 "System/Library/CoreServices/PineBoard.app/PineBoard",
                 "System/Library/Caches/com.apple.dyld/dyld_shared_cache_arm64e"):
        path = root / name
        if root not in path.resolve().parents or not path.is_file() or not path.stat().st_size:
            raise ValueError(f"Expected full Apple TV OTA, missing {name}")
    return {
        "ProductVersion": info["ProductVersion"],
        "ProductBuildVersion": info["ProductBuildVersion"],
        "SupportedProductTypes": ["AppleTV14,1"],
        "BuildIdentities": [{
            "Info": {"DeviceClass": "j255ap"},
            "Manifest": {"OS": {"Info": {"Path": IMAGE}}},
        }],
    }


def package(work, output, manifest):
    for name in (TREE, IMAGE):
        if not (work / name).stat().st_size:
            raise ValueError(f"Empty {name}")
    # Stored ZIP members let the converter read APFS without a second DMG copy.
    partial = work / "local.zip"
    with zipfile.ZipFile(partial, "x", compression=zipfile.ZIP_STORED) as archive:
        archive.writestr("BuildManifest.plist", plistlib.dumps(manifest))
        archive.write(work / TREE, f"Firmware/all_flash/{TREE}")
        archive.write(work / IMAGE, IMAGE)
    os.link(partial, output)  # Publish atomically, never replace an existing file.


def convert(ota, output, fwprep):
    if output.suffix.lower() != ".ipsw" or output.exists():
        raise ValueError("Choose a new output file ending in .ipsw")
    if not ota.is_file():
        raise FileNotFoundError(ota)
    if shutil.disk_usage(output.parent).free < 48 * 1024**3:
        raise OSError("Allow 48 GiB of scratch space on the output volume")
    work = Path(tempfile.mkdtemp(prefix=".hm-tv-", dir=output.parent))
    root = work / "system"
    sparse = work / "system.sparseimage"
    mounted = False
    try:
        # Extract directly on case-sensitive APFS, including links and empty dirs.
        root.mkdir()
        subprocess.run(["hdiutil", "create", "-size", "20g", "-type", "SPARSE",
                        "-fs", "Case-sensitive APFS", "-volname", "System", str(sparse)], check=True)
        subprocess.run(["hdiutil", "attach", "-nobrowse", "-noautoopen",
                        "-mountpoint", str(root), str(sparse)], check=True)
        mounted = True
        try:
            subprocess.run([fwprep, "ota", str(ota), str(root), TREE], check=True)
            manifest = read_manifest(root)
        finally:
            subprocess.run(["hdiutil", "detach", str(root)], check=True)
            mounted = False
        subprocess.run(["hdiutil", "convert", str(sparse), "-format", "UDZO",
                        "-o", str(work / IMAGE)], check=True)
        sparse.unlink()
        package(work, output, manifest)
    finally:
        if mounted or os.path.ismount(root):
            print(f"Unmount {root} before removing the temporary directory {work}")
        else:
            shutil.rmtree(work)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("ota", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--fwprep", default="fwprep", help="path to host fwprep")
    args = parser.parse_args()
    convert(args.ota.resolve(), args.output.absolute(), args.fwprep)
