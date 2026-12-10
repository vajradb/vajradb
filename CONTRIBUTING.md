# Contributing to VajraDB

Thanks for your interest. VajraDB is early: compression, storage, queries, the server, the MQTT and OPC UA connectors and the command-line tool exist, but nothing is released yet. That makes now a good time to shape the design, and a bad time to expect stable APIs.

By taking part you agree to follow the [Code of Conduct](CODE_OF_CONDUCT.md). To report a security issue, follow [SECURITY.md](SECURITY.md) instead of opening a public issue.

## Where to start

- Read [docs/design.md](docs/design.md) for where the project is heading and [docs/compression.md](docs/compression.md) for what exists, including its open questions.
- Browse the [epics](https://github.com/vajradb/vajradb/issues?q=is%3Aissue+is%3Aopen+label%3Aepic) for planned work, and issues labelled `good first issue` or `help wanted`.
- **Real plant data** is the most useful contribution right now. If you can share a dataset (or know a public one), open an issue.

## Before you write code

- **Small fixes** (typos, docs, obvious bugs): open a pull request directly.
- **Anything larger** (a new codec, a format change, a new dependency, a public API change): open an issue first so the approach can be agreed before you spend time on it.
- **Compression changes** must keep the error bound. Add or extend a test that checks it, and report the ratio before and after (`cargo run --release -p vajradb-cli -- bench`).

## Development

You need a recent stable Rust toolchain ([rustup](https://rustup.rs)), a C compiler and libclang (`libclang-dev` on Debian and Ubuntu, `clang-devel` on Fedora): a Vortex dependency generates bindings at build time. The code is a Cargo workspace (2024 edition) with every crate under `crates/` (see Layout in the [README](README.md)). Dependency versions are set once, in the root `Cargo.toml`; a crate lists what it uses with `workspace = true`. Commands below run from the root and cover every crate.

```sh
cargo build
cargo test
cargo run --release -p vajradb-cli -- bench
```

Before opening a pull request, run what CI runs:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

or `make check`, which runs the same three. The [Makefile](Makefile) has shortcuts for the other commands too (`make` lists them).

CI also builds the container images ([Dockerfile](Dockerfile)), amd64 only and not pushed, each checked by running its program's `--help`. On every push and pull request it builds them the way releases do (`BINARY=prebuilt`), from the debug binaries its tests just built, which takes seconds. Only when the build's own inputs change (`Dockerfile`, its Rust image included, `.dockerignore` or `Cargo.lock`) does a second job build them from source, with its layers in GitHub's cache. To check the first locally after `cargo test`:

```sh
mkdir -p binaries/amd64/data
for b in vajradb-server vajradb-mqtt vajradb-opcua vajradb-modbus; do strip -o binaries/amd64/$b target/debug/$b; done
docker build --build-arg BINARY=prebuilt --build-context binaries=binaries --target mqtt -t vajradb-mqtt .
```

Built on a newer Linux than Debian 13, the binaries need a newer glibc than the image has; CI's do not.

### Code style

- `rustfmt` formatting and no clippy warnings.
- Keep it simple: no abstraction until a second use needs it, and no new dependency for what a few lines can do.
- Document public items. Say what a function guarantees (such as an error bound) and when it panics.
- Every behaviour change comes with a test.

## Pull requests

- One logical change per pull request; keep it small enough to review in one sitting.
- Write commit messages in the imperative mood ("Add deadband codec", not "Added…"), with a body explaining *why* when it isn't obvious.
- Update the docs in `docs/` and the README when behaviour or design changes.
- Fill in the pull request template. CI must pass before review.
- A maintainer will review it. Expect questions; they're about the code, not you.

## Cutting a release

Maintainers release from `main`; pushing a version tag does the rest (`.github/workflows/release.yml`). Choose the version by the [versioning policy](docs/design.md#versioning): from 0.1, a release that breaks the binaries' options, the HTTP API or the data directory raises the minor version while it is 0.x, any other the patch version. Every change users would notice goes under `## [Unreleased]` in [CHANGELOG.md](CHANGELOG.md) as it lands.

1. Set the new version in the root `Cargo.toml` (`[workspace.package] version`) and in `python/pyproject.toml` (the Python client's; a test checks they agree), and run `cargo build` so `Cargo.lock` follows.
2. In `CHANGELOG.md`, rename `## [Unreleased]` to `## [X.Y.Z] - YYYY-MM-DD` (today's date) start a new empty `## [Unreleased]` above it, and add the version's link at the bottom (`[X.Y.Z]: https://github.com/vajradb/vajradb/releases/tag/vX.Y.Z`).
3. Run `make check` and `make python`, then commit the files: `git commit -s -m "Release X.Y.Z"`, and push `main`.
4. Tag that commit and push the tag:

   ```sh
   git tag -a vX.Y.Z -m "VajraDB X.Y.Z"
   git push origin vX.Y.Z
   ```

The workflow runs CI's checks, refuses a tag that is not the workspace version, builds `vajradb-server`, `vajradb-cli`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus` for `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` (on native runners), archives each target's binaries with the LICENSE and README as `vajradb-X.Y.Z-<target>.tar.gz` with a `.sha256` file, and publishes a GitHub release with them, its notes taken from the version's CHANGELOG section, then the server's and the connectors' images from the x86_64 and aarch64 binaries in those archives, pushed to `ghcr.io/vajradb/vajradb`, `ghcr.io/vajradb/vajradb-mqtt`, `ghcr.io/vajradb/vajradb-opcua` and `ghcr.io/vajradb/vajradb-modbus` as the version and `latest`, and last the Python client to PyPI (`vajradb`), by Trusted Publishing: PyPI trusts the job `pypi` of `release.yml` in this repository, in the GitHub environment `pypi`, so no token is stored. A version with a suffix, such as `0.1.0-rc.1`, is published as a pre-release, and its images do not move `latest`: cut one first when the workflow has changed. If it fails, fix the cause on `main`, delete the tag (`git push origin :vX.Y.Z`, `git tag -d vX.Y.Z`), and tag again.

## Tracker

Work is tracked in this repository's GitHub issues. Each feature is an issue labelled `epic`, and its sub-issues are the deliverables and decisions, each small enough to land in one change. Open design questions are labelled `question`. This section is the only place that names the tracker; elsewhere, say "file an issue".

- **Referencing an issue:** keep the issue number out of the commit subject. Put it in a trailer at the end of the message: `Fixes: #12` closes the issue when the commit lands on `main`, and `Refs: #12` only mentions it. Use `Fixes` for the commit that completes the work, so the epic's progress stays current. Pull request bodies do the same.
- **No issue numbers in code comments.** A comment says why; the issue goes in the commit.
- **Deferred work** becomes a new sub-issue under the right epic, not a TODO in the code.

## Sign your commits (DCO)

VajraDB uses the [Developer Certificate of Origin](https://developercertificate.org/) instead of a contributor licence agreement. Sign off each commit to certify that you wrote the change or otherwise have the right to submit it under the project's license:

```sh
git commit -s
```

This adds a line like `Signed-off-by: Your Name <you@example.com>`, using your git name and email. To sign off commits you already made: `git rebase --signoff main`.

## License

VajraDB is licensed under the [Apache License 2.0](LICENSE). Contributions are accepted under the same license (Apache 2.0, section 5), with no CLA. Copyright stays with each contributor, so the project can't be relicensed without their consent.
