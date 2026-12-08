# AGENTS.md

Instructions for coding agents working in this repository. Humans: see [CONTRIBUTING.md](CONTRIBUTING.md); this file adds what an agent needs on top of it.

## Project

VajraDB is an open-source time-series historian for industrial data, written in Rust (2024 edition) under Apache 2.0. It stores one series per tag and compresses it to a guaranteed per-tag error. It is early: the library's `codec`, `file`, `catalog`, `snapshot`, `archive` and `query` modules and the `vajradb-server` binary exist.

Read before changing anything non-trivial:
- [docs/design.md](docs/design.md): where the design is heading (data model, storage, queries, connectors, prior art).
- [docs/compression.md](docs/compression.md): what the codec does today, its guarantees, decisions and open questions.

## Layout

- `Cargo.toml`: the `vajradb` library and the workspace; binaries live in `crates/` (`default-members` makes `cargo test` at the root cover them all).
- `src/lib.rs`: the library's root.
- `src/codec.rs`: error-bounded compression: `swinging_door` (Swing filter) and `pla` (optimal disjoint segments) for continuous tags, `deadband` (step tags), each a streaming struct (`SwingingDoor`, `Pla`, `Deadband`: `push`, `finish`) with a slice function over it, `default_step`, readers `interpolate` and `hold`, and the `synthetic` test signal. Unit tests live at the bottom.
- `src/file.rs`: kept points as Arrow record batches (`t` Int64; `v` Int64 grid steps, or with step 0 stored exactly: Int64 at the data's own decimals, or Float64) written to and read from Vortex and Parquet, synchronously (Vortex runs on a `SingleThreadRuntime`). The step is a per-tag setting, not stored in the file.
- `src/catalog.rs`: the catalog subsystem: `Codec`, `Settings` (validated) and the tags, stored in `catalog.tsv` (tag, codec, dev, step per line), rewritten atomically on each change.
- `src/snapshot.rs`: the snapshot subsystem: each tag's current value and unsealed points with their quality (OPC UA status codes; the codec runs per stretch of equal quality), a write-ahead log synced before each write is acknowledged and replayed on open, late points (not after the tag's current value) kept exactly and apart, `seal`, which hands blocks to the archive (a late block per tag too), and `resume`, which gives a tag its last sealed point after a restart. Its kill test re-runs the test binary as a writer and SIGKILLs it.
- `src/archive.rs`: the archive subsystem: one data file per seal, in the archive's `file::Format` (Vortex or Parquet; files are read by extension, so formats can mix) (`tag`, `t`, `v` as whole numbers, `q`) plus a summary file per data file (decoding, row range, count, first, last, min, max, time-weighted integral per tag), written atomically and named by content hash so re-delivered blocks are no-ops; late blocks go to `<seq>.late.<ext>` files read in sequence order (`read_late`).
- `src/query.rs`: the historian queries on a `Series` (a tag's archive points then its unsealed ones): `recorded`, `at`/`interpolated`, `plot`, `time_weighted`; `Series::of` merges late points in with brackets that keep the bound (`merge`).
- `crates/vajradb-server`: the historian binary (axum): catalog, snapshot and archive behind HTTP/JSON (`/tags`, `/points`, `/snapshot`, `/recorded`, `/interpolated`, `/plot`, `/time-weighted`), sealing every `--seal-every` seconds and on SIGTERM/Ctrl-C. `tests/restart.rs` runs the binary, kills and restarts it.
- `examples/ratio.rs`: points kept and bytes per point at each error bound, on a synthetic signal or a CSV file.
- `scripts/public-datasets.sh`: downloads the public datasets (cached in `target/datasets`) and runs the ratio example on each.
- `book.toml`, `docs/SUMMARY.md`: the docs as an mdBook, published to vajradb.github.io/vajradb/ by `.github/workflows/docs.yml` together with `assets/` (the landing site at vajradb.github.io loads the logo from there). A new page in `docs/` goes in `SUMMARY.md`.
- `docs/`: an mdBook (`book.toml` at the root, `docs/SUMMARY.md` lists the chapters): the user guide in `docs/user/`, and the design and compression docs; `docs/design.md` describes the binaries planned around this crate (Deployment) and the subsystems inside the server (Internals). `assets/`: logos (generated SVGs, PNGs rendered with `rsvg-convert`).

## Commands

```sh
cargo build
cargo test
cargo run --release --example ratio
```

Before every commit, run what CI runs; all three must pass:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## Rules

- **The error bound is the product.** Any change to a codec must keep every reconstructed value within `dev` of its input. Extend the bound tests in `src/codec.rs` (all steps: 0, the default, 2 × `dev`) rather than weakening them, and report `cargo run --release --example ratio` before and after.
- **Keep the file format replaceable.** Only `src/file.rs` may call Vortex or Parquet APIs; other modules work with Arrow record batches. Don't make a query depend on a format-specific feature without an Arrow fallback. See "The file format is an implementation detail" in docs/design.md.
- **Keep it simple.** No abstraction until a second use needs it. No new dependency for what a few lines can do; a dependency that a design decision calls for (for example Vortex or Parquet, see docs/design.md) is fine.
- **Document guarantees.** Public items say what they guarantee and when they panic.
- **Every behaviour change has a test**, and updates `docs/` (the user guide too, when users would notice) and the README when it changes what they say. A new page goes in `docs/SUMMARY.md`.
- **Decisions go in the docs.** A design decision is recorded in `docs/design.md` or `docs/compression.md`, not only in an issue or a commit.

## Commits and issues

- **Workflow:** while there is a single maintainer, commit directly to `main` after the checks above pass. Don't open branches or pull requests unless asked. Don't push unless asked.
- **Messages:** imperative subject without an issue number ("Add deadband codec"), a body that says why, and trailers at the end: `Fixes: #N` to close an issue, `Refs: #N` to mention one. See the Tracker section of CONTRIBUTING.md.
- **Sign off** every commit (`git commit -s`, DCO). Use the configured git identity only; add no AI co-author trailers or "generated with" lines.
- **Issues:** work is planned as `epic` issues with sub-issues. Pick up the next open sub-issue whose dependencies (`Depends on:`) are closed. Deferred work becomes a new sub-issue under the right epic, not a TODO in code. No issue numbers in code comments.

## Public repository

Everything here is public. Never commit secrets, personal contact details, or private planning notes. Security issues are reported privately (SECURITY.md), never in public issues.
