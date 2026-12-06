# VajraDB

An open-source time-series historian for industrial data: sensors, PLCs and plant systems.

> **Status**: early. Only the first compression code exists. Nothing here is ready to store real data.

## Goals

- **Small on disk, with a guaranteed error.** Each tag sets how far a stored value may stray from what the sensor reported. Error-bounded compression (swinging door, then better methods) drops what isn't needed, and lossless encoding packs what's left: delta-of-delta timestamps, decimal-aware float encoding, run-length status codes, zstd per block.
- **Tag-centric storage.** One series per tag (timestamp, value, quality), written to a write-ahead log and sealed into immutable compressed blocks. Late and out-of-order data are merged in, not dropped.
- **Queries plant engineers expect.** Recorded and interpolated values, plot values (min, max, first and last per pixel interval), time-weighted averages and totals, and snapshots, served from per-block summaries where possible.
- **Collectors.** OPC UA and MQTT (Sparkplug B), with store-and-forward buffering at the edge.
- **Open formats.** A cold tier on object storage that other tools can read.

## Layout

One crate, `vajradb`, split into more when a second piece (the server, the collectors) arrives.

| Module | What it does |
|---|---|
| `codec` | Error-bounded compression. Today: swinging door trending, and an example that measures how many points it keeps (`cargo run --example ratio`) |

## Build

```sh
cargo test
cargo run --release --example ratio
```

## License

[Apache License 2.0](LICENSE).

## Contributing

Contributions are welcome under the Apache License 2.0. Sign off each commit (`git commit -s`) to certify the [Developer Certificate of Origin](https://developercertificate.org/): that you wrote the change or otherwise have the right to submit it under this license.
