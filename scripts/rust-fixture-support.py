#!/usr/bin/env python3
"""Resolve the app's exact Linux host dependency artifacts for native fixtures."""
from pathlib import Path
import json
import subprocess


def load_linux_rust_dependencies(cargo_root: Path, names: list[str]):
    metadata = subprocess.run(
        [
            "cargo",
            "metadata",
            "--locked",
            "--format-version",
            "1",
            "--filter-platform",
            "x86_64-unknown-linux-gnu",
        ],
        cwd=cargo_root,
        capture_output=True,
        check=True,
        text=True,
    )
    metadata_json = json.loads(metadata.stdout)
    target = Path(metadata_json["target_directory"])
    deps = target / "debug" / "deps"
    if not deps.is_dir():
        raise RuntimeError(f"Compile Linux Rust test dependencies first (missing {deps})")

    packages = {package["id"]: package for package in metadata_json["packages"]}
    root_node = next(
        node for node in metadata_json["resolve"]["nodes"]
        if node["id"] == metadata_json["resolve"]["root"]
    )
    versions = {
        dependency["name"]: packages[dependency["pkg"]]["version"]
        for dependency in root_node["deps"]
        if dependency["name"] in names
    }

    externs = []
    for name in names:
        version = versions.get(name)
        if not version:
            raise RuntimeError(f"Could not resolve the app's locked {name} dependency")
        matches = []
        for library in deps.glob(f"lib{name}-*.rlib"):
            fingerprint = deps / f"{library.stem[3:]}.d"
            if fingerprint.is_file() and f"/{name}-{version}/" in fingerprint.read_text(errors="ignore"):
                matches.append(library)
        matches.sort(key=lambda path: path.stat().st_mtime, reverse=True)
        if not matches:
            raise RuntimeError(f"Compile the app's locked {name} {version} host dependency first")
        externs.extend(["--extern", f"{name}={matches[0]}"])

    externs.extend(["-L", f"dependency={deps}"])
    return deps, externs
