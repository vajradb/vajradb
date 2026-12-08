# AGENTS.md

Instructions for coding agents working in this repository. Humans: see [CONTRIBUTING.md](CONTRIBUTING.md); this file adds what an agent needs on top of it.

## Project

VajraDB is an open-source time-series historian for industrial data, written in Rust (2024 edition) under Apache 2.0. It stores one series per tag and compresses it to a guaranteed per-tag error. It is early: the library's `codec`, `file`, `catalog`, `snapshot`, `archive` and `query` modules, the `vajradb-server` binary (HTTP and Flight SQL), the `vajradb-connect` library, the `vajradb-mqtt` and `vajradb-opcua` connectors and the `vajradb-cli` tool exist.

Read before changing anything non-trivial:
- [docs/design.md](docs/design.md): where the design is heading (data model, storage, queries, connectors, prior art).
- [docs/compression.md](docs/compression.md): what the codec does today, its guarantees, decisions and open questions.

## Layout

- `Cargo.toml`: the workspace only: every crate is in `crates/`, and takes its version, edition, license and dependency versions from here (`workspace = true`). A new crate goes in `crates/<name>`.
- `crates/vajradb`: the core library; `src/lib.rs` is its root, with `lock`, the data directory's lock (an advisory file lock on `<dir>/lock`, held while the process runs). Its modules are flat files; split one into a folder only when it gains a second part. `tests/compat.rs` opens `tests/fixtures/data-0.1`, a data directory written by 0.1, and reads it back (the versioning policy in docs/design.md); its ignored `write_fixture` test regenerates the fixture, which is frozen once 0.1.0 is released.
- `crates/vajradb/src/codec.rs`: error-bounded compression: `swinging_door` (Swing filter) and `pla` (optimal disjoint segments) for continuous tags, `deadband` (step tags), each a streaming struct (`SwingingDoor`, `Pla`, `Deadband`: `push`, `finish`) with a slice function over it, `default_step`, readers `interpolate` and `hold`, and the `synthetic` test signal. Unit tests live at the bottom.
- `crates/vajradb/src/file.rs`: kept points as Arrow record batches (`t` Int64; `v` Int64 grid steps, or with step 0 stored exactly: Int64 at the data's own decimals, or Float64) written to and read from Vortex and Parquet (Parquet also as it goes, `ParquetWriter`), synchronously (Vortex runs on a `SingleThreadRuntime`). The step is a per-tag setting, not stored in the file.
- `crates/vajradb/src/catalog.rs`: the catalog subsystem: `Codec`, `Settings` (validated) and the tags, stored in `catalog.tsv` (tag, codec, dev, step per line), rewritten atomically on each change; the directory's time `Unit` (`s`, `ms`, `us`, `ns`) in `time_unit`, set when it is created (`Catalog::open_in`), milliseconds for a directory from before it.
- `crates/vajradb/src/snapshot.rs`: the snapshot subsystem: each tag's current value and unsealed points with their quality (OPC UA status codes; the codec runs per stretch of equal quality), a write-ahead log synced before each write is acknowledged and replayed on open, late points (not after the tag's current value) kept exactly and apart, `seal`, which hands blocks to the archive (a late block per tag too; a bounded tag's block carries its lossless form, `Block::raw`, read back from the log); `open` takes each tag's last sealed point and applies it before replaying the log, so a restart keeps current values and late points stay late. Its kill test re-runs the test binary as a writer and SIGKILLs it.
- `crates/vajradb/src/archive.rs`: the archive subsystem: one data file per seal, in the archive's `file::Format` (Vortex or Parquet; files are read by extension, so formats can mix) (`tag`, `t`, `v` as whole numbers, `q`) plus a summary file per data file (decoding, row range, count, first, last, min, max, time-weighted integral per tag), written atomically and named by content hash so re-delivered blocks are no-ops; each block is stored in the smaller of its bounded and lossless forms (step 0 in the summary); late blocks go to `<seq>.late.<ext>` files read in sequence order (`read_late`); `read_around` and `read_late` open only the files a time range needs, found by their summaries.
- `crates/vajradb/src/query.rs`: the historian queries on a `Series` (a tag's archive points then its unsealed ones): `recorded`, `at`/`interpolated`, `plot`, `time_weighted`; `Series::of` reads a tag around a time range (the files overlapping it and the nearest point either side) and merges late points in with brackets that keep the bound (`merge`), answering as the whole history would.
- `crates/vajradb-server`: the historian binary. `src/main.rs`: options, locking the data directory, opening catalog, snapshot and archive, sealing every `--seal-every` seconds and on SIGTERM/Ctrl-C, serving HTTP or HTTPS and, with `--flight`, Flight SQL (axum-server, rustls with aws-lc-rs; `--tls-cert`, `--tls-key`). `src/api.rs`: the HTTP/JSON API (axum): `/tags`, `/points`, `/snapshot`, `/recorded` (optionally in pages, `limit`), `/interpolated`, `/plot`, `/time-weighted`. `src/auth.rs`: bearer tokens (`--tokens`, a file of SHA-256 hashes and roles `read`/`write`/`admin`) and the middleware answering 401/403. `src/sql.rs`: SQL over Arrow Flight SQL (`--flight`; DataFusion, arrow-flight on tonic): the historian queries as table functions over `query::Series` (times as timestamps or whole numbers, converted exactly to the directory's unit; `t` columns as timestamps in it), the `tags` and `snapshot` tables, queries only, a token checked by a tonic interceptor with `auth::Tokens`, TLS with the same certificate. `tests/restart.rs` runs the binary, kills and restarts it; `tests/auth.rs` checks tokens and roles over HTTPS with a certificate made by rcgen. `tests/sql.rs` runs SQL through arrow-flight's Flight SQL client and compares it with the HTTP answers, and checks tokens and TLS.
- `crates/vajradb-connect`: shared by the connectors, without the `vajradb` library: `Client`, which sends batches of `Reading`s to the server (`POST /points`) and reads its catalog and time `Unit` (`GET /tags`, the `vajradb-time-unit` header), over ureq, HTTP or HTTPS (`Client::secured`: a token and a CA file; 401/403 are retried, not dropped); `secret`, reading a token or password from a file or an environment variable; `src/sender.rs`: `send`, the sender thread every connector runs (draining the buffer in batches, dropping tags not in the catalog, converting the buffer's milliseconds to the server's unit, retrying with backoff, logging `Counts` each minute); `src/buffer.rs`: `Buffer`, the store-and-forward buffer (checksummed records in segment files, `append`, `sync`, `peek`, `ack`; a torn tail cut off on open; a file lock held while open). `tests/lock.rs` SIGKILLs a child holding a buffer and opens it after.
- `crates/vajradb-mqtt`: the MQTT connector (rumqttc). `src/uns.rs`: plain topic JSON payloads; `src/sparkplug.rs`: Sparkplug B messages (prost structs written from the published schema, no build step) and the `Decoder`, which keeps aliases from births and marks deaths Bad; `src/main.rs`: options (TLS to the broker with a CA file and optional client certificate, a login, the server's token and CA), subscribing (QoS 1, manual acks, persistent session), appending to the buffer and acknowledging once synced, stopping on SIGTERM/Ctrl-C, and the sender thread (`vajradb_connect::send`). `tests/connector.rs` runs an embedded broker (rumqttd), the server binary and the connector, publishes in both styles, and stops the server, SIGKILLs the connector and SIGTERMs it mid-stream, and runs it against a TLS broker requiring a client certificate and a login and an HTTPS server requiring a token.
- `crates/vajradb-opcua`: the OPC UA connector (async-opcua, pure-Rust crypto). `src/lib.rs`: `nodes` (the node list: `node id<TAB>tag` per line) and `reading` (a data value to a reading: status code as quality unchanged, Bad stored as 0, source time else server time, numbers and Booleans only); `src/main.rs`: options (the server's token and CA as for MQTT), the session (security None, anonymous, reconnecting forever, a publish nudged on each reconnect), the subscription, appending data changes to the buffer in synced groups, stopping on SIGTERM/Ctrl-C, and the sender thread (`vajradb_connect::send`). `tests/connector.rs` runs async-opcua's server in-process, the server binary and the connector, changes values with Good, Uncertain and Bad status, restarts the OPC UA server, and SIGTERMs the connector, against a server requiring a token.
- `crates/vajradb-cli`: the command-line tool, arguments parsed by hand. `src/main.rs`: `import` (CSV, with an optional quality column or as `export` wrote it, into a server over HTTP, or offline into a stopped data directory with `--dir`, locked with `vajradb::lock`; times converted from `--unit` to the target's exactly, `Unit::convert`, or refused with their line), `export` (every tag or one, in pages of a row limit: through a server, pages of `/recorded`, or from a stopped directory with `--dir`, the same query offline (`Archive::end_for`, `Series::of`), written as it goes, as plain `(tag, t, value, quality)` CSV (`t_ms` and the like naming the unit) or Parquet (`t` a UTC timestamp in the unit); `import` reads both back, converting from the unit they name), `inspect` (a file's schema, summaries, bytes per point), `token` (a new API token in a file, and its line for the server's tokens file). `src/bench.rs`: `bench`, points kept and bytes per point at each error bound, on a synthetic signal or a CSV file. `src/http.rs`: the HTTP client (ureq) for talking to a server, over HTTP or HTTPS, with a token (`--token-file` or `VAJRADB_TOKEN`) and a CA file (`--ca`). `tests/cli.rs` runs it against the server binary.
- `.github/workflows/`: `ci.yml` (the checks below, on every push to `main` and pull request) and `release.yml` (on a `v*` tag: those checks, then the Linux x86_64 and aarch64 binaries and a GitHub release, and the server's image from `Dockerfile` (`.dockerignore` keeps the build context to `Cargo.*` and `crates/`) pushed to ghcr.io; see "Cutting a release" in CONTRIBUTING.md).
- `Makefile`: shortcuts for the commands below (`make check` is what CI runs); each target is one or two cargo or mdbook commands.
- `scripts/public-datasets.sh`: downloads the public datasets (cached in `target/datasets`) and runs the benchmark on each.
- `book.toml`, `docs/SUMMARY.md`: the docs as an mdBook, published to vajradb.github.io/vajradb/ by `.github/workflows/docs.yml` together with `assets/` (the landing site at vajradb.github.io loads the logo from there). A new page in `docs/` goes in `SUMMARY.md`.
- `docs/`: an mdBook (`book.toml` at the root, `docs/SUMMARY.md` lists the chapters): the user guide in `docs/user/`, and the design and compression docs; `docs/design.md` describes the crates planned around the core library (Deployment) and the subsystems inside the server (Internals). `assets/`: logos (generated SVGs, PNGs rendered with `rsvg-convert`).

## Commands

```sh
cargo build
cargo test
cargo run --release -p vajradb-cli -- bench
```

Before every commit, run what CI runs; all three must pass:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

`make check` runs the same three; `make` lists the other shortcuts (`Makefile`).

## Rules

- **The error bound is the product.** Any change to a codec must keep every reconstructed value within `dev` of its input. Extend the bound tests in `crates/vajradb/src/codec.rs` (all steps: 0, the default, 2 × `dev`) rather than weakening them, and report `cargo run --release -p vajradb-cli -- bench` before and after.
- **Keep the file format replaceable.** Only `crates/vajradb/src/file.rs` may call Vortex or Parquet APIs; other modules work with Arrow record batches. Don't make a query depend on a format-specific feature without an Arrow fallback. See "The file format is an implementation detail" in docs/design.md.
- **Keep it simple.** No abstraction until a second use needs it. No new dependency for what a few lines can do; a dependency that a design decision calls for (for example Vortex or Parquet, see docs/design.md) is fine.
- **Document guarantees.** Public items say what they guarantee and when they panic.
- **Every behaviour change has a test**, and updates `docs/` (the user guide too, when users would notice) and the README when it changes what they say, and adds a line under `## [Unreleased]` in `CHANGELOG.md` when users would notice. A new page goes in `docs/SUMMARY.md`. A change that breaks the binaries' options, the HTTP API or opening an older data directory is a breaking change under the versioning policy (docs/design.md): say so in the changelog.
- **Decisions go in the docs.** A design decision is recorded in `docs/design.md` or `docs/compression.md`, not only in an issue or a commit.

## Commits and issues

- **Workflow:** while there is a single maintainer, commit directly to `main` after the checks above pass. Don't open branches or pull requests unless asked. Don't push unless asked.
- **Messages:** imperative subject without an issue number ("Add deadband codec"), a body that says why, and trailers at the end: `Fixes: #N` to close an issue, `Refs: #N` to mention one. See the Tracker section of CONTRIBUTING.md.
- **Sign off** every commit (`git commit -s`, DCO). Use the configured git identity only; add no AI co-author trailers or "generated with" lines.
- **Issues:** work is planned as `epic` issues with sub-issues. Pick up the next open sub-issue whose dependencies (`Depends on:`) are closed. Deferred work becomes a new sub-issue under the right epic, not a TODO in code. No issue numbers in code comments.

## Public repository

Everything here is public. Never commit secrets, personal contact details, or private planning notes. Security issues are reported privately (SECURITY.md), never in public issues.
