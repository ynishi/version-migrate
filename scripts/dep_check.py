#!/usr/bin/env python3
"""Dependency checks that need their own toolchain and lockfile.

Usage (through the Makefile; run with `python3 -I`):

    python3 -I scripts/dep_check.py msrv
    python3 -I scripts/dep_check.py minimal-versions check
    python3 -I scripts/dep_check.py minimal-versions test

msrv                       can the library be built with the declared `rust-version`?
minimal-versions check     do the declared lower bounds resolve and build?
minimal-versions test      ... and do the tests pass with them?

The checks run in a copy of the repository (a temporary directory), so the
developer's own Cargo.lock is neither read nor written. The last line printed
is the result: `PASS: ...; NOT RUN: ...` or `FAIL: ...; PASS: ...; NOT RUN: ...`.
A failure exits with a non-zero status.

Python 3.11 or later, standard library only.
"""

import os
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

# Nightly used for `-Z direct-minimal-versions`. Pinned by date; update by hand.
NIGHTLY = "nightly-2026-07-07"

# `CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS=fallback` needs cargo 1.84 or later.
MIN_CARGO_FOR_MSRV_RESOLVE = (1, 84)

REPO = Path(__file__).resolve().parent.parent


def read_msrv() -> str:
    with open(REPO / "Cargo.toml", "rb") as f:
        manifest = tomllib.load(f)
    return manifest["workspace"]["package"]["rust-version"]


def installed_toolchains() -> list[str]:
    out = subprocess.run(
        ["rustup", "toolchain", "list"], capture_output=True, text=True, check=True
    ).stdout
    return [line.split()[0] for line in out.splitlines() if line.strip()]


def is_installed(name: str, installed: list[str]) -> bool:
    # `rustup toolchain list` prints `<name>-<host triple>`; a host triple starts
    # with a letter, so `nightly` does not match `nightly-2026-07-07-...`.
    for entry in installed:
        if entry == name:
            return True
        if entry.startswith(name + "-") and entry[len(name) + 1 :][:1].isalpha():
            return True
    return False


def ensure_toolchains(names: list[str]) -> bool:
    installed = installed_toolchains()
    for name in names:
        if is_installed(name, installed):
            continue
        print(f"== installing toolchain {name} (not in `rustup toolchain list`)", flush=True)
        rc = subprocess.run(
            ["rustup", "toolchain", "install", "--profile", "minimal", "--no-self-update", name]
        ).returncode
        if rc != 0:
            return False
    return True


def cargo_version(toolchain: str) -> tuple[int, int]:
    out = subprocess.run(
        ["cargo", f"+{toolchain}", "--version"], capture_output=True, text=True, check=True
    ).stdout
    m = re.match(r"cargo (\d+)\.(\d+)", out)
    if not m:
        raise RuntimeError(f"cannot read the cargo version from: {out!r}")
    return int(m.group(1)), int(m.group(2))


def copy_repo(dest: Path) -> None:
    """Copy tracked files and untracked, not-ignored files (not Cargo.lock, not target/)."""
    out = subprocess.run(
        ["git", "ls-files", "-co", "--exclude-standard", "-z"],
        cwd=REPO,
        capture_output=True,
        check=True,
    ).stdout
    for raw in out.split(b"\0"):
        if not raw:
            continue
        rel = os.fsdecode(raw)
        src = REPO / rel
        if not src.is_file():
            # in the index but deleted in the working tree
            continue
        dst = dest / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst, follow_symlinks=False)


class Stage:
    def __init__(self, name: str, argv: list[str], env: dict[str, str] | None = None):
        self.name = name
        self.argv = argv
        self.env = env or {}


def run_stages(stages: list[Stage], workdir: Path, base_env: dict[str, str]) -> int:
    passed: list[str] = []
    failed: list[str] = []
    for i, stage in enumerate(stages):
        print(f"== stage {stage.name}: {' '.join(stage.argv)}", flush=True)
        env = {**base_env, **stage.env}
        rc = subprocess.run(stage.argv, cwd=workdir, env=env).returncode
        if rc == 0:
            passed.append(stage.name)
            continue
        failed.append(stage.name)
        rest = [s.name for s in stages[i + 1 :]]
        return report(failed, passed, rest)
    return report(failed, passed, [])


def report(failed: list[str], passed: list[str], not_run: list[str]) -> int:
    fmt = lambda names: ",".join(names) if names else "none"  # noqa: E731
    if failed:
        print(f"FAIL: {fmt(failed)}; PASS: {fmt(passed)}; NOT RUN: {fmt(not_run)}", flush=True)
        return 1
    print(f"PASS: {fmt(passed)}; NOT RUN: {fmt(not_run)}", flush=True)
    return 0


def main(argv: list[str]) -> int:
    if argv[:1] == ["msrv"] and len(argv) == 1:
        mode, sub = "msrv", ""
    elif argv[:1] == ["minimal-versions"] and argv[1:] in (["check"], ["test"]):
        mode, sub = "minimal-versions", argv[1]
    else:
        print(__doc__, file=sys.stderr)
        return 2

    # The stage list is the only place that names the stages; every report
    # derives its names from it.
    msrv = read_msrv()
    if mode == "msrv":
        toolchains = ["stable", msrv]
        stages = [
            Stage(
                "resolve",
                ["cargo", "+stable", "generate-lockfile"],
                {"CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS": "fallback"},
            ),
            Stage("check-all-features", ["cargo", f"+{msrv}", "check", "--workspace", "--all-features", "--locked"]),
            Stage("check-default", ["cargo", f"+{msrv}", "check", "--workspace", "--locked"]),
        ]
    else:
        toolchains = ["stable", NIGHTLY]
        stages = [
            Stage("resolve", ["cargo", f"+{NIGHTLY}", "update", "-Z", "direct-minimal-versions"]),
            Stage("check", ["cargo", "+stable", "check", "--workspace", "--all-features", "--all-targets", "--locked"]),
        ]
        if sub == "test":
            stages += [
                Stage("test-all-features", ["cargo", "+stable", "test", "--workspace", "--all-features", "--locked"]),
                Stage("test-default", ["cargo", "+stable", "test", "--workspace", "--locked"]),
            ]

    names = [stage.name for stage in stages]

    if not ensure_toolchains(toolchains):
        return report(["toolchain-install"], [], names)

    if mode == "msrv":
        stable = cargo_version("stable")
        if stable < MIN_CARGO_FOR_MSRV_RESOLVE:
            print(
                f"cargo +stable is {stable[0]}.{stable[1]}; resolving against the MSRV "
                f"needs {MIN_CARGO_FOR_MSRV_RESOLVE[0]}.{MIN_CARGO_FOR_MSRV_RESOLVE[1]} or later",
                file=sys.stderr,
            )
            return report(names[:1], [], names[1:])

    base_env = dict(os.environ)
    base_env["CARGO_TARGET_DIR"] = str(REPO / "target" / "dep-check" / mode)

    with tempfile.TemporaryDirectory(prefix="dep-check-") as tmp:
        work = Path(tmp)
        copy_repo(work)
        return run_stages(stages, work, base_env)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
