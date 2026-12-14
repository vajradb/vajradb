# Changelog

What changed in each release of VajraDB, newest first. Releases are downloaded from [Releases](https://github.com/vajradb/vajradb/releases); the [user guide](https://vajradb.github.io/docs/) describes the current one.

## 0.5.0 - 2026-12-13

VajraDB 0.5.0 keeps writes flowing while the server seals, lets you try a tag change before applying it, and makes secure OPC UA connections easier to provision and keep running. Upgrading from 0.4.x needs no steps: install the new programs or images in place of the old ones; data directories, options and the HTTP API are unchanged.

### New

- **Try a tag change first.** `PUT /tags?dry_run=true`, the MCP tool `define_tag` with `dry_run`, and `vajradb-cli settings` and `metadata` with `--dry-run` make every check a real change makes and answer, per tag, whether it is new, changed or unchanged, with each field's old and new value. Nothing is written. See [Running the server](https://vajradb.github.io/docs/user/server/), "Trying a change first".
- **Trust an OPC UA server's certificate from a file.** `vajradb-opcua --server-cert FILE` (DER or PEM), with `Sign` or `SignAndEncrypt`, trusts that certificate once the server presents it, so a provisioned connector connects on its first run. A server presenting a different certificate is refused, naming both thumbprints. See [OPC UA](https://vajradb.github.io/docs/user/opcua/), "Trusting the server".

### Improved

- **Writes and queries no longer wait for a seal.** The server holds them up only briefly as a seal starts and ends, not while it compresses readings and writes files: under a tenth of a second at 100,000 tags, and about half a second at a million tags, where writes used to wait several seconds.
- **A secure OPC UA connector follows a server whose certificate changes.** If the new certificate is already trusted, the connector reconnects with it without a restart; if not, it stops with the same error it gives at start, the certificate in `rejected/` for you to review.
- **A secure OPC UA connector reports while it waits for its server.** Its health tags are written from the start, so `endpoint/connected` reads 0 until the server answers.
- **Faster imports of many new tags.** `vajradb-cli import --codec` through a server defines tags 1,000 per request instead of one at a time.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.5.0`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.4.2 - 2026-12-13

VajraDB 0.4.2 is a security update for the OPC UA connector. Upgrade `vajradb-opcua` if it connects with `--security-mode Sign` or `SignAndEncrypt`; nothing else changes, and upgrading from 0.4.0 or 0.4.1 needs no steps.

### Security

- **OPC UA encrypted sessions.** The RSA implementation `vajradb-opcua` used for signed and encrypted sessions was open to a timing attack that could, over many sessions, reveal the connector's private key (RUSTSEC-2023-0071, the Marvin attack). 0.4.2 uses a fixed implementation. A connector using security None (the default) was not affected. If a connector ran with Sign or SignAndEncrypt where an attacker could observe its sessions, consider replacing its certificate: delete `own/cert.der` and `private/private.pem` under its `--pki` folder, start 0.4.2 to make new ones, and trust the new certificate on the OPC UA server.

### Improved

- **OPC UA connections.** The OPC UA library update brings its own fixes: the server's certificate is checked before a user's password is encrypted for it, readings lost when a connection drops are sent again once it returns, and reconnecting is more reliable.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.4.2`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.4.1 - 2026-12-12

VajraDB 0.4.1 adds `--version` to every program. Nothing else changes, and upgrading from 0.4.0 needs no steps: install the new programs or images in place of the old ones.

### New

- **`--version`** (or `-V`) on `vajradb-server`, `vajradb-mqtt`, `vajradb-opcua`, `vajradb-modbus` and `vajradb-cli` prints the program's name and version, such as `vajradb-server 0.4.1`; `vajradb-cli version` too.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Container images: `ghcr.io/vajradb/vajradb:0.4.1`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## 0.4.0 - 2026-12-12

VajraDB 0.4.0 is the first release published as binaries and container images only. It is free to use under the [PolyForm Internal Use License 1.0.0](https://github.com/vajradb/vajradb/blob/main/LICENSE.md) with [additional permissions](https://github.com/vajradb/vajradb/blob/main/PERMISSIONS.md): in your own operations, production included, for personal use, learning or evaluation, or as a contractor for someone who does. Selling it, redistributing it or offering it to others as a service is not allowed. Each archive and image carries these terms, the [notices](https://github.com/vajradb/vajradb/blob/main/NOTICE.md) and the licenses of the open-source components it contains.

### Before you upgrade

- **Data directories from 0.3 or earlier do not open in 0.4.** Export each one with `vajradb-cli export --dir` of the release that wrote it, then `vajradb-cli import --dir` the export into a new directory with 0.4. A 0.4 server started on an older directory refuses it and says this. From 0.4 on, a data directory opens in every later release as it is.
- **The tag catalog is no longer a text file to edit by hand.** Change tags with `PUT /tags`, or with `vajradb-cli settings --dir` and `metadata --dir` on a stopped directory.
- **Let each connector's buffer drain** before upgrading it.
- **OPC UA discovery rules may match more variables:** `type=` now also matches subtypes of the type named. Check what `vajradb-opcua browse --rules` lists before using its output.

### New

- **OPC UA security and login.** `vajradb-opcua` and `vajradb-opcua browse` connect with `--security-mode Sign` or `SignAndEncrypt`, trust the server's certificate explicitly, and log in with a user and password or a user certificate. Without these options they connect as before. See [OPC UA, Security and login](https://vajradb.github.io/docs/user/opcua/).
- **Define many tags in one request.** `PUT /tags` takes an array of up to 10,000 tags, applied together or not at all; `vajradb-cli settings` and `metadata` use it and are much faster on large tag lists.
- **OPC UA discovery rules by data type name**, such as `datatype=Double` or `datatype=Number`, as well as by node id.
- **Web page links** open the tag tree at the tag, and `search=` in a link fills in **Search tags**.

### Improved

- **Connectors keep the good readings of a refused batch.** When the server refuses a batch, for example because one reading is too far ahead of its clock, only the refused readings are dropped and counted, in the new health tag `readings/refused`.
- **Large tag counts.** Sealing a million tags with a reading each takes seconds instead of minutes, and the server's memory no longer grows with each seal at that scale.

### Other changes

- The Python client is released on its own from [vajradb/vajradb-python](https://github.com/vajradb/vajradb-python); `pip install vajradb` works as before.
- VajraDB 0.1.0 to 0.3.0 stay under the Apache License 2.0 for anyone who has a copy.

### Install

See [Install](https://vajradb.github.io/docs/user/install/). Archives for `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` need glibc 2.35 or newer; container images: `ghcr.io/vajradb/vajradb:0.4.0`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`.

## Earlier releases

VajraDB 0.1.0 to 0.3.0 were released under the Apache License 2.0 and are not downloadable here. A data directory they wrote opens in 0.4 only through `vajradb-cli export` and `import`.

## 0.3.0 - 2026-12-10

- **Python client** (`pip install vajradb`), with wide tables, deleting tags and purging.
- **Subscribing to new readings**: `GET /subscribe` sends each reading as it is written, as server-sent events, and a client that reconnects with a cursor gets what it missed.
- **Statistics per interval**: `GET /stats`, SQL's `stats` and MCP's `stats` give averages, minimum and maximum with their times, count, range, standard deviation and percentage Good.
- **Wide tables**: `GET /wide`, SQL's `wide` and MCP's `wide` give several tags on one time grid; `vajradb-cli export --wide` writes them to CSV or Parquet.
- **OPC UA discovery rules**: `vajradb-opcua browse --rules` chooses and names the variables that become tags; `--known` lists only new ones.
- **Suggested error bounds**: `vajradb-cli settings` loads the settings `vajradb-cli suggest` proposes; MCP's `suggest_bound` gives the same to an agent.
- **The web page** follows new readings live, keeps its trend in its link, gives each tag its own axis and takes sub-second times.
- **Long queries no longer hold up writes.**
- **Breaking: readings too far ahead of the clock are refused**, more than `--max-ahead` seconds (default 600); a writer storing forecasts needs `--max-ahead 0`.

## 0.2.0 - 2026-12-10

- **A web page** for browsing tags and their trends, built into the server.
- **Prometheus metrics** at `GET /metrics`.
- **Connector health as tags** under `_vajradb/connector/NAME/`, with `--name` and `--health-ms`.
- **Tags that stopped updating**: `stale_after` per tag, and `GET /tags?stale=true`.
- **Purging deleted tags through a running server**: `POST /purge` and MCP's `purge`.
- **HTTP queries** take several tags at once, RFC 3339 times, `bad=null`, and `/plot` by interval width.
- **Modbus**: bits of a register, 64-bit types, byte-swapped registers, and RTU over TCP.
- **A guide to Grafana.**
- Maintenance no longer holds up writes and queries, and memory stays flat as seals pile up.
- **Breaking: a server listening on a loopback address answers only requests addressed to a loopback host** (`localhost`, `127.x.x.x`, `[::1]`).

## 0.1.2 - 2026-12-09

- **The Modbus connector**, `vajradb-modbus`, for Modbus TCP and RTU devices, also as a container image.
- **Tag metadata** (description, unit, labels), browsing by path and searching tags, over HTTP and MCP; `vajradb-opcua browse --metadata` and `vajradb-cli metadata` load it.
- **Deleting tags** (`DELETE /tags`, MCP, `vajradb-cli delete`) and **purging** their history (`vajradb-cli purge`).
- **Tokens limited to tags**, `GET /server`, `--threads`, and container images of the MQTT and OPC UA connectors.
- **Fixed**: readings could be lost, or returned twice, after a crash during maintenance; other tools' files in the data directory are left alone.

## 0.1.1 - 2026-12-08

- **MCP for AI agents** at `/mcp`, read-only by role, with writing tools for `write` and `admin` tokens, and `vajradb-cli mcp` for stdio clients.
- **Late readings folded into the archive** automatically, and on demand with `vajradb-cli compact`.
- **OPC UA**: `vajradb-opcua browse` lists a server's variables as a node list; the node list reloads on SIGHUP.
- **`vajradb-cli import`** reads Parquet from other tools and large files in batches.
- Faster plot, time-weighted and single-tag queries.

## 0.1.0 - 2026-12-08

The first release: the historian server with error-bounded compression per tag, an HTTP API and SQL over Arrow Flight SQL, tokens and TLS; the MQTT (Unified Namespace and Sparkplug B) and OPC UA connectors with store-and-forward buffers; and `vajradb-cli` to import, export, inspect and benchmark.
