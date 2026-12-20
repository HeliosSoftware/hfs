---
name: docker-and-release
description: Work on Docker images or release workflows for this project. Use for the generic Dockerfile, BINARY_NAME builds, container runtime assumptions, cargo-release, workspace version bumps, GitHub Releases, release artifacts, and pysof wheel/PyPI publishing.
---

# Docker and Release

Use this for Docker packaging and release process work.

## Docker

The generic Dockerfile supports all server binaries through the `BINARY_NAME` build
argument. It is **runtime-only** — it compiles nothing, and copies an
already-built binary out of the build context. So the context must be staged
first; building against the repo root fails with
`mv: cannot stat '/app/<binary>': No such file or directory` (and transfers
the whole workspace, `target/` included, on the way to that error).

```bash
# 1. Build the binary. Add whatever features the image needs — the helios-hfs
#    default set is R4,sqlite,ui, so e.g. a postgres deployment needs more:
cargo build --release -p helios-hfs --features postgres,s3

# 2. Stage a context holding the binary (plus data/ for the hfs image only).
mkdir -p docker-context
cp target/release/hfs docker-context/
cp -r data docker-context/data

# 3. Build against the staged context, keeping the root Dockerfile.
docker build -f Dockerfile --build-arg BINARY_NAME=hfs -t hfs docker-context
```

Other binaries follow the same three steps with a different `BINARY_NAME`,
`EXPOSE_PORT`, and no `data/`:

```bash
docker build -f Dockerfile --build-arg BINARY_NAME=sof-server \
  --build-arg EXPOSE_PORT=8080 -t sof-server docker-context
docker build -f Dockerfile --build-arg BINARY_NAME=fhirpath-server \
  --build-arg EXPOSE_PORT=3000 -t fhirpath-server docker-context
```

`docker/bulk-submit/stage-context.sh` is a worked example of steps 1–2.

Build arguments:

| Arg | Default | Purpose |
|---|---|---|
| `BINARY_NAME` | none (required) | Binary in the context; installed as `/app/server`; build fails if unset |
| `EXPOSE_PORT` | `8080` | `EXPOSE`d port — CI uses `3000` for fhirpath-server, `8090` for hts |
| `BOOTSTRAP_DIR` | `""` | Sets `HTS_BOOTSTRAP_DIR`; the hts image bakes in `crates/hts/terminology-data` and points here for first-boot auto-import |

Container assumptions:

- Two stages, both pinned by digest (Dependabot bumps them): a `debian:13.7-slim` builder renames the binary to `/app/server` and creates `/data`; the runtime is `gcr.io/distroless/cc-debian13` (glibc, libgcc, libssl3, zlib, zstd, ca-certificates; `distroless/base` lacks libgcc_s).
- No shell: exec-form `ENTRYPOINT ["/app/server"]`, no `HEALTHCHECK` (probe `/health` from the orchestrator). For a shell, build with the `cc-debian13:debug` base and `--entrypoint sh`.
- Runtime user is numeric `USER 1000:1000` (no named user).
- Default exposed port is `8080` (overridable via `EXPOSE_PORT`).
- Server host variables are set to `0.0.0.0` inside the container: `HFS_SERVER_HOST`, `SOF_SERVER_HOST`, `FHIRPATH_SERVER_HOST`, and `HTS_SERVER_HOST`. `hfs` logs a warning at startup on that bind while `HFS_AUTH_ENABLED` is off.
- `HFS_DATABASE_URL` defaults to `:memory:`. `/data` (a `VOLUME`) is the only writable directory, so the image sets `HTS_DATABASE_URL=/data/hts.db`, `HFS_BULK_EXPORT_OUTPUT_DIR=/data/bulk-export`, `HFS_BULK_SUBMIT_OUTPUT_DIR=/data/bulk-submit` and `HFS_EXPORT_DIR=/data/exports`. `HFS_DATA_DIR` stays `/app/data` (shipped search parameters).
- Only the `hfs` image ships `data/` (the search-parameter definitions); CI gates this behind `include_data`. Without it the server falls back to a handful of embedded search parameters.

`.github/workflows/docker-lint.yml` runs hadolint (`.hadolint.yaml`), `docker build --check` and Trivy on PRs that touch the Dockerfile.

CI builds these images in the `docker-build` job of `ci.yml`, on tags only. It
downloads the binary as an artifact, stages `docker-context/` exactly as above,
and builds with `context: docker-context`. Note that a `.dockerignore` at the
repo root does **not** apply to those builds — Docker reads `.dockerignore` from
the build-context root, so the repo-root file only guards accidental
root-context builds.

## Release Process

The workspace uses `cargo-release` for workspace-wide version bumps. All crates share the same version.

```bash
# Dry run
cargo release patch --dry-run

# Execute: bumps versions, commits, tags, publishes to crates.io, and pushes
cargo release patch --execute
```

After the tag is pushed, GitHub Actions:

- Builds release artifacts.
- Creates a GitHub Release.
- Builds pysof wheels for Linux, Windows, and macOS.
- Publishes pysof to PyPI.

See `RELEASING.md` for complete release details.

## Release runners (`release` label)

Every self-hosted job that builds or publishes a release asks for the
`release` label as well as its OS label (#2743): `release-build.yml`'s `build`
job on a tag (`[self-hosted, Linux, release]`, and
`[self-hosted, macOS, release]` for the macOS leg), and `ci.yml`'s
`publish-pypi`, `release`, `docker-build` and `docker-manifests`.

- **The label must exist before this lands.** Until at least one online Linux
  agent and one macOS agent carry `release`, those jobs stay queued and the
  tag never releases.
- **Release agents must not run pull-request jobs.** GitHub gives a job to any
  runner that has all the labels it asks for, so a
  `[self-hosted, Linux, release]` agent also takes the pool's
  `[self-hosted, Linux]` jobs, and a pull request can edit a workflow to ask
  for `release`. The label alone does not keep them apart: put the release
  agents in their own runner group whose access is limited to the release
  workflows on `v*` tags, and do not add the label to an agent of the shared
  pool.
- They need what the pool agents have for these jobs: clang and lld, `uv` with
  Python 3.10 to 3.14, `twine` in `/home/github/.local/bin`, `file`,
  binutils, `zip`, and the `DOCKER_HOST` daemon for the image jobs.
- A pull request that changes `release-build.yml` still runs its four legs, on
  the shared pool (`pr_runner` in the matrix). Do not point `pr_runner` or any
  `pull_request` job at `release`.
- Cached tools are checked on every run: the LLVM 19 and zig archives are kept
  in `RUNNER_TOOL_CACHE`, verified against the sha256 pinned in the workflow,
  and unpacked into `RUNNER_TEMP`; `cargo-xwin` and `cargo-zigbuild` are
  installed into `RUNNER_TEMP` each run. The Rust toolchain comes from
  `dtolnay/rust-toolchain` (rustup checks each component's sha256 when it
  downloads it), and the Docker steps use the `docker/*` actions.
