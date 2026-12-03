#!/usr/bin/env python3
"""Check public backend crates without resolving the private Axiom UI workspace.

Cargo resolves all workspace members even with -p. These are unchanged source
copies plus the repository's shared dependencies/profiles and lockfile; there
are no replacement libraries or source edits. Full desktop gates run locally
where the pinned Axiom checkout is accessible.
"""
import argparse
import pathlib
import shutil
import subprocess
import sys
import tempfile

# On macOS, vkore-lfm builds virtio-accel's Core ML bridge, which names types
# that first appear in this SDK.
COREML_SDK = 26


def sdk_too_old_for_coreml():
    """This host's macOS SDK version if vkore-lfm cannot build against it."""
    if sys.platform != "darwin":
        return None
    version = subprocess.check_output(
        ["xcrun", "--sdk", "macosx", "--show-sdk-version"], text=True
    ).strip()
    return version if int(version.split(".")[0]) < COREML_SDK else None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("clippy", "test"))
    args = parser.parse_args()
    root = pathlib.Path(__file__).resolve().parents[1]
    # Every path dependency of a member is listed too, optional ones included:
    # Cargo loads its manifest whether or not the feature is on.
    members = ["vkore-devices", "vkore-lfm", "vkore-vm", "vkore-volume", "vkored"]
    source = (root / "Cargo.toml").read_text()
    shared = source[source.index("[workspace.package]"):source.index('[patch.')]
    profiles = source[source.index("[workspace.lints.rust]"):].replace('[profile.dev.package.vkore-ui]\nopt-level = 2\n', "")
    with tempfile.TemporaryDirectory(prefix="vkore-backend-") as temporary:
        work = pathlib.Path(temporary)
        for name in members:
            shutil.copytree(root / "crates" / name, work / "crates" / name)
        (work / "Cargo.toml").write_text(
            '[workspace]\nresolver = "3"\nmembers = ['
            + ", ".join(f'"crates/{name}"' for name in members)
            + "]\n\n" + shared + profiles
        )
        shutil.copyfile(root / "Cargo.lock", work / "Cargo.lock")
        shutil.copyfile(root / "rust-toolchain.toml", work / "rust-toolchain.toml")
        command = ["cargo", args.command, "--workspace"]
        old_sdk = sdk_too_old_for_coreml()
        if old_sdk:
            print(
                f"NOT CHECKED: vkore-lfm. Its Core ML backend needs the macOS "
                f"{COREML_SDK} SDK, and this host has {old_sdk}.",
                flush=True,
            )
            command += ["--exclude", "vkore-lfm"]
        if args.command == "clippy":
            command += ["--all-targets", "--", "-D", "warnings"]
        subprocess.run(command, cwd=work, check=True)


if __name__ == "__main__":
    main()
