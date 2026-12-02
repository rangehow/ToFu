#!/usr/bin/env python3
"""Static checks on the proot native libraries that build-proot.sh packages."""

from __future__ import annotations

import base64
import os
from pathlib import Path
import subprocess
import sys

HERE = Path(__file__).resolve().parent
PAGE_SIZE_16K = 0x4000
ANDROID_SYSTEM_LIBRARIES = frozenset({"libc.so", "libdl.so", "libm.so", "liblog.so"})
INTERPRETER = "/system/bin/linker64"
READELF_VIEWS = {
    "header": "-hW",
    "segments": "-lW",
    "dynamic": "-dW",
    "notes": "-nW",
    "versions": "-VW",
}


def _call_rust(op: str, payload: dict):
    repo_root = str(Path(__file__).resolve().parents[2])
    if repo_root not in sys.path:
        sys.path.append(repo_root)
    from tofu_db import _ops_rust_bridge
    try:
        return _ops_rust_bridge.call(op, payload)
    except _ops_rust_bridge.RustRpcError as error:
        if error.error_type == "SystemExit":
            raise SystemExit(error.message) from None
        raise


def read_pins(path: Path) -> dict[str, str]:
    return _call_rust("android.read_pins_env", {"path": os.fspath(path)})


def app_min_sdk(gradle_file: Path) -> int:
    return _call_rust("android.app_min_sdk", {"path": os.fspath(gradle_file)})


def load_segments(segments_view: str) -> list[tuple[int, int, int]]:
    rows = _call_rust("android.parse_readelf_load_segments", {"segments": segments_view})
    return [(row[0], row[1], row[2]) for row in rows]


def needed_libraries(dynamic_view: str) -> list[str]:
    return _call_rust("android.parse_readelf_needed", {"dynamic": dynamic_view})


def android_api_level(notes_view: str) -> int | None:
    return _call_rust("android.parse_readelf_api_level", {"notes": notes_view})


def has_segment(segments_view: str, kind: str) -> bool:
    return _call_rust("android.parse_readelf_has_segment", {"segments": segments_view, "kind": kind})


def elf_problems(views: dict[str, str]) -> list[str]:
    return _call_rust("android.elf_problems", {"views": views})


def proot_problems(
    views: dict[str, str], contents: bytes, min_sdk: int, unbundle_loader_dir: str
) -> list[str]:
    return _call_rust(
        "android.proot_problems",
        {
            "views": views,
            "contents_b64": base64.b64encode(contents).decode("ascii"),
            "min_sdk": min_sdk,
            "unbundle_loader_dir": unbundle_loader_dir,
        },
    )


def loader_problems(views: dict[str, str]) -> list[str]:
    return _call_rust("android.loader_problems", {"views": views})


def readelf_views(readelf: Path, path: Path) -> dict[str, str]:
    return {
        name: subprocess.run(
            [str(readelf), flag, str(path)], check=True, capture_output=True, text=True
        ).stdout
        for name, flag in READELF_VIEWS.items()
    }


def main(argv: list[str]) -> int:
    build_dir = Path(argv[1]) if len(argv) > 1 else HERE / "build"
    pins = read_pins(HERE / "pins.env")
    android_home = os.environ.get("ANDROID_HOME")
    if not android_home:
        raise SystemExit(
            f"set ANDROID_HOME to the Android SDK that holds ndk/{pins['NDK_VERSION']}"
        )
    readelf = Path(
        android_home, "ndk", pins["NDK_VERSION"],
        "toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-readelf",
    )
    min_sdk = app_min_sdk(HERE.parent / "app" / "build.gradle.kts")
    libs = build_dir / "jniLibs" / "arm64-v8a"
    views_by_lib = {
        name: readelf_views(readelf, libs / name)
        for name in ("libproot.so", "libproot-loader.so")
        if (libs / name).is_file()
    }
    report = _call_rust("android.format_proot_report", {
        "libs_dir": os.fspath(libs),
        "licenses_dir": os.fspath(HERE / "licenses"),
        "min_sdk": min_sdk,
        "pins": pins,
        "views_by_lib": views_by_lib,
    })
    for line in report["lines"]:
        print(line)
    return int(report["exit_code"])


if __name__ == "__main__":
    sys.exit(main(sys.argv))
