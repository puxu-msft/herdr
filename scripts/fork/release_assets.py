#!/usr/bin/env python3
"""Assemble fork release assets from CI build artifacts.

`collect` verifies and copies the binaries of the platforms selected from
`matrix.json` (see `scripts/fork/matrix.py`), `restrict-manifest`
limits the manifest produced by `scripts/preview.py manifest` to the binaries
the release contains, and `installers` derives the installer manifest and
fork-pointing copies of the upstream installers from it.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import shutil
import sys
from collections.abc import Iterable
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from scripts.fork.matrix import parse_opt_in, select  # noqa: E402
from scripts.preview import ASSET_TARGETS, EXPECTED_ASSET_NAMES  # noqa: E402

DISTRIBUTION_DIR = REPO_ROOT / "distribution"


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def collect(artifacts: Path, output: Path, targets: Iterable[str]) -> dict[str, str]:
    """Copy each selected asset out of its artifact directory after checking its digest."""
    output.mkdir(parents=True, exist_ok=True)
    digests: dict[str, str] = {}
    for target in targets:
        name = EXPECTED_ASSET_NAMES[target]
        source = artifacts / name / name
        checksum = artifacts / name / f"{name}.sha256"
        if not source.is_file() or not checksum.is_file():
            raise SystemExit(f"missing build artifact for {target}: expected {source} and {checksum}")
        recorded = checksum.read_text(encoding="utf-8-sig").split()[0].lower()
        actual = sha256_file(source)
        if recorded != actual:
            raise SystemExit(f"{name} digest {actual} does not match recorded {recorded}")
        shutil.copyfile(source, output / name)
        digests[target] = actual
    return digests


def replace_once(text: str, old: str, new: str, source: str) -> str:
    count = text.count(old)
    if count != 1:
        raise SystemExit(
            f"expected exactly one {old!r} in {source}, found {count}; update scripts/fork/release_assets.py"
        )
    return text.replace(old, new)


def restrict_manifest(manifest: dict, targets: Iterable[str]) -> dict:
    """Drop the current build's assets for platforms this release did not build.

    `scripts/preview.py manifest` lists every upstream platform; earlier builds in
    the history keep the platforms they were published with.
    """
    keep = set(targets)
    current = manifest["builds"][manifest["build_id"]]
    for owner in (manifest, current):
        owner["assets"] = {target: asset for target, asset in owner["assets"].items() if target in keep}
    return manifest


def installer_manifest(manifest: dict) -> dict:
    """Return the stable-shaped manifest that distribution/install.sh can parse."""
    assets = manifest["assets"]
    targets = [target for target in ASSET_TARGETS if target in assets]
    return {
        "version": f"{manifest['base_version']}-preview.{manifest['build_id']}",
        "build_id": manifest["build_id"],
        "commit": manifest["commit"],
        "assets": {target: assets[target]["url"] for target in targets},
        "sha256": {target: assets[target]["sha256"] for target in targets},
    }


def fork_installers(repo: str, distribution: Path = DISTRIBUTION_DIR) -> dict[str, str]:
    """Return copies of the upstream installers that default to this fork's releases."""
    latest = f"https://github.com/{repo}/releases/latest/download"
    install_sh = replace_once(
        (distribution / "install.sh").read_text(encoding="utf-8"),
        'MANIFEST_URL="https://herdr.dev/latest.json"',
        f'MANIFEST_URL="${{HERDR_MANIFEST_URL:-{latest}/install-manifest.json}}"',
        "distribution/install.sh",
    )
    # A preview.json default also makes install.ps1 select the preview channel.
    install_ps1 = replace_once(
        (distribution / "install.ps1").read_text(encoding="utf-8"),
        "[string]$ManifestUrl = $env:HERDR_MANIFEST_URL,",
        "[string]$ManifestUrl = $(if ($env:HERDR_MANIFEST_URL) { $env:HERDR_MANIFEST_URL } "
        f'else {{ "{latest}/preview.json" }}),',
        "distribution/install.ps1",
    )
    install_cmd = replace_once(
        (distribution / "install.cmd").read_text(encoding="utf-8"),
        'set "INSTALLER_URL=https://herdr.dev/install.ps1"',
        f'set "INSTALLER_URL={latest}/install.ps1"',
        "distribution/install.cmd",
    )
    install_cmd = install_cmd.replace("\r\n", "\n").replace("\n", "\r\n")
    return {"install.sh": install_sh, "install.ps1": install_ps1, "install.cmd": install_cmd}


def write_checksums(output: Path) -> None:
    lines = [
        f"{sha256_file(path)}  {path.name}"
        for path in sorted(output.iterdir(), key=lambda item: item.name)
        if path.is_file() and path.name != "SHA256SUMS"
    ]
    (output / "SHA256SUMS").write_text("\n".join(lines) + "\n", encoding="utf-8")


def cmd_collect(args: argparse.Namespace) -> int:
    targets = [platform["platform"] for platform in select("builds", parse_opt_in(args.opt_in))]
    digests = collect(Path(args.artifacts), Path(args.output), targets)
    Path(args.sha_json).write_text(json.dumps(digests, indent=2) + "\n", encoding="utf-8")
    return 0


def cmd_restrict_manifest(args: argparse.Namespace) -> int:
    path = Path(args.manifest)
    targets = json.loads(Path(args.sha_json).read_text(encoding="utf-8"))
    manifest = restrict_manifest(json.loads(path.read_text(encoding="utf-8")), targets)
    path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    return 0


def cmd_installers(args: argparse.Namespace) -> int:
    output = Path(args.output)
    manifest = json.loads(Path(args.manifest).read_text(encoding="utf-8"))
    (output / "install-manifest.json").write_text(
        json.dumps(installer_manifest(manifest), indent=2) + "\n", encoding="utf-8"
    )
    for name, content in fork_installers(args.repo).items():
        (output / name).write_bytes(content.encode("utf-8"))
    write_checksums(output)
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(required=True)

    collect_parser = sub.add_parser("collect", help="verify and copy platform binaries")
    collect_parser.add_argument("--artifacts", required=True)
    collect_parser.add_argument("--output", required=True)
    collect_parser.add_argument("--sha-json", required=True)
    collect_parser.add_argument("--opt-in", default="", help="comma-separated matrix switches, such as macos")
    collect_parser.set_defaults(func=cmd_collect)

    restrict_parser = sub.add_parser("restrict-manifest", help="limit the current build to the collected platforms")
    restrict_parser.add_argument("--manifest", required=True)
    restrict_parser.add_argument("--sha-json", required=True)
    restrict_parser.set_defaults(func=cmd_restrict_manifest)

    installers_parser = sub.add_parser("installers", help="write installer assets and SHA256SUMS")
    installers_parser.add_argument("--repo", required=True)
    installers_parser.add_argument("--manifest", required=True)
    installers_parser.add_argument("--output", required=True)
    installers_parser.set_defaults(func=cmd_installers)

    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
