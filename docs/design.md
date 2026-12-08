# Design

VajraDB is a time-series historian for industrial data. It keeps data small on disk with a guaranteed error, stores one series per tag, and answers the queries plant engineers expect from a historian.

This document describes where the design is heading. Most of it is not built yet; [compression.md](compression.md) covers what is.

## Data model

- One series per **tag**: `(timestamp, value, quality)`, quality being an OPC UA status code (see [compression.md](compression.md), Quality).
- Per-tag settings: a mode (`bounded` or `lossless`); how much error is allowed, as an exception deviation (applied at the connector) and a compression deviation (applied in the archive); the grid step stored values are snapped to; and a maximum time between stored points (`max_gap`, 0 for none: every bounded codec stores a point at the last reading before the time since its last stored point would exceed it, so only a gap in the input itself can be longer).
- **Continuous tags** (temperatures, flows) are read back by linear interpolation. **Step tags** (setpoints, states) hold their value until the next stored point.
- **One time unit per data directory.** Timestamps are whole numbers of seconds, milliseconds, microseconds or nanoseconds since the Unix epoch (`s`, `ms`, `us`, `ns`), the same for every tag, chosen when the directory is created (`--unit` on the server and on `vajradb-cli import --dir`, milliseconds by default) and stored in a file of its own, `time_unit`, written atomically once. Per directory, not per tag, because tags are queried and joined together on time, `max_gap` and the integrals are in it, and SQL can then turn times into timestamps without a per-tag lookup. A file of its own rather than a line in `catalog.tsv`, because the catalog is a list of tags that people edit by hand and the unit never changes. A directory from before the file existed has a catalog but no `time_unit`, so it is milliseconds, what every connector wrote; opening it writes the file. Asking for another unit than a directory's is an error naming both, never a conversion: rewriting every stored time is an export and an import. The server reports its unit in a `vajradb-time-unit` header on `GET /tags` (where connectors already read the catalog; the body stays a list of tags, so older clients are unaffected), and a server without the header counts as milliseconds. The connectors keep milliseconds in their buffer (Sparkplug B's unit; OPC UA DateTime and plain JSON times are converted to it) and convert to the server's unit when they send, so a buffer filled while the server was unreachable needs no unit and survives a change of server; seconds round down, and sub-millisecond source times are not kept. The command-line tool takes CSV times as they are: its `--unit` says what they are in, and a server or directory in another unit is refused.

## Compression pipeline

1. **Connector**: exception reporting drops readings within a deadband of the last one sent.
2. **Archive**: error-bounded lossy compression, with stored values snapped to a per-tag grid. Today: the Swing filter for continuous tags and deadband for step tags. Next: segments that need not connect (Slide filter, optimal PLA), then merging similar segments (Sim-Piece, Mix-Piece). Tags in `lossless` mode skip this stage.
3. **Lossless encoding** of what is left, by the file format rather than hand-written code: timestamps and values are stored as integers (grid steps for bounded tags, the data's own decimals for lossless ones), and Vortex's compact preset encodes them with Pco (pcodec); quality codes are run-length encoded. See Storage.

Results are reported as **bytes per point at a stated error bound**, on public benchmark datasets (so numbers sit next to published ones) and on real plant data. The reference point is Gorilla's ~1.37 bytes per point, lossless, on Facebook's monitoring data.

## Storage

- Per-tag in-memory buffers and a write-ahead log, sealed into immutable files (LSM-style).
- **The write-ahead log holds raw points; memory holds compressed ones.** A batch is one checksummed log record, synced to disk before the write is acknowledged. Each point then runs through its tag's streaming codec, so memory holds only the points the codec has kept plus its open segment. On restart the log is replayed through the same codecs, which are deterministic, so the state is rebuilt exactly; a record torn by a crash fails its checksum and is dropped, and its batch was never acknowledged. The `snapshot` module does this.
- **Sealing hands every tag's block to the archive, then empties the log.** The log is emptied only after the archive reports the blocks stored, so a crash in between replays them: the archive must accept a block it already has.
- **A block is stored in the smaller of its bounded and lossless forms** (see [compression.md](compression.md), Decisions). Memory holds only the kept points, so sealing reads the log once more for each bounded tag's on-time readings: one sequential read of one seal's worth of log, which was just written and is usually still in the page cache, and the raw readings of the seal in memory while it is sealed (about 24 bytes a point). Keeping raw readings in memory all the time was rejected: it would hold every reading twice (log and memory) for the whole seal interval, against the rule above. A reading is told on time from late by the tag's current time when the block began, as the snapshot did on write. The archive encodes each block's two forms alone in its format and keeps the smaller; blocks share one file, so this is an estimate of each block's share, but both forms carry the same fixed cost. A block stored losslessly has step 0 in its summary and decodes like a lossless tag's. The data file is named by a hash of the bounded forms, so a re-delivered seal is recognised whichever form was kept.
- **No custom file format.** Sealed segments are Arrow record batches written to [Vortex](https://github.com/vortex-data/vortex) files, an open columnar format (Linux Foundation, Apache 2.0, stable since 0.36) that ships modern encodings (FastLanes, ALP, Pco). VajraDB writes it with the compact preset (Pco for numbers), several times smaller than the default on its data. Parquet is the fallback if Vortex falls short. Either way, the warm and cold tiers are readable by other tools (DuckDB, DataFusion, Polars).
- **The file format is an implementation detail that can be replaced.** A better format may arrive, so switching must stay a small change to code and a gradual one to data:
  - **Only `crates/vajradb/src/file.rs` uses a format's API.** Everything else passes Arrow record batches to it and gets them back. `file::Format` names each format, its extension, writer and reader; adding a format means adding a variant there.
  - **The size comes from VajraDB, not the format.** Error bounds, snapping and whole-number values produce plain integer columns; from the format VajraDB takes only generic integer and run-length encodings, which any good columnar format has.
  - **Queries work on Arrow batches.** A format-specific speed-up (reading only matching rows, compute on compressed data, a format's DataFusion integration) is an optional fast path with an Arrow fallback, never the only path.
  - **An archive can hold several formats.** Each file's extension says its format and the reader dispatches on it, so new seals can use a new format while old files stay readable, and compaction rewrites them over time. No stop-the-world conversion. The archive does this today with Vortex and Parquet; blocks re-delivered after a crash are recognised whichever format stored them.
  - **Outside readers use stable interfaces:** the server and `vajradb-cli export`. The DuckDB view below is a convenience, not a contract.
  - **Every format the archive can write is tested** with the same round-trip, summary, re-delivery and crash tests, and an archive mixing formats is tested too.
- **Late and out-of-order points are stored, not dropped.** A point not after its tag's current value is late: it is logged like any other, kept exactly (no codec, step 0) and apart from the tag's on-time points, and sealed into a late file of its own per seal, `<seq>.late.<ext>`. The sequence number in the name gives the order written, so of two late points at one time the later wins; within a seal the snapshot keeps the last per time. The `snapshot` and `archive` modules do this.
- **Late points are merged as they are read, keeping the bound.** A late point replaces any stored point at its time and reads back exactly. Inserting it into a lossy segment would bend the segment and move the values read around it, possibly past `dev` for on-time readings, so the merge also stores the old values one time unit either side (two "bracket" points): with whole-number timestamps, every other time then reads exactly as before, up to floating-point rounding. Lossless tags need no brackets. Brackets were chosen over re-running the codec on the merged points, which would compound two errors (up to 2 × `dev`) because the on-time readings themselves are no longer stored, and over storing late points as a second series, which leaves two values at one time. The `query` module does this.
- **Compaction later.** Every read merges the late files again; folding them into the on-time blocks, brackets included, is a speed-up for when there are many.
- Tiers: hot (raw, in memory and the write-ahead log), warm (local files), cold (the same files on object storage).
- **One data file per seal, all tags in it.** Columns `tag`, `t`, `v` (the value as a whole number: grid steps for bounded blocks; for blocks stored exactly the data's own decimals, or the raw bits when there are none) and `q` (quality), rows grouped by tag and in time order. A Vortex file costs about 1.6 KB however small, so a file per tag would cost more than the data; measured on four public series at 1% of range, the shared file is 0.3% larger than four separate ones, `tag` and `q` columns included. The `archive` module does this.
- **A summary per tag per file**, in a summary file beside the data: how to decode `v`, the tag's rows, count, first and last point, min and max, and the time-weighted integral with the time it covers, Bad stretches excluded. VajraDB computes them, since the format's column statistics mix the tags of a file. Aggregates over whole files read only summaries. A summary file costs about 10 KB per seal; merging them at compaction is the fix if that matters.
- **Writes are atomic and idempotent.** Each file is written to a temporary name, synced and renamed, the summary last, so a data file counts only once its summary exists. Files are named by a hash of their blocks, so blocks the snapshot re-delivers after a crash mid-seal are found already stored.
- **Reading the files from other tools.** `v` needs its tag's summary to decode, so a direct read joins the two. A tag's on-time blocks never overlap in time, so tag and time range find the summary row; data files are named with 16 hex digits, which keeps the globs off the late files and keeps summaries apart from data. The view leaves late points out: they need the merge above, which the server and `vajradb-cli export` do. In DuckDB, with its Vortex extension (written from the schema above and not yet tested against DuckDB):

  ```sql
  INSTALL vortex; LOAD vortex;
  CREATE VIEW points AS
  SELECT d.tag, d.t,
         CASE WHEN s.step > 0 THEN d.v * s.step              -- bounded: grid steps
              WHEN s.decimals >= 0 THEN d.v / 10 ^ s.decimals -- lossless: exact decimals
         END AS value,                                       -- NULL for raw-bits blocks
         d.q AS quality
  FROM read_vortex('data/archive/????????????????.vortex') d
  JOIN read_vortex('data/archive/????????????????.summary.vortex') s
    ON s.tag = d.tag AND d.t BETWEEN s.first_t AND s.last_t;
  ```

  The arithmetic is the decoder's own, so values come out bit for bit. The one gap is a lossless block with no short decimal form, stored as raw bits, which plain SQL cannot turn back into a double; `vajradb-cli export` writes plain `(tag, t, value, quality)` Parquet or CSV with no such gap, late points merged in, by reading through the server (see Deployment). Storing a decoding factor per row instead was rejected: `v × 10^-d` is not bit-exact and raw bits have no factor, and the server, the main way to query, decodes through the summaries anyway.
- A B+ tree only for the tag-name index.

## Queries

- **Recorded**: the stored points in a range.
- **Interpolated**: values at evenly spaced times.
- **Plot**: min, max, first and last per pixel interval.
- **Time-weighted** averages and totals.
- **Snapshot**: the latest value of each tag.

They live in the core library (`query`), so the server, the command-line tool and Flight SQL share them. A query reads the tag's archive and unsealed points as one series; between points the value is interpolated, or held for step tags, and an interval takes the worse quality of its two ends (for a held value, the first's), so a Bad interval has no value and counts in no aggregate. After a restart, a tag whose points are all sealed takes its last sealed point as its current value, so the snapshot survives a seal (within `dev`) and a point older than sealed ones is still known to be late. Late points are merged in as the series is read (see Storage).

**SQL** comes through DataFusion over Arrow Flight SQL, in the server (see [SQL](user/sql.md)):

- **Table functions, not a points table.** `recorded`, `interpolated`, `plot` and `time_weighted` take a tag and a range, with the HTTP API's arguments and limits, and return `(t, value, quality)` rows (`time_weighted` one `(average, integral, duration)` row); `tags` and `snapshot` are tables. Each function reads one tag through `query::Series`, so values are the HTTP API's bit for bit and the bound holds. A `points` table with predicate pushdown would let `WHERE tag = ... AND t BETWEEN ...` drive the historian queries, but interpolation needs a grid that a filter does not give, and the functions say plainly what is computed. Arguments are constants, since DataFusion calls a table function once while planning, not per row of another table: many tags are one call each, joined on `t` or put together with `UNION ALL`.
- **Value null where Bad**, also for stored points (`recorded`, `plot`, `snapshot`), unlike the HTTP API, which gives a Bad stored point as stored (0): in SQL, `avg(value)` and `count(value)` then skip Bad values without a filter.
- **Integer times**, as over HTTP, in the data directory's unit (see Data model); the functions do not take or give timestamps yet, so `to_timestamp_millis(t)` and the like do it in the query.
- **Read-only.** Only queries plan: DDL, DML, `COPY` and statements such as `SET` are refused, so SQL cannot read or write files on the server (`CREATE EXTERNAL TABLE`) or change a session. Writing stays on the HTTP API, where roles apply.
- **One session per query, nothing kept between calls.** A Flight SQL statement handle and ticket are the query's text, and prepared statements are the same (no parameters), so any call works on any connection and a restart loses nothing. The cost is that a query is planned twice, once for its schema and once to run, and a table function reads its tag on each; keeping results by handle can come if that shows.
- **Versions.** DataFusion 56 and arrow-flight 60.2 (with tonic 0.14) use arrow 60, as Vortex and Parquet do, so the tree has one arrow. DataFusion is built without its file formats and compression codecs: the server only queries what the functions return.
- **Security as for HTTP.** Off unless `--flight` is given; with `--tokens`, every call needs a token, of any role, as `authorization: Bearer` or as the password of a handshake (which answers with the bearer token, for clients that only have user and password fields); TLS with the same certificate as HTTPS.

## Around the core

- **Connectors**, with store-and-forward buffering at the edge. MQTT comes first: plants increasingly publish live data to a Unified Namespace (an MQTT broker with an ISA-95 topic tree) and keep history in a historian behind it. VajraDB subscribes to plain Unified Namespace topics and to Sparkplug B, and to OPC UA servers.
- **Connectors, not collectors.** A connector links VajraDB to a data source in both directions: it reads readings in and, for output tags, writes values back to the device. "Collector" would say data only flows in.
- **The MQTT connector** (`vajradb-mqtt`; see [MQTT connector](user/mqtt.md)):
  - **Tags are topic paths.** A plain topic is its own tag (`plant/area1/TI-101`); a Sparkplug B metric is `group/node/device/metric`, or `group/node/metric` for a node's own. A node metric whose name contains `/` can name the same tag as a device metric; plants are expected to avoid that.
  - **Only catalog tags are stored.** A connector never creates tags with default settings, since the error bound is a per-tag decision; others are skipped, each logged once and counted. The server rejects a whole batch with an unknown tag, so the connector filters first, reading the catalog when it sees an unknown tag, at most every 10 seconds.
  - **Milliseconds since the epoch**, the Sparkplug B unit, for every reading in the buffer, converted to the server's unit when sent (see Data model); a plain payload without a timestamp takes the receive time.
  - **Plain payloads** are JSON: a number or boolean, or an object with `value`, optional `timestamp` (or `timestamp_ms`, United Manufacturing Hub's name) and `quality` (OPC UA). Date strings and other shapes are not read yet.
  - **Sparkplug B qualities** are OPC DA codes, mapped by their quality bits (Good, Uncertain, Bad) onto OPC UA codes; sub-status bits are dropped. A node's or device's death stores Bad on its metrics, so a trend shows the outage instead of interpolating across it.
  - **A listening application.** It learns aliases from births and never sends commands (no rebirth requests): writing to the field waits for output tags.
  - **Batches by count or time** (1000 readings or 1 second by default) over one HTTP request each; the message types are hand-written prost structs from the published `sparkplug_b.proto`, so building needs no `protoc`.
  - **Nothing acknowledged is lost.** QoS 1 with manual acks and a persistent session (clean session off): a message is acknowledged to the broker only once its readings are synced to the store-and-forward buffer, so a crash before that makes the broker send it again, and the broker keeps what arrives while the connector is down. Syncs are group commits: the receiver takes every message ready, syncs once and then acknowledges them all, so a burst costs one sync, not one per message.
  - **TLS and logins to the broker** through rumqttc's rustls support: a CA file switches TLS on (no system store by default, so the trusted CAs are always explicit; a system bundle can be named), an optional client certificate, and a username with the password from a file or an environment variable.
  - **A clean stop needs no server.** On SIGTERM or Ctrl-C the connector stops reading, syncs and acknowledges what it accepted, disconnects and exits 0; what the server has not taken waits in the buffer. Waiting to send it would make a stop depend on the server being up.
- **The OPC UA connector** (`vajradb-opcua`; see [OPC UA connector](user/opcua.md)):
  - **async-opcua for the protocol** (0.19, MPL-2.0, the maintained successor of the `opcua` crate, with client and server in one project). Its cryptography is pure Rust (RustCrypto), so building needs no OpenSSL. MPL-2.0 is file-level copyleft: using the crate unchanged puts no terms on VajraDB's own code. The connector uses its client; the tests run its server in-process.
  - **A node list file, not options.** One `node id<TAB>tag` per line, read at start: plants map hundreds of nodes, which a file holds and reviews better than repeated options, and a tag name chosen per node keeps tags independent of how a server names its nodes. Browsing a server to build the list is left to tools.
  - **One subscription, changes only.** Every node is a monitored item of one subscription with the sampling and publishing intervals as options, so the server sends a value when it changes (value or status), not each sample. Each item's server-side queue holds two publishing intervals of samples, so a late publish loses none.
  - **Status codes pass through.** OPC UA status codes are VajraDB's quality codes, so a value's status is stored unchanged, sub-code and info bits included; a Bad value is stored with value 0. The source timestamp is the reading's time, else the server timestamp, else the receive time, in milliseconds since the epoch like the MQTT connector, converted to the server's unit when sent.
  - **Numbers and Booleans only.** Other types are skipped, logged once per node and counted.
  - **Nothing invented while disconnected.** The client stack reconnects forever (backoff from 1 to 30 seconds) and transfers the subscription to the new session, or recreates it; the connector stores no Bad readings for the outage, unlike Sparkplug B deaths: an OPC UA disconnection says the link is down, not that the values went bad, and the server's current values arrive again on reconnect. async-opcua 0.19 leaves the publishing loop idle after it recreates or transfers a subscription on reconnect, so the connector asks for a publish on each reconnect.
  - **Security None, anonymous** for now; encrypted sessions and user login are planned.
  - **Delivery as for MQTT, less the acknowledgement.** Values go to the store-and-forward buffer, synced in groups, and the same sender drains it. OPC UA acknowledges notifications from inside the client stack, not when the connector says so, so values received just before a crash and not yet synced are lost; a clean stop syncs, closes the session and exits 0. The sender (`vajradb_connect::send`: batches, catalog filtering, retries with backoff, the minute's counts) lives once in `vajradb-connect` and both connectors run it on a thread.
- **Store-and-forward** (`vajradb-connect`'s `Buffer`, shared by every connector): readings go to disk first, and a sender drains them to the server in order.
  - **The server's log record, in segments.** Each append is one record (length, xxh64 checksum, payload), as in the server's write-ahead log, so a record torn by a crash is cut off on open. Records go to numbered segment files (16 MB, or a quarter of the buffer if smaller); a `read` file holds how far the server has taken, written by rename after each batch. A segment is deleted once fully taken, so the buffer shrinks while it drains instead of only when it is empty. One process owns a buffer: `Buffer::open` takes the standard library's advisory file lock (`File::try_lock`) on a `lock` file in the directory and holds it while the buffer is open; the operating system drops it with the process, so a kill never leaves it held, and there is no stale-lock cleanup to get wrong. A second connector on the directory exits with an error naming it. `vajradb-connect` does not use the `vajradb` library: that would put Arrow, Vortex and Parquet on every edge gateway for a few dozen lines of record code.
  - **At least once.** The read position is not synced, and a batch the server stored before the connector died is not marked taken, so either is sent again; a reading at a time that already has one replaces it, so the server keeps one copy.
  - **Full means new readings are dropped**, loudly (logged once when it fills, counted, logged again when there is room), and their messages still acknowledged. Holding off the broker instead would stall the MQTT connection (its keep-alives run on the same loop) and only move the overflow to the broker, whose limits are less visible; dropping old readings would mean rewriting the oldest segment. Dropping the newest keeps the buffer a plain append-only log, and the size is a setting.
- **Output tags** write values back to a PLC, a controller or an MQTT topic. Writing to the field changes the plant, not just the data, so the rules are strict:
  - **Off by default.** Writing is switched on per connector and marked per tag in the catalog; a tag not marked as an output is never written to a device.
  - **Only the server's value goes out.** A connector writes an output tag's value when it changes in VajraDB, from an authenticated API write or a calculation. No client command passes through to a device directly.
  - **Recorded and confirmed.** Every write is logged (who, what, when, old and new value), and the connector reads the value back to confirm the device took it; a failure is stored as Bad quality on the output tag.
  - **Their own role.** The server's API authenticates its clients (see Security); writing an output tag will need a role of its own, which no existing role (`read`, `write`, `admin`) grants.
- Asset hierarchy and event frames as metadata, in a separate relational store. Later, if at all.

## Deployment

VajraDB ships as separate binaries over one shared core library, each doing one task. A connector on an edge gateway then carries no storage or query engine, each network-facing process holds only the code it needs, and each part is released on its own. Plant engineers know this layout: a historian server, with one interface per data source.

| Crate | Kind | Role |
|---|---|---|
| `vajradb` | library | The core: codecs, files, storage engine, query functions |
| `vajradb-server` | binary | The historian: ingest, write-ahead log, sealing, and the query APIs (HTTP and Flight SQL) |
| `vajradb-connect` | library | Shared by connectors: the store-and-forward buffer and the client that sends to the server; it does not depend on `vajradb` |
| `vajradb-mqtt` | binary | Connector for Unified Namespace topics and Sparkplug B |
| `vajradb-opcua` | binary | Connector for OPC UA, keeping its protocol stack out of the other binaries |
| `vajradb-cli` | binary | Admin and offline tools: CSV import, export to plain files, inspecting files, benchmarks, API tokens |

- **One binary per protocol**, not one connector with protocols switched on by features: simpler to deploy and to reason about.
- **Services, not apps.** The server and connectors run unattended as systemd or Windows services, on Linux and Windows, x86 and ARM, as single static executables with nothing else to install.
- **Query interfaces, in order:** an HTTP/JSON API for the historian queries above (enough for trends and Grafana), then SQL over Arrow Flight SQL through DataFusion for Python, BI tools and JDBC/ODBC clients. Sealed files stay readable by DuckDB, Polars and DataFusion without the server.
- **HTTP, not GraphQL or WebSockets.** Ingest and the historian queries are each one request and one answer, which plain HTTP/JSON (axum, on the tokio runtime Flight SQL needs anyway) serves and every client speaks. GraphQL's field selection buys nothing for fixed-shape answers of numeric arrays and adds a schema layer; ad-hoc queries go to SQL instead. Live subscriptions (`updates`) are the one case for a push channel, and will use WebSockets or server-sent events. JSON is parsed with exact float rounding, so lossless tags keep every bit.
- **The command-line tool never shares a data directory with a server.** The directory's files belong to the one process that has it open: opening the snapshot truncates a torn log tail and opening the archive removes files left by a crash, so even a read is a write. So every process that opens one takes its lock first (`vajradb::lock`): the standard library's advisory file lock (`File::try_lock`) on a `lock` file in the directory, held while the process runs. The operating system releases it when the process ends, killed or not, so there is no stale lock to detect or clean up; a second process gets an error naming the directory. `vajradb-cli export` reads through a running server's HTTP API (`/tags`, then `/recorded` per tag in time-range pages, written to the file as they arrive), which decodes exactly and merges late points as every query does; JSON floats are printed shortest and parsed exactly, so lossless values keep every bit. `import` sends batches to a server the same way. With `--dir` instead, both work on a stopped directory (creating it, for `import`) through the library's catalog, snapshot and archive, opened as the server opens them, and `import` seals at the end; the lock refuses a directory a server holds. `--dir` and `--server` choose the source; giving both is an error, and the server (at its default address) is the default, so existing usage is unchanged.
- **Export in time-range pages.** `/recorded` has no row limit, and the API is not the export's to change, so the export bounds each answer by its time range: it finds a tag's first and last points with `/plot` over all time at one interval, then reads from the first on with a span that starts at one time unit and grows (up to 16 times a page) while pages hold under half the target (`--page`, 100,000 points), and halves, re-reading, when one holds over twice it. Memory is then about one page, except for the answer that is dropped when the density jumps more than the span grew; a limit on `/recorded` would close that. The span restarts for each tag, since a span learnt on a sparse tag would read a dense one whole. Parquet is written as it goes through `file::ParquetWriter`, which holds at most a row group. Offline, the library reads a tag whole (`Series::of`), so memory there is one tag's history.
- **Embedded use later.** Because the core is a library, an in-process mode (a Rust crate, then Python bindings) can follow; it does not lead, since a historian's first job is to keep collecting unattended.
- **Not planned:** Postgres wire compatibility, clustering and replication, a GUI. Any of them can come later on the same core.
- **When:** a crate exists only once it has code. The repository is a Cargo workspace with every crate under `crates/` (today `vajradb`, `vajradb-server`, `vajradb-connect`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-cli`), sharing package fields and dependency versions from the root `Cargo.toml`. Library modules stay flat files until one gains a second part (`codec/` once more codecs arrive, say).

## Security

The server is meant to be reachable on a plant network, so its API authenticates clients and is served over TLS when configured, while a single-machine setup still needs no setup at all.

- **Off unless configured, and loud about it.** Without a tokens file the server authenticates nobody, as before, and listens on `127.0.0.1` by default; told to listen elsewhere without one, it logs a warning at start. Requiring tokens always would make every first run and test generate them first, for no gain on a loopback address.
- **Bearer tokens with roles**, not users and passwords: the clients are services (connectors, importers, dashboards), not people, and a token per client can be revoked alone. Roles are nested: `read` (every query and the catalog), `write` (and readings, what a connector needs), `admin` (and changing tags, which changes what is stored). The fourth power, writing output tags, gets its own role when output tags exist, since writing to the plant must not come with any existing token.
- **Tokens are stored hashed with SHA-256**, in a file the server reads at start (`--tokens`; one `HASH ROLE NAME` line each), so the file can be read without revealing a token. A plain hash is enough because the tokens are 32 random bytes (`vajradb-cli token` makes them): with 2^256 candidates there is no dictionary to try and no brute force to slow down, which is what salted, deliberately slow hashes (bcrypt, Argon2) are for; those protect low-entropy passwords and would add milliseconds to every request. Each presented token is hashed and compared with every stored hash in constant time, so timing reveals neither a match nor which one. Changing tokens means editing the file and restarting; a reload can come when restarts hurt.
- **401 and 403.** No token or an unknown one is `401`, a known token with too low a role `403`. A connector treats both as a setting to fix: it keeps the readings in its buffer and retries, instead of dropping them as it does a batch the server rejects with another 4xx.
- **TLS through rustls**, with no OpenSSL to install or patch: the server serves HTTPS with a PEM certificate and key (axum-server), and the clients (`vajradb-connect`, the CLI) accept `https://` URLs, trusting the public CAs (webpki-roots, built in, so behaviour does not depend on the machine's store) or only the CAs in a file given for a private CA. The crypto provider is aws-lc-rs in every crate: it is rustls's and ureq's default, and has post-quantum key exchange, where ring's provider is deprecated in rustls for lacking it. Each binary installs it as the process default, so a dependency that turns on another provider cannot leave rustls without one.
- **Flight SQL takes the same tokens and certificate** (see Queries): one token scheme, so a token revoked in the tokens file is revoked for both.
- **Secrets never on the command line**, where any user of the machine can read them in the process list: tokens and passwords come from a file named by an option or from an environment variable (`VAJRADB_TOKEN`, `VAJRADB_MQTT_PASSWORD`).

## Internals

Inside the server, VajraDB is split into subsystems along the lines established plant historians use, each owning its data and reached through a narrow interface:

| Subsystem | Owns |
|---|---|
| `catalog` | Tags and their settings (codec, deviation, step), in a text file rewritten atomically on each change; later security |
| `snapshot` | Each tag's current value, the write-ahead log and in-memory buffers, and running the codec as points arrive |
| `archive` | Sealed files and their summaries, history queries, merging late data |
| `updates` | Live subscriptions: telling clients when a value changes (later) |
| `api` | HTTP, and Flight SQL (`sql`) |

Points flow from `api` to `snapshot`, which logs them, updates the current value and compresses them, then hands sealed blocks to `archive`. Queries read `archive` and the unsealed data in `snapshot`, so the newest points are visible before they are sealed.

- **One process, not one per subsystem.** Established historians often run each subsystem as its own service, talking over IPC. VajraDB keeps them in the server process as modules of the `vajradb` library, calling each other directly or through channels where work is asynchronous (sealing). Separate processes are kept for where isolation pays: the connectors (see Deployment).
- **No trait or crate per subsystem** until a second implementation needs one. The boundaries still allow moving a subsystem into its own crate or process later.
- **Other subsystems such historians have are not needed.** Logging replaces the message log; sealed files are immutable, so backup is copying files; totalizers, batch and licensing are out of scope.
- **Codecs run streaming.** As in established historians, compression happens in the snapshot, one point at a time, so each codec is streaming: per-tag state that takes a point and returns any points now final, plus a call that ends a block. The slice functions in `codec` run the same code over a slice.

## Scope

The core stays tight: storage, compression, historian queries, and the MQTT and OPC UA connectors.

A concrete first use: the historian behind a Unified Namespace. Open-source stacks such as United Manufacturing Hub store history in TimescaleDB today; VajraDB aims to be a smaller drop-in alternative.

## Prior art

[ModelarDB](https://github.com/ModelarData/ModelarDB-RS) (Rust, Apache 2.0, Arrow, DataFusion and Parquet, with per-column error bounds and the Swing filter: the closest engine), Apache IoTDB (industrial, with swinging door built in) and its file format Apache TsFile, TDengine, InfluxDB 3 (Arrow, Parquet, DataFusion), VictoriaMetrics, ClickHouse codecs, United Manufacturing Hub (open-source Unified Namespace stack).

Papers and formats:
- **Error-bounded lines:** Swing and Slide filters (Elmeleegy et al., VLDB 2009), optimal streaming PLA (Luo and Yi, ICDE 2015), Sim-Piece (VLDB 2023), Mix-Piece. Also SZ and ZFP.
- **Lossless floats:** Gorilla, Chimp, Elf and Elf+, Camel, DeXOR, ALP. Comparative studies: Hishida et al. (PVLDB 2025), Matt et al. (2025).
- **Formats and encodings:** Vortex, FastLanes, Pco (pcodec), Parquet, TsFile.

### Relationship to ModelarDB

VajraDB stays a separate project from ModelarDB (decided 2026-12-07). It builds its own engine and learns from ModelarDB's design and papers where they apply.

Compressing to a guaranteed error is what both projects do, so it is not what sets VajraDB apart. What does is the historian layer: tag-centric storage, step tags and quality codes, historian queries (recorded, interpolated, plot values, time-weighted aggregates, snapshot), connectors with store-and-forward and output tags, and migration from existing historians. ModelarDB stays in the benchmarks as the most direct comparison for compression.

When comparing with TimescaleDB, configure it fairly: a narrow table `(tag, time, value)`, `compress_segmentby` on the tag ID and `compress_orderby` on time.
