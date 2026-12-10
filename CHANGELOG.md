# Changelog

Every notable change to VajraDB is listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html) as the [versioning policy](docs/design.md#versioning) applies it to VajraDB: from 0.1, the binaries' options, the HTTP API and the data directory are what a version number promises.

## [Unreleased]

### Added

- **Discovery rules for OPC UA browse**: `vajradb-opcua browse --rules FILE` chooses the variables that become tags and names them, a rule per line (`include` or `exclude`; by browse path or name glob, by the type definition of the variable or an object above it, by data type; a tag template from the browse path), and `--known nodes.tsv` lists only the variables the node list does not have yet, so a scheduled run writes newly found nodes to a file for review, never to the node list (docs/user/opcua.md, Discovery rules).
- **The web page follows new readings as they are written**: the current value and a trend that ends now are fed by `GET /subscribe` instead of a refresh every 5 seconds, which remains the fallback while the subscription is down (docs/user/web.md, Trend).
- **The web page's trend in its link, an axis per tag, sub-second From and To**: the page's address holds the trend's tags and its range and opens them; choosing a tag in the legend shows its value axis; **From** and **To** are text, a local time with a fraction of the second down to the directory's unit, kept exact (docs/user/web.md).
- **Loading suggested settings, and suggestions over MCP**: `vajradb-cli settings` loads a file of `PUT /tags` lines (as `vajradb-cli suggest --out` writes them, now without `max_gap`) into a server or a stopped directory (`--dir`), checked whole first, each tag keeping its `max_gap` unless its line sets one; MCP's `suggest_bound` tool (role `read`) gives an agent the same suggestion from a lossless tag's recorded readings (docs/user/cli.md, settings; docs/user/mcp.md).
- **More in the Python client**: wide tables (`wide()`, many tags on one grid as one table, read in pages), deleting tags and purging (docs/user/python.md).

### Changed

- **A long query no longer holds up writes.** A query holds the store's lock only to take its view of the archive's index and the snapshot's unsealed points, then reads files without it, so writes and seals are answered while a long `/recorded`, `/stats`, `/wide`, SQL or MCP query runs; files a compaction, merge or purge replaces stay on disk until the queries reading them end.
- **`GET /server` and MCP's `server` tool report `max_ahead`**, how far ahead of the server's clock a reading may be; a batch with some readings too far ahead is still refused whole, as for any bad reading (docs/user/server.md; docs/design.md).

## [0.3.0-rc.1] - 2026-12-10

A release candidate for 0.3.0, and the first run of the release workflow that publishes the Python client to PyPI.

### Added

- **A Python client**, `pip install vajradb`: the historian queries (several tags per call, `recorded` without the 1,000,000-value bound) and SQL over Flight SQL as Arrow tables (to pandas or Polars), times as timestamps in the directory's unit; writing readings from lists of dicts or tables, defining tags; tokens and TLS. Released with the server, the same version (docs/user/python.md).
- **A suggested error bound from the data**: `vajradb-cli suggest` estimates each tag's noise floor from its readings (CSV files, or a server's lossless tags through `/recorded`) and proposes `dev` (three times the noise's standard deviation, rounded up to 1, 2 or 5) and `step`, with `bench`'s compression at them; `--out` writes them as `PUT /tags` lines to review and load (docs/user/cli.md, suggest; docs/user/tags.md, The error bound).

### Changed

- **Breaking: readings too far ahead of the clock are refused.** A batch holding a reading more than `--max-ahead` seconds (default 600, 10 minutes) ahead of the server's clock is answered `400` naming the readings, over HTTP, MCP and from every connector (which logs and drops it), instead of becoming the tag's current value and making every real reading after it late. A writer that stores future times, forecasts say, needs the server started with `--max-ahead 0`. `vajradb-cli import` refuses such a file before writing anything, into a server or offline (`--dir`), unless given `--max-ahead 0` (docs/user/server.md, Writing readings; docs/user/cli.md, import).
- **Subscribing to new readings**: `GET /subscribe` (role `read`) sends each new reading of the tags named, or of the tags under a path, as it is written, once on disk, as server-sent events, late ones marked; with `after`, a cursor, the stored points after it first, so a client that reconnects gets what it missed. A client 65,536 readings behind is dropped with a message instead of holding up writes (docs/user/server.md, Subscribing to new readings).

### Added

- **Statistics per interval**: `GET /stats`, SQL's `stats(tag, start, end[, interval])` and MCP's `stats` tool give, for a range or for each interval of it, the event-weighted average (over the stored points) and the time-weighted average (over the line read between them), the minimum and maximum with their times, the count, range and standard deviation, and the percentage of the interval with Good quality. Without an interval, one row describes the whole range.
- **Wide tables**: `GET /wide` (JSON rows, or CSV with `format=csv`), SQL's `wide(start, end, interval, tag, ...)` and MCP's `wide` tool give several tags on one time grid, a value and a quality column per tag, each tag read as `/interpolated` reads it; `vajradb-cli export --wide INTERVAL --start T --end T` writes the same to CSV or Parquet, Bad values empty. `export` takes `--tag` repeated.

## [0.2.0] - 2026-12-10

A web page for browsing tags and their trends, Prometheus metrics, connector health as tags, tags that stopped updating, purging through a running server, several tags and RFC 3339 times in HTTP queries, and compaction and purging that no longer hold up writes and queries.

**Breaking:** a server listening on a loopback address now answers only requests addressed to a loopback host name (`localhost`, `127.x.x.x`, `[::1]`); a client reaching it through another name gets `403` and must use `localhost` or the address (see Changed). A catalog with `stale_after` set cannot be read by an earlier version.

### Added

- **More on the web page's trend**: pointing at (or tapping) it reads out the time, each tag's value and its quality there; up to six tags on one trend, each in its colour and scaled to its own values (**+** beside a tag); the current value, and a range ending now, refresh every 5 seconds while the page is open; and in a `us` or `ns` directory it zooms below a millisecond, its times shown to the unit's last digit. Uncertain stretches are now dashed rather than orange (docs/user/web.md, Trend).
- **The web page's trend starts at the range's start**: it draws the value in force there (from `/interpolated`, or the current value when the last reading is before the range), so a held value or a long gap no longer leaves the left of the trend empty, and it ends at the right edge with the value there (a `deadband` tag's last value held) (docs/user/web.md, Trend).
- **Finding tags that stopped updating**: a tag can set `stale_after`, the longest it should go without a reading (metadata, set with `PUT /tags` or MCP's `define_tag`). `GET /tags?stale=true` and MCP's `find_tags` with `stale` list the tags whose current value is older than that, or that never had one, each with its `last` time, or with `stale_after=AGE` every tag older than an age given; the SQL `tags` table gains `stale_after`, `last` and `stale` columns, `describe_tag` says whether the tag is stale, and `/metrics` counts them in `vajradb_stale_tags`. Only current values in memory are looked at, no archive file. A catalog with `stale_after` set cannot be read by an earlier version (docs/user/tags.md, Tags that stop updating; docs/user/server.md, Finding stale tags).
- **Bad values as null over HTTP**: `bad=null` on `/recorded`, `/plot` and `/snapshot` gives a Bad stored point's value as `null`, as SQL and MCP do, so a chart breaks its line there instead of drawing it to 0; without it, the value is as stored, as before. The web page uses it, and shows no value for a Bad current value or recorded row (docs/user/server.md, Queries).
- **Several tags in one HTTP query**: `/recorded`, `/interpolated`, `/plot` and `/time-weighted` take up to 100 tags as `tag` repeated, answering an object of each tag's answer by tag (one tag answers as before); the bounds count all the tags together, and `/recorded`'s pages are per tag (docs/user/server.md, Queries).
- **Plot by interval width**: `/plot` takes `interval`, a width in the directory's unit (such as Grafana's `${__interval_ms}`), as an alternative to `intervals`, SQL's `plot` an interval (`interval '1 minute'`) in place of the count, and MCP's `plot` tool `interval` as HTTP does; at most 250,000 intervals (2,500 in MCP) (docs/user/server.md, Queries; docs/user/sql.md).
- **Times as RFC 3339 in HTTP queries**: `start` and `end` of `/recorded`, `/interpolated`, `/plot` and `/time-weighted` take an RFC 3339 timestamp (`2026-01-01T00:00:00Z`, or with an offset) as well as a whole number in the directory's unit, converted exactly, a time finer than the unit rounded inwards as SQL and MCP round it (docs/user/server.md, Queries).
- **A web page for browsing tags and their trends**, at the server's address (`/`): the tag tree and search, a tag's metadata, settings and current value, a trend over a chosen range that zooms by dragging, with Bad and Uncertain quality marked, the recorded values in pages, and a CSV download in `vajradb-cli export`'s format. Built into the server, reading only through the HTTP API; with `--tokens` it asks for a token (a `read` one is enough) and keeps it in the browser tab. Its own files (`/`, `/ui/`) are served without a token; they hold no data (docs/user/web.md).
- **Purging deleted tags through a running server**: `POST /purge` and MCP's `purge` tool (role `admin`; a token limited to tags is refused) remove deleted tags' history from disk while the server goes on answering, a bounded step at a time, between which writes and queries go on; crash-safe as `vajradb-cli purge --dir` is. The answer lists the tags purged, the archive files removed and the bytes freed (docs/user/server.md, Purging deleted tags).
- **More Modbus register types**: one bit of a holding or input register as a Boolean (`bool.N`, bit 0 the least significant), 64-bit integers and floats (`u64`, `i64`, `f64`, the highest word first or, with `-swap`, the lowest), and byte-swapped registers (`-byteswap` on any number type, alone or after `-swap`). A 64-bit integer beyond 2^53 is stored as the nearest float (docs/user/modbus.md, The register map).
- **A guide to Grafana**: dashboards over SQL (Grafana's InfluxDB data source in SQL mode) or the HTTP API (the Infinity data source), with a read-only token and TLS, provisioning files, a trend and a table each, and Bad quality shown as gaps (docs/user/grafana.md).
- **Modbus RTU over TCP**: a register map link `rtutcp:HOST:PORT` polls RTU frames over a TCP connection, for serial-to-Ethernet converters that pass them unchanged (docs/user/modbus.md, The register map).

- **Server metrics for Prometheus**: `GET /metrics` (role `read`) answers in the Prometheus text format: the process (CPU, memory, threads, open files, start time; Linux), the data directory's volume, the archive's files, bytes and summary memory, tags, the snapshot's unsealed readings, writes accepted and refused with the write-ahead log's sync time, seals and compactions (time, failures, files and bytes written, the last one's time), and HTTP requests, Flight SQL calls and MCP tool calls with their time as histograms; cheap enough to scrape every few seconds (docs/user/server.md, Monitoring).

- **Connector health as tags**: every connector writes its state every minute under `_vajradb/connector/NAME/`: whether its broker, OPC UA server or each Modbus device is connected (with the reason as a Bad quality when not), readings received, sent, dropped, skipped, rejected and unreadable, the buffer's unsent readings, bytes and oldest reading's age, the last send's time, and its CPU and memory (Linux). Written through the buffer, so health from a server outage arrives once it is back. New options `--name` (default `PROGRAM@HOST`) and `--health-ms` (default 60000, `0` for never). The connector defines its health tags, lossless, when its token allows (no tokens, or `admin`); with a `write` token they are skipped. Health readings go to the server apart from the other readings: a token limited to a prefix that does not cover them gets them refused (403), and they are dropped with one log line while the readings go on (docs/user/mqtt.md, opcua.md, modbus.md, Health tags).

### Changed

- **A purge folds late files in a bounded group at a time** (`POST /purge`, `vajradb-cli purge`): the oldest late files, up to about 256 MiB of files read and rewritten, rather than every late file at once, so its extra disk stays about one group's throughout; late files without deleted tags' readings may stay, read as before (docs/design.md, Storage).
- **Compaction, merging and purging no longer hold up writes and queries**: the server writes their new files without its store lock and takes it only to swap the files in, so writes and queries wait for that swap rather than a whole compaction or a purge step's 256 MiB group. Merging small files now runs right after a seal instead of before it. Crash safety is unchanged (docs/design.md, Storage).
- **The Grafana guide's HTTP panels** use these: RFC 3339 times (any time unit), `/plot` by `${__interval_ms}`, `bad=null` in place of a JSONata step, and several tags in one query; its SQL trend gives `plot` an interval in place of arithmetic (docs/user/grafana.md).
- **Breaking: a server listening on a loopback address answers only requests addressed to a loopback host** (`localhost`, `127.x.x.x`, `[::1]`), on every path as `/mcp` already did; others get `403`. A client reaching it through another host name that resolves to 127.0.0.1 must use `localhost` or the address (docs/user/server.md, Authentication and TLS).
- **Small archive files are merged as they pile up**, so the summaries the server keeps in memory grow with the readings stored, not with the number of seals: before storing a seal, once there are 64 small data files, the oldest are merged into larger ones (each tag's blocks joined), behind the compaction journal; answers are unchanged. Measured with 1,000 tags sealed every 600 s, a month of seals took 1.26 GB of memory and 117 s to open; it now takes about 30 MB and 25 ms (docs/design.md, Storage; docs/user/data-on-disk.md, Merged files). Directories from 0.1.x open as they are and are merged as new seals arrive.
- **`vajradb-cli purge` needs at most about 256 MiB of extra disk** (one group of files) instead of up to the archive's size again: it rewrites the files holding deleted tags' history a group at a time, each group its own crash-safe step, and removes `archive/deleted` after the last; it now also prints the tags purged, the files removed and the bytes freed (docs/design.md, Storage; docs/user/cli.md, purge).
- **Opening a data directory with many archive files is much faster**: each tag's summaries are sorted once, not as each file is read.

## [0.1.2] - 2026-12-09

A fix for compaction after a crash, the Modbus connector, tag metadata, search and browsing, deleting and purging tags, and the server as a Rust library.

### Added

- **The server as a Rust library**: `vajradb-server` has a library target (`Config`, `Server::open`, `with_router`, `serve`) that runs the same server with routes and middleware of a program's own, behind the same token check; the binary is unchanged. The library's API is not yet promised across versions (docs/design.md, Where the server can be extended).
- **`vajradb-modbus`, the Modbus connector**: polls Modbus TCP devices and Modbus RTU devices on a serial line, each at its own interval, from a register map file (devices with their link, unit id and interval; tags with register kind, address, type `bool`, `u16`, `i16`, `u32`, `i32` or `f32` in either word order, optional scale and offset), reading neighbouring registers in one request; a value read is Good, and a device that stops answering gives its tags one Bad reading until it answers again; the map is reread on SIGHUP, and SIGTERM stops it cleanly; through the same store-and-forward buffer as the other connectors, released as a binary and a container image, `ghcr.io/vajradb/vajradb-modbus` (docs/user/modbus.md).
- **Tag metadata and browsing by path**: a tag may have a `description`, a `unit` (its engineering unit) and `labels` (`key=value`), set with `PUT /tags` or MCP's `define_tag`, alone or with the settings (without `codec`, the settings stay), returned by `GET /tags` and as new columns of the SQL `tags` table (`description`, `unit`, `labels`), and kept in `catalog.tsv` as optional columns, so existing catalogs open unchanged. `GET /browse?path=...` lists the paths (with their tag counts) and tags directly beneath a path. New MCP tools for every role: `browse`, `find_tags` (search over names, descriptions, units and labels) and `describe_tag` (settings, metadata and current value). `vajradb-opcua browse --metadata FILE` writes each variable's description and engineering unit, and `vajradb-cli metadata FILE` loads such a file into the catalog (docs/user/tags.md, Names, paths and metadata).
- **`vajradb-cli metadata --dir DIR FILE`**: loads a tag metadata file into a stopped data directory, locked as `import --dir` locks it, with the same checks, for setting up a directory before the server first starts (docs/user/cli.md, metadata).
- **Searching tags over HTTP**: `GET /tags?search=TEXT&path=PATH&limit=N` answers as MCP's `find_tags`, `{"tags": [...], "truncated": ...}`; `GET /tags` without these parameters is unchanged (docs/user/server.md, Finding tags).
- **`GET /server` and MCP's `server` tool** (role `read`): how the server runs, read-only: the version, the time unit, `--seal-every` and when the last seal ended, `--format`, Flight SQL's address, whether TLS and tokens are on, and the data directory's size and data, late and summary file counts; never a path or a secret (docs/user/server.md, How the server runs).
- **Deleting a tag**: `DELETE /tags?tag=...` and MCP's `delete_tag` tool (role `admin`; a token limited to tags deletes only those) remove a tag from the catalog and its history, current value and unsealed readings from every query, the SQL tables and MCP at once; the archive files keep the data, unreachable. A tag defined again starts empty. The deletion is recorded in a new file, `archive/deleted`; directories without it open as before (docs/user/server.md, Deleting a tag).
- **`vajradb-cli delete --dir DIR --tag TAG`**: deletes a tag in a stopped data directory as `DELETE /tags` does (seal, hide its history, drop its current value, remove it from the catalog); an unknown tag is an error (docs/user/cli.md, delete).
- **`vajradb-cli purge --dir DIR`**: removes deleted tags' history from a stopped data directory for good, rewriting the archive files that hold it (late files folded in, as by `compact`) and removing `archive/deleted` once it is all gone; crash-safe as compaction is, every other tag answering the same throughout; a directory with nothing deleted is left as it is (docs/user/cli.md, purge).
- **`vajradb-server --threads N`**: the number of worker threads (default unchanged, one per CPU core), for running many servers on one machine; disk work and queries still start threads as needed, which end when idle (docs/user/server.md, Threads).
- **Container images of the connectors**: each release publishes `ghcr.io/vajradb/vajradb-mqtt` and `ghcr.io/vajradb/vajradb-opcua` beside the server's, for x86_64 and aarch64, each with its buffer in a volume at `/buffer`; the OPC UA connector reads its node list from `/config/nodes.tsv` and reloads it on `docker kill -s HUP` (docs/user/install.md, Container images).
- **Tokens limited to tags**: in the tokens file, `write:PREFIX` or `admin:PREFIX` lets a token write readings and define tags only for tags starting with `PREFIX`; a batch with any other tag gets `403` (a tool error over MCP) and nothing is written. Reads are not limited. Existing tokens files are read as before (docs/user/server.md, Make tokens).

### Changed

- **Faster reads from Vortex archives**: a query that reads several archive files no longer spends about a millisecond per file setting up the Vortex reader; a day sealed hourly plots in about 3 ms instead of 25, and opening a data directory reads its summary files as much faster.
- `vajradb-opcua` asks for refused nodes at once when the connection to the OPC UA server comes back, and the waits between tries start again from 5 seconds, instead of going on from up to a minute.

### Fixed

- Files and folders of other tools in the data directory are left alone: the archive no longer removes an unknown file with a `.vortex`, `.parquet` or `.tmp` extension in `archive/`, nor refuses to open beside a folder or an unreadable file with such a name, and `GET /server` no longer counts them among its files. The names VajraDB owns are listed in docs/user/data-on-disk.md (Other files in the directory).
- `vajradb-opcua` deletes a second subscription, or a second monitored item for a node, should a reconnect leave one, so a node's values are not received twice.
- A compaction stopped by a crash no longer loses the readings of a data file it had read but left unchanged: undoing the compaction on the next start removed that file.
- After a compaction that rewrote a data file with the same contents, queries no longer return that file's readings twice until the server restarts.

## [0.1.1] - 2026-12-08

Compaction, plot and time-weighted queries from summaries, MCP for AI agents, OPC UA browsing and node-list reloads, and streaming imports, including Parquet from other tools.

### Added

- **`vajradb-cli mcp`**: an MCP server on stdin and stdout for clients that only launch local servers, relaying to a server's `/mcp` over HTTP or HTTPS with `--server`, `--ca` and the token as the other commands take them (docs/user/mcp.md, Stdio clients).
- **MCP tools that write**: with a `write` token an agent is offered `write_readings`, and with an `admin` token `define_tag`, `POST /points` and `PUT /tags` as tools with the same checks (a bad reading rejects the whole call) and the same durability. A `read` token still sees only the queries, and a call above the token's role is refused (docs/user/mcp.md, Which token).
- **Compaction**: the server folds late readings into the archive's data files once 16 late files have piled up, right after a seal, and removes the late files, so reads no longer merge them each time. Every query answers as before; a crash part way is finished or undone when the archive is next opened. After a restart, a tag whose last sealed reading was replaced by a late one now shows the late value as its snapshot, as it did before the restart.
- **MCP for AI agents**: `vajradb-server` serves the Model Context Protocol at `/mcp` on its HTTP address, behind the same tokens and TLS, so Claude Code and other MCP clients can list tags and run the snapshot, recorded, interpolated, plot, time-weighted and SQL queries, read-only, in pages of a row limit (docs/user/mcp.md).
- `vajradb-cli import` reads Parquet written by other tools: `tag` as any Arrow text type (Utf8, LargeUtf8, Utf8View or dictionary-encoded), `t` as a timestamp in any unit or Int64, and Snappy-compressed files (the default of pyarrow, pandas, DuckDB and Spark).

- `vajradb-cli compact --dir DIR` compacts a stopped data directory on demand, after an offline import of late readings say, and prints how many late files it folded in; it refuses a directory a running server holds.
- `vajradb-opcua browse` lists an OPC UA server's numeric and Boolean variables as a node list, each with a tag suggested from its browse path, within a depth and a count (`--root`, `--depth`, `--max-nodes`) (docs/user/opcua.md).
- `vajradb-opcua` rereads its node list on SIGHUP (`systemctl reload`, with `ExecReload` in the unit file): it subscribes to the nodes added, drops the nodes removed and keeps the others without a gap; a bad list is refused with its line, and the old one kept.

### Changed

- **Faster plot and time-weighted queries over long ranges**: `/plot` and `/time-weighted` answer each archive block that lies inside the range (for plot, inside one interval) and has no late readings near it from its summary instead of reading its points, with the same answers (a time-weighted integral can differ in the last bits, the sum being taken in another order). Summary files gain the times of each block's minimum and maximum; files written by 0.1 are still read.
- `vajradb-opcua` asks the OPC UA server again for nodes it refused (an unknown node id, say), after 5 seconds and then up to every minute, and after a reconnect, and logs when it takes them, instead of leaving them out until the connector restarts.
- **Faster reads of one tag**: a query reads only the tag's rows from each archive file, not the whole file with every tag in it; with 1,000 tags per seal, a tag's block reads about 50 times faster from Vortex and 600 times from Parquet.
- `vajradb-cli import` reads each file, CSV or Parquet, in batches of `--batch` readings, twice: once to check every line and time, then to write, so memory holds a batch rather than the file, and a bad line anywhere is still refused before anything is written. Offline (`--dir`), it seals every million readings.
- `vajradb-cli export` writes a directory in seconds to Parquet with `t` as a millisecond timestamp (the same instants exactly), since Parquet has no seconds timestamp and DuckDB and pyarrow read the old integer column as plain numbers; `t` names the directory's unit in its field metadata, and importing the file into a new directory still creates it in seconds.

## [0.1.0] - 2026-12-08

The first release. Linux x86_64 and aarch64.

### Added

- **Error-bounded compression**, per tag: swinging door and `pla` (optimal disjoint line segments) for continuous tags and deadband for step tags, every value read back within the tag's `dev`, snapped to a per-tag grid (`step`); `lossless` tags stored bit for bit; a maximum time between stored points (`max_gap`). A block is stored losslessly when that is smaller.
- **Storage**: a catalog of tags and their settings; a write-ahead log, synced before a write is acknowledged and replayed after a crash; each tag's current value; late and out-of-order readings stored exactly and merged in when read; OPC UA status codes as quality, the codec running per stretch of equal quality; sealing into immutable Vortex or Parquet archive files (`--format`) with per-tag summaries, readable by DuckDB, Polars and DataFusion; a lock on the data directory; the directory's time unit (`--unit`: seconds, milliseconds, microseconds or nanoseconds), which the connectors and `vajradb-cli import` convert their times to (`import` exactly, refusing a time it would have to round).
- **`vajradb-server`**, the historian: an HTTP/JSON API for tags (`/tags`), writing readings (`/points`) and the historian queries (`/snapshot`, `/recorded`, in pages with `limit`, `/interpolated`, `/plot`, `/time-weighted`), each reading only the archive files its time range needs; SQL over Arrow Flight SQL (`--flight`), the same queries as table functions, taking and giving times as timestamps in the directory's unit; sealing every `--seal-every` seconds and on SIGTERM or Ctrl-C.
- **Authentication and TLS**: bearer tokens with `read`, `write` and `admin` roles (`--tokens`, stored hashed), HTTPS and Flight SQL over TLS (`--tls-cert`, `--tls-key`), through rustls with aws-lc-rs.
- **`vajradb-mqtt`**, the MQTT connector: Unified Namespace topics with JSON payloads and Sparkplug B, TLS and logins to the broker, acknowledging messages once they are on disk.
- **`vajradb-opcua`**, the OPC UA connector: subscriptions to a list of nodes, status codes kept as quality, reconnecting forever.
- **Store-and-forward**: both connectors buffer readings on disk and send them to the server in order, retrying until it takes them.
- **`vajradb-cli`**: `import` (CSV or an export's Parquet, to a server or offline into a stopped data directory), `export` (CSV or Parquet, through a server or from a stopped data directory, in pages of a bounded number of points, naming the unit of its times: a UTC timestamp in Parquet, `t_ms` and the like in CSV), `inspect` (a file's schema and summaries), `token` (API tokens) and `bench` (the compression benchmark, on a synthetic signal or a CSV file).
- **Releases**: binaries for Linux x86_64 and aarch64 with SHA-256 checksums, and a container image of the server, `ghcr.io/vajradb/vajradb`.
- **Docs**: a user guide and the design and compression notes, at <https://vajradb.github.io/vajradb/>.

[Unreleased]: https://github.com/vajradb/vajradb/compare/v0.3.0-rc.1...main
[0.3.0-rc.1]: https://github.com/vajradb/vajradb/compare/v0.2.0...v0.3.0-rc.1
[0.2.0]: https://github.com/vajradb/vajradb/compare/v0.1.2...v0.2.0
[0.1.2]: https://github.com/vajradb/vajradb/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/vajradb/vajradb/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/vajradb/vajradb/releases/tag/v0.1.0
