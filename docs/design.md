# Design

VajraDB is a time-series historian for industrial data. It keeps data small on disk with a guaranteed error, stores one series per tag, and answers the queries plant engineers expect from a historian.

This document describes where the design is heading. Most of it is not built yet; [compression.md](compression.md) covers what is.

## Data model

- One series per **tag**: `(timestamp, value, quality)`.
- Per-tag settings: a mode (`bounded` or `lossless`); how much error is allowed, as an exception deviation (applied at the collector) and a compression deviation (applied in the archive); the grid step stored values are snapped to; and a maximum time between stored points.
- **Continuous tags** (temperatures, flows) are read back by linear interpolation. **Step tags** (setpoints, states) hold their value until the next stored point.

## Compression pipeline

1. **Collector**: exception reporting drops readings within a deadband of the last one sent.
2. **Archive**: error-bounded lossy compression, with stored values snapped to a per-tag grid. Today: the Swing filter for continuous tags and deadband for step tags. Next: segments that need not connect (Slide filter, optimal PLA), then merging similar segments (Sim-Piece, Mix-Piece). Tags in `lossless` mode skip this stage.
3. **Lossless encoding** of what is left, by the file format rather than hand-written code: timestamps and values are stored as integers (grid steps for bounded tags, the data's own decimals for lossless ones), and Vortex's compact preset encodes them with Pco (pcodec); quality codes are run-length encoded. See Storage.

Results are reported as **bytes per point at a stated error bound**, on public benchmark datasets (so numbers sit next to published ones) and on real plant data. The reference point is Gorilla's ~1.37 bytes per point, lossless, on Facebook's monitoring data.

## Storage

- Per-tag in-memory buffers and a write-ahead log, sealed into immutable files (LSM-style).
- **No custom file format.** Sealed segments are Arrow record batches written to [Vortex](https://github.com/vortex-data/vortex) files, an open columnar format (Linux Foundation, Apache 2.0, stable since 0.36) that ships modern encodings (FastLanes, ALP, Pco). VajraDB writes it with the compact preset (Pco for numbers), several times smaller than the default on its data. Parquet is the fallback if Vortex falls short. Either way, the warm and cold tiers are readable by other tools (DuckDB, DataFusion, Polars).
- Late and out-of-order data go into overlap files, merged on compaction.
- Tiers: hot (raw, in memory and the write-ahead log), warm (local files), cold (the same files on object storage).
- Summaries so many aggregates skip decompression: min, max and count come from the format's column statistics; VajraDB adds first, last and the time-weighted integral per file.
- A B+ tree only for the tag-name index.

## Queries

- **Recorded**: the stored points in a range.
- **Interpolated**: values at evenly spaced times.
- **Plot**: min, max, first and last per pixel interval.
- **Time-weighted** averages and totals.
- **Snapshot**: the latest value of each tag.

SQL may come through DataFusion, with these as custom functions.

## Around the core

- **Collectors**, with store-and-forward buffering at the edge. MQTT comes first: plants increasingly publish live data to a Unified Namespace (an MQTT broker with an ISA-95 topic tree) and keep history in a historian behind it. VajraDB subscribes to plain Unified Namespace topics and to Sparkplug B. OPC UA follows.
- Asset hierarchy and event frames as metadata, in a separate relational store. Later, if at all.

## Scope

The core stays tight: storage, compression, historian queries, and the MQTT and OPC UA collectors.

A concrete first use: the historian behind a Unified Namespace. Open-source stacks such as United Manufacturing Hub store history in TimescaleDB today; VajraDB aims to be a smaller drop-in alternative.

## Prior art

[ModelarDB](https://github.com/ModelarData/ModelarDB-RS) (Rust, Apache 2.0, Arrow, DataFusion and Parquet, with per-column error bounds and the Swing filter: the closest engine), Apache IoTDB (industrial, with swinging door built in) and its file format Apache TsFile, TDengine, InfluxDB 3 (Arrow, Parquet, DataFusion), VictoriaMetrics, ClickHouse codecs, United Manufacturing Hub (open-source Unified Namespace stack).

Papers and formats:
- **Error-bounded lines:** Swing and Slide filters (Elmeleegy et al., VLDB 2009), optimal streaming PLA (Luo and Yi, ICDE 2015), Sim-Piece (VLDB 2023), Mix-Piece. Also SZ and ZFP.
- **Lossless floats:** Gorilla, Chimp, Elf and Elf+, Camel, DeXOR, ALP. Comparative studies: Hishida et al. (PVLDB 2025), Matt et al. (2025).
- **Formats and encodings:** Vortex, FastLanes, Pco (pcodec), Parquet, TsFile.

### Relationship to ModelarDB

VajraDB stays a separate project from ModelarDB (decided 2026-12-07). It builds its own engine and learns from ModelarDB's design and papers where they apply.

Compressing to a guaranteed error is what both projects do, so it is not what sets VajraDB apart. What does is the historian layer: tag-centric storage, step tags and quality codes, PI-style queries (recorded, interpolated, plot values, time-weighted aggregates, snapshot), collectors with store-and-forward, and migration from PI. ModelarDB stays in the benchmarks as the most direct comparison for compression.

When comparing with TimescaleDB, configure it fairly: a narrow table `(tag, time, value)`, `compress_segmentby` on the tag ID and `compress_orderby` on time.
