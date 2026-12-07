<p align="center"><img src="assets/logo.svg" width="128" alt="VajraDB logo: a lightning bolt drawn as three straight segments between four points, inside a diamond"></p>

# VajraDB

An open-source time-series historian for industrial data: sensors, PLCs and plant systems.

> **Status**: early. Only the first compression code exists. Nothing here is ready to store real data.

## Goals

- **Small on disk, with a guaranteed error.** Each tag sets how far a stored value may stray from what the sensor reported. Error-bounded compression (the Swing filter today, better line-fitting methods next) drops what isn't needed, and an open columnar format packs what's left.
- **Tag-centric storage.** One series per tag (timestamp, value, quality), written to a write-ahead log and sealed into immutable compressed files. Late and out-of-order data are merged in, not dropped.
- **Queries plant engineers expect.** Recorded and interpolated values, plot values (min, max, first and last per pixel interval), time-weighted averages and totals, and snapshots, served from per-block summaries where possible.
- **Collectors.** MQTT first (Unified Namespace topics and Sparkplug B), then OPC UA, with store-and-forward buffering at the edge.
- **Open formats.** Data is stored in Vortex or Parquet files that other tools can read, locally or on object storage.

## Layout

One crate, `vajradb`, split into more when a second piece (the server, the collectors) arrives.

| Module | What it does |
|---|---|
| `codec` | Error-bounded compression. Today: swinging door and `pla` (segments that need not connect) for continuous tags and deadband for step tags, all snapping to a per-tag grid, and an example that measures how many points they keep (`cargo run --example ratio`) |
| `file` | Kept points as Arrow record batches, written to and read from Vortex and Parquet files; lossless values come back bit for bit |
| `snapshot` | Each tag's current value and unsealed points, behind a write-ahead log that survives a crash, sealed into blocks for the archive |

## Docs

- [Design](docs/design.md): data model, storage, queries and scope
- [Compression](docs/compression.md): the error bound, current numbers and open questions

## Build

```sh
cargo test
cargo run --release --example ratio              # synthetic signal
cargo run --release --example ratio -- data.csv  # your own series: `timestamp,value` or `value` per line
scripts/public-datasets.sh                       # the public datasets in docs/compression.md
```

## License

[Apache License 2.0](LICENSE).

## Contributing

Contributions are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for how to build, test and submit changes (each commit needs a DCO sign-off, `git commit -s`), and the [Code of Conduct](CODE_OF_CONDUCT.md). Report security issues privately, as described in [SECURITY.md](SECURITY.md).
