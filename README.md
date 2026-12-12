<p align="center"><img src="assets/logo.svg" width="128" alt="VajraDB logo: a lightning bolt drawn as three straight segments between four points, inside a diamond"></p>

# VajraDB

**Plant data infrastructure on an AI-ready historian foundation.**\
Open source (Apache 2.0), with your data in open formats.

At its core, a time-series historian for industrial data: sensors, PLCs and plant systems.

> **Status**: 0.3. The compression codecs, the storage engine (catalog, write-ahead log, archive), the historian server with its HTTP query API, SQL over Arrow Flight SQL, MCP for AI agents and a web page for browsing tags and trends, and the MQTT, OPC UA and Modbus connectors work and are tested, including crash recovery. It has not yet run in production: try it alongside your existing historian before relying on it, and expect changes between 0.x releases (each says so in the [changelog](CHANGELOG.md)).

![VajraDB's web page: a tag chosen in the tag tree, with its description, current value, unit, labels and its trend over six hours](docs/images/web-trend.png)

## Goals

- **Small on disk, with a guaranteed error.** Each tag sets how far a stored value may stray from what the sensor reported. Error-bounded compression (swinging door and optimal line segments today, mixed and merged segments next) drops what isn't needed, and an open columnar format packs what's left. Tags that need every reading are stored losslessly, bit for bit.
- **Tag-centric storage.** One series per tag (timestamp, value, and quality as an OPC UA status code), written to a write-ahead log and sealed into immutable compressed files. Late and out-of-order data are merged in, not dropped.
- **Queries plant engineers expect.** Recorded and interpolated values, plot values (min, max, first and last per pixel interval), time-weighted averages and totals, statistics per interval (averages, minimum, maximum, standard deviation, percentage Good), and snapshots, served from per-block summaries where possible.
- **Connectors.** MQTT (Unified Namespace topics and Sparkplug B), OPC UA and Modbus (TCP and RTU), with store-and-forward buffering at the edge.
- **Open formats.** Data is stored in Vortex or Parquet files that other tools can read.
- **Separate binaries.** A historian server, one connector per protocol and a command-line tool, built on one shared library.

## Layout

A Cargo workspace with every crate under `crates/`: the `vajradb` core library; `vajradb-server`, the historian server (HTTP ingest and queries, SQL over Arrow Flight SQL, an MCP endpoint for AI agents, a web page for browsing tags and their trends, sealing periodically and on shutdown); `vajradb-connect`, the store-and-forward buffer and the client connectors use to send to the server; `vajradb-mqtt`, the MQTT connector (Unified Namespace topics and Sparkplug B); `vajradb-opcua`, the OPC UA connector; `vajradb-modbus`, the Modbus connector (TCP and RTU); and `vajradb-cli`, the command-line tool (import from CSV or an exported Parquet file, export to plain Parquet or CSV naming its time unit, tag metadata files, compacting, deleting and purging tags in a stopped data directory, inspecting files, the compression benchmark, API tokens, a stdio MCP relay to the server). Outside the workspace, `python/` holds `vajradb`, the Python client on PyPI (the historian queries and SQL as Arrow tables, writing readings, defining tags). The server can require tokens with roles and serve HTTPS, and reports its metrics for Prometheus; the connectors speak TLS, log in to brokers, and write their own health as tags.

The library's modules (`crates/vajradb/src`):

| Module | What it does |
|---|---|
| `codec` | Error-bounded compression. Today: swinging door and `pla` (segments that need not connect) for continuous tags and deadband for step tags, all snapping to a per-tag grid, and a benchmark that measures how many points they keep (`cargo run -p vajradb-cli -- bench`) |
| `file` | Kept points as Arrow record batches, written to and read from Vortex and Parquet files; lossless values come back bit for bit |
| `catalog` | The tags, their settings (codec, error bound, step) and metadata (description, unit, labels, how long a tag may go without a reading), each with an id, in one database file (redb) |
| `snapshot` | Each tag's current value and unsealed points with their quality, behind a write-ahead log that survives a crash, compressed as they arrive and sealed into blocks for the archive |
| `archive` | Sealed blocks in immutable Vortex or Parquet files, one per seal, with per-tag summaries (min, max, first, last, time-weighted integral) for aggregates; late readings in files of their own, folded in by compaction; small files merged as they pile up; deleted tags hidden, then purged from disk in bounded steps |
| `query` | The historian queries over a tag's sealed and unsealed points: recorded, interpolated, plot values, time-weighted aggregates, statistics per interval |

## Docs

The docs are an [mdBook](https://rust-lang.github.io/mdBook/) built from `docs/` (`mdbook serve` to read them locally).

- [User guide](docs/introduction.md): install, getting started, running the server, SQL, [Grafana](docs/user/grafana.md) dashboards, AI agents (MCP), the web page, the MQTT, OPC UA and Modbus connectors, the command-line tool, tags and compression, quality codes, data on disk
- [Design](docs/design.md): data model, storage, queries, deployment, internal subsystems and scope
- [Compression](docs/compression.md): the codecs and their error bound, numbers on public datasets, lossless storage, quality codes and open questions

## Install

Each [release](https://github.com/vajradb/vajradb/releases) has the binaries (the server, the three connectors and the command-line tool) for Linux x86_64 and aarch64, with SHA-256 checksums, and the server and connectors as container images. See [Install](docs/user/install.md) for checking a download, running the server and connectors as systemd services, and building from source, then [Getting started](docs/user/getting-started.md) for a first tag and query.

```sh
docker run -p 127.0.0.1:8650:8650 -v vajradb-data:/data ghcr.io/vajradb/vajradb
```

Then open <http://127.0.0.1:8650/> for the server's web page.

Or build from source, below.

## Build

```sh
cargo test
cargo run --release -p vajradb-server            # the historian, on 127.0.0.1:8650
cargo run --release -p vajradb-mqtt                   # the MQTT connector: broker 127.0.0.1:1883 to that server
cargo run --release -p vajradb-opcua -- --nodes nodes.tsv  # the OPC UA connector: opc.tcp://127.0.0.1:4840/ to that server
cargo run --release -p vajradb-modbus -- --map map.tsv    # the Modbus connector: polls the devices in map.tsv
cargo run --release -p vajradb-cli -- bench           # compression benchmark, synthetic signal
cargo run --release -p vajradb-cli -- bench data.csv  # your own series: `timestamp,value` or `value` per line
scripts/public-datasets.sh                            # the public datasets in docs/compression.md
```

## License

[Apache License 2.0](LICENSE).

## Contributing

Contributions are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for how to build, test and submit changes (each commit needs a DCO sign-off, `git commit -s`), and the [Code of Conduct](CODE_OF_CONDUCT.md). Report security issues privately, as described in [SECURITY.md](SECURITY.md).
