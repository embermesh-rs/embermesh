#!/usr/bin/env python3
"""Run cargo deny over every lockfile of this repository: cargo_deny.py

Checks advisories, licences, bans and sources for each Cargo.lock that git tracks, except those
inside vendor/, which cargo does not read. The rules are in deny.toml at the top of the repository;
a deny.toml beside a lockfile replaces its [advisories] for that lockfile.

cargo deny looks up advisories only for crates that come from a registry. The crates in vendor/ are
patched copies of crates.io releases, used by path, so it skips them. Here it gets the output of
`cargo metadata` with crates.io as the source of those crates, and so finds the advisories of the
release each copy was made from. An advisory that a local patch fixes goes on the ignore list, with
that reason. The last step proves that this works: a vendored crate with a known-bad version must
be refused. A path crate that is neither in vendor/ nor one of ours is refused too: cargo deny would
skip it without a word.

embermesh and ember-meshcore each have a copy of this file: change both.

Needs cargo-deny, a stable toolchain and the network. Exit code 1 if any check fails."""
import functools
import json
import os
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CRATES_IO = "registry+https://github.com/rust-lang/crates.io-index"
# For cargo in every workspace: fw-esp's rust-toolchain.toml selects the Espressif toolchain.
STABLE = {**os.environ, "RUSTUP_TOOLCHAIN": "stable"}
# A crate vendored in ember-meshcore (all its users have it), with an old version and its advisory.
KNOWN_BAD = ("curve25519-dalek", "4.1.2", "RUSTSEC-2024-0344")


def lockfiles():
    """The directories of the tracked lockfiles, without those of the vendored crates."""
    listed = subprocess.run(["git", "ls-files", "-z", "--", "Cargo.lock", "*/Cargo.lock"],
                            cwd=ROOT, check=True, capture_output=True, text=True).stdout
    return [Path(f).parent for f in listed.split("\0") if f and "vendor" not in Path(f).parts]


def metadata(directory):
    """`cargo metadata` of the workspace, with the vendored crates as if from crates.io."""
    # From the top directory, so that no .cargo/config.toml of a firmware workspace is read.
    out = subprocess.run(["cargo", "metadata", "--locked", "--all-features", "--format-version", "1",
                          "--manifest-path", str(directory / "Cargo.toml")],
                         cwd=ROOT, check=True, stdout=subprocess.PIPE, env=STABLE).stdout
    return as_crates_io(json.loads(out))


def is_vendored(package):
    """Whether the crate is in vendor/, here or in the ember-meshcore checked out beside this
    repository. A directory of that name anywhere else is not ours to trust."""
    path = Path(package["manifest_path"])
    return any(path.is_relative_to(top / "vendor")
               for top in (ROOT, ROOT.parent / "ember-meshcore"))


@functools.cache
def own_crates():
    """The directories of the crates of this repository and of ember-meshcore beside it: those that a
    workspace names in its Cargo.toml. cargo counts any path crate inside a workspace's directory as
    a member, so its own list would hold a copied crate too."""
    own = set()
    for workspace in {ROOT / d for d in lockfiles()} | {ROOT.parent / "ember-meshcore"}:
        if not (workspace / "Cargo.toml").is_file():
            continue  # ember-meshcore, where nothing here depends on it
        manifest = tomllib.loads((workspace / "Cargo.toml").read_text(encoding="utf-8"))
        if "package" in manifest:
            own.add(workspace)
        for member in manifest.get("workspace", {}).get("members", []):
            own.update(workspace.glob(member))
    return own


def strays(meta):
    """The path crates that are neither ours nor in a vendor/ directory: nothing would look for
    their advisories."""
    return [p["manifest_path"] for p in meta["packages"]
            if p["source"] is None and not is_vendored(p)
            and Path(p["manifest_path"]).parent not in own_crates()]


def as_crates_io(meta):
    """Names crates.io as the source of each crate under a vendor/ directory. Changes `meta`."""
    for package in meta["packages"]:
        if package["source"] is None and is_vendored(package):
            package["source"] = CRATES_IO
            read_index(f"{package['name']}@{package['version']}")
    return meta


@functools.cache
def read_index(crate):
    """Has cargo read the crates.io index entry of a vendored crate, which it has no reason to do by
    itself. cargo deny looks up there whether a release was yanked, and warns if it cannot."""
    with tempfile.TemporaryDirectory() as tmp:
        subprocess.run(["cargo", "info", "--quiet", "--registry", "crates-io", crate], cwd=tmp,
                       stdout=subprocess.DEVNULL, env=STABLE)


def deny(directory, meta, checks, config, **run):
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "metadata.json"
        path.write_text(json.dumps(meta))
        return subprocess.run(["cargo-deny", "--metadata-path", str(path),
                               "--manifest-path", str(directory / "Cargo.toml"),
                               "--config", str(config), "check", *checks], cwd=ROOT, **run)


def refuses_known_bad(directory, meta):
    """Whether cargo deny refuses `meta` with the vendored crate of KNOWN_BAD at its bad version."""
    name, version, advisory = KNOWN_BAD
    for package in meta["packages"]:
        if package["name"] == name and is_vendored(package):
            package["version"] = version
    done = deny(directory, meta, ["advisories"], ROOT / "deny.toml",
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    return done.returncode != 0 and advisory in done.stdout


def main():
    failed = []
    proved = False
    for directory in lockfiles():
        print(f"::group::cargo deny {directory / 'Cargo.lock'}", flush=True)
        meta = metadata(directory)
        for path in strays(meta):
            print(f"::error::{path} is not checked for advisories: a crate that is not ours belongs "
                  "in vendor/, one that is ours in the members of its workspace")
            failed.append(str(directory / "Cargo.lock"))
        own = directory / "deny.toml"
        if directory != Path() and (ROOT / own).exists():
            runs = [(["advisories"], own), (["bans", "licenses", "sources"], "deny.toml")]
        else:
            runs = [([], "deny.toml")]
        for checks, config in runs:
            if deny(directory, meta, checks, config).returncode != 0:
                failed.append(str(directory / "Cargo.lock"))
        print("::endgroup::", flush=True)
        if not proved and any(p["name"] == KNOWN_BAD[0] and is_vendored(p) for p in meta["packages"]):
            proved = refuses_known_bad(directory, meta)
    if failed:
        print(f"::error::refused: {', '.join(dict.fromkeys(failed))}")
    if not proved:
        print("::error::cargo deny did not refuse {} {}, vendored, for {}: vendored crates are not "
              "checked".format(*KNOWN_BAD))
    return 1 if failed or not proved else 0


if __name__ == "__main__":
    sys.exit(main())
