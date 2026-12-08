#!/usr/bin/env python3
"""Resolve the app's exact Linux host dependency artifacts for native fixtures."""
from pathlib import Path
import json
import os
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
    explicit_deps = os.environ.get("TERARELAY_FIXTURE_DEPS_DIR")
    if explicit_deps:
        # CI passes the exact directory containing the rlib discovered by the
        # preceding build step. This avoids assuming Cargo's target root is
        # identical across workflow working directories.
        deps = Path(explicit_deps).expanduser().resolve()
        if not deps.is_dir():
            raise RuntimeError(
                f"CI-provided Rust fixture dependency directory does not exist: {deps}"
            )
    else:
        rustc = subprocess.run(
            ["rustc", "-vV"], capture_output=True, check=True, text=True
        )
        host = next(
            (line.partition(": ")[2] for line in rustc.stdout.splitlines() if line.startswith("host: ")),
            None,
        )
        if not host:
            raise RuntimeError("Could not determine the rustc host target triple")
        triples = []
        configured_target = os.environ.get("CARGO_BUILD_TARGET")
        if configured_target:
            triples.append(configured_target)
        if host not in triples:
            triples.append(host)
        candidates = [target / triple / "debug" / "deps" for triple in triples]
        candidates.append(target / "debug" / "deps")
        deps = next((path for path in candidates if path.is_dir()), None)
        if deps is None:
            checked = ", ".join(str(path) for path in candidates)
            raise RuntimeError(
                f"Compile Linux Rust test dependencies first; checked Cargo host paths: {checked}"
            )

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
