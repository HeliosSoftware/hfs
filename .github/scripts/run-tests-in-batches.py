#!/usr/bin/env python3
"""Build and run a `cargo test` selection in batches, deleting each batch's
test executables before the next one is built.

    python .github/scripts/run-tests-in-batches.py ARGS_FILE [--batch-size N]
        -- <cargo package and feature arguments>

ARGS_FILE holds docker-free-tests.py's output, one argument per line: the
target selection (`--lib`, `--bins`, `--test <name>`), then `--` and the test
harness's arguments. `--lib`/`--bins` are the first batch; the `--test`
targets follow, N at a time.

Every integration test target links its own copy of the FHIR crates, a few
hundred MB each, and there are over 400 of them. Built all at once they fill
the disk of a GitHub-hosted Windows runner; in batches, the peak no longer
grows with the number of targets. Libraries and the packages' own binaries
are kept, so later batches do not compile them again.

A batch that fails does not stop the ones after it: every test runs, and the
exit status is 1 if any batch failed.
"""

import argparse
import json
import shutil
import subprocess
import sys
import time
from pathlib import Path


def parse_selection(args_file: Path) -> tuple[list[str], list[str], list[str]]:
    """The `--lib`/`--bins` flags, the integration target names and the test
    harness's arguments. Anything unexpected is an error: ignoring it would
    silently drop tests."""
    args = args_file.read_text(encoding="utf-8").split("\n")
    args = [a.strip() for a in args if a.strip()]
    split = args.index("--") if "--" in args else len(args)
    flags: list[str] = []
    names: list[str] = []
    selection = iter(args[:split])
    for a in selection:
        if a in ("--lib", "--bins"):
            flags.append(a)
        elif a == "--test":
            names.append(next(selection))
        else:
            sys.exit(f"{args_file}: unexpected argument {a!r}")
    if not flags and not names:
        sys.exit(f"{args_file}: selects no test targets")
    return flags, names, args[split + 1 :]


def build(cargo_args: list[str]) -> tuple[bool, list[Path]]:
    """Build a batch. Returns whether it succeeded and the test executables."""
    # Diagnostics are still rendered, on stderr; stdout is JSON only.
    cmd = ["cargo", "test", *cargo_args, "--no-run", "--message-format=json-render-diagnostics"]
    executables = []
    with subprocess.Popen(cmd, stdout=subprocess.PIPE, text=True, encoding="utf-8") as proc:
        for line in proc.stdout:
            if not line.startswith("{"):
                continue
            msg = json.loads(line)
            # `profile.test` leaves out the packages' own binaries, which are
            # built for CARGO_BIN_EXE_* and shared between batches.
            if (
                msg.get("reason") == "compiler-artifact"
                and msg["profile"]["test"]
                and msg.get("executable")
            ):
                executables.append(Path(msg["executable"]))
    return proc.returncode == 0, executables


def delete(executables: list[Path]) -> float:
    """Delete the executables; returns the GB freed."""
    freed = 0
    for exe in executables:
        try:
            size = exe.stat().st_size
            exe.unlink()
            freed += size
        except OSError as e:
            # Windows cannot delete a file still in use. One left behind only
            # costs its own size.
            print(f"::warning::could not delete {exe}: {e}", flush=True)
    return freed / 1e9


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("args_file", type=Path)
    parser.add_argument("--batch-size", type=int, default=60)
    parser.add_argument("cargo_args", nargs="*", help="after `--`: e.g. --workspace --all-features")
    opts = parser.parse_args()
    if opts.batch_size < 1:
        parser.error("--batch-size must be at least 1")

    flags, names, harness = parse_selection(opts.args_file)
    batches = [flags] if flags else []
    for i in range(0, len(names), opts.batch_size):
        batches.append([a for n in names[i : i + opts.batch_size] for a in ("--test", n)])

    failed = []
    build_s = test_s = 0.0
    lowest_free = float("inf")
    for number, selection in enumerate(batches, 1):
        label = f"batch {number}/{len(batches)}"
        cargo_args = [*opts.cargo_args, *selection]

        print(f"::group::{label}: build", flush=True)
        start = time.monotonic()
        built, executables = build(cargo_args)
        took = time.monotonic() - start
        build_s += took
        print("::endgroup::", flush=True)
        # Free space is at its lowest here: built, nothing deleted yet.
        free = shutil.disk_usage(".").free / 1e9
        lowest_free = min(lowest_free, free)
        print(
            f"{label}: built {len(executables)} test executables in {took / 60:.1f} min, "
            f"{free:.0f} GB free",
            flush=True,
        )

        if built:
            start = time.monotonic()
            run = ["cargo", "test", *cargo_args, "--no-fail-fast", "--", *harness]
            if subprocess.run(run).returncode != 0:
                failed.append(f"{label}: tests failed")
            took = time.monotonic() - start
            test_s += took
            print(f"{label}: ran in {took / 60:.1f} min", flush=True)
        else:
            failed.append(f"{label}: build failed, its tests did not run")

        print(f"{label}: deleted {delete(executables):.1f} GB of test executables", flush=True)

    print(
        f"build: {build_s / 60:.0f} min, tests: {test_s / 60:.0f} min, "
        f"lowest free disk space after a build: {lowest_free:.0f} GB",
        flush=True,
    )
    for f in failed:
        print(f"::error::{f}", flush=True)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
