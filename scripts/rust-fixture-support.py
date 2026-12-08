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
    explicit_target = os.environ.get("TERARELAY_FIXTURE_TARGET_DIR")
    if explicit_target:
        target = Path(explicit_target).expanduser().resolve()
    if not target.is_dir():
        raise RuntimeError(f"Cargo target directory does not exist: {target}")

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

    search_roots = [target / triple / "debug" for triple in triples]
    search_roots.append(target / "debug")
    search_roots = list(dict.fromkeys(path for path in search_roots if path.is_dir()))
    if not search_roots:
        checked = ", ".join(str(target / triple / "debug") for triple in triples)
        raise RuntimeError(f"Cargo host build directories do not exist; checked: {checked}")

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

    fingerprint_files = {}
    artifact_dirs = set()
    libraries_by_name = {name: [] for name in names}
    for search_root in search_roots:
        for fingerprint in search_root.rglob("*.d"):
            fingerprint_files.setdefault(fingerprint.name, []).append(fingerprint)
        for pattern in ("*.rlib", "*.rmeta", "*.so"):
            for artifact in search_root.rglob(pattern):
                artifact_dirs.add(artifact.parent)
                if artifact.suffix == ".rlib":
                    for name in names:
                        if artifact.name.startswith(f"lib{name}-"):
                            libraries_by_name[name].append(artifact)

    externs = []
    for name in names:
        version = versions.get(name)
        if not version:
            raise RuntimeError(f"Could not resolve the app's locked {name} dependency")
        matches = []
        for library in libraries_by_name[name]:
            fingerprint_name = f"{library.stem[3:]}.d"
            for fingerprint in fingerprint_files.get(fingerprint_name, []):
                content = fingerprint.read_text(errors="ignore")
                if f"/{name}-{version}/" in content:
                    matches.append(library)
                    break
        matches.sort(key=lambda path: path.stat().st_mtime, reverse=True)
        if not matches:
            candidates = ", ".join(str(path) for path in libraries_by_name[name][:6])
            raise RuntimeError(
                f"Could not find the app's locked {name} {version} host rlib "
                f"with a matching Cargo fingerprint under {target}. "
                f"Candidate libraries: {candidates or 'none'}"
            )
        externs.extend(["--extern", f"{name}={matches[0]}"])

    search_dirs = sorted(artifact_dirs, key=str)
    if not search_dirs:
        raise RuntimeError(f"No Rust dependency artifact directories found under {target}")
    for directory in search_dirs:
        externs.extend(["-L", f"dependency={directory}"])

    return search_dirs[0], externs
