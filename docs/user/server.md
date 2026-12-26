# Running the server

`vajradb-server` is the historian: it takes readings over HTTP, makes each batch durable before it answers, seals readings into archive files periodically, and answers the historian queries over HTTP with JSON, and, when turned on, over [SQL](sql.md). Opened in a browser, its address shows a [web page](web.md) for browsing tags and their trends.

## Start it

```sh
vajradb-server --dir data
```

| Option | Default | |
|---|---|---|
| `--dir` | `data` | Data directory (see [Data on disk](data-on-disk.md)); the server holds a lock on it while it runs, and refuses one another process holds |
| `--listen` | `127.0.0.1:8650` | Address and port to serve HTTP on |
| `--seal-every` | `600` | Seconds between seals: when readings move from the write-ahead log into compressed archive files ([Sealing](data-on-disk.md#sealing)) |
| `--format` | `vortex` | File format for new archive files: `vortex` or `parquet` |
| `--unit` | the directory's; `ms` for a new one | Unit of the timestamps, `s`, `ms`, `us` or `ns`, set once when the data directory is created (see [Time unit](#time-unit)) |
| `--tokens` | none | File of the API tokens it accepts (see [Authentication and TLS](#authentication-and-tls)); without it there is no authentication |
| `--tls-cert`, `--tls-key` | none | Certificate chain and private key (PEM files) to serve HTTPS with instead of HTTP, and Flight SQL over TLS |
| `--flight` | none (off) | Address and port to serve [SQL over Arrow Flight SQL](sql.md) on, `127.0.0.1:8651` say |
| `--threads` | one per CPU core | Worker threads answering requests (see [Threads](#threads)) |
| `--max-ahead` | `600` | Seconds a reading may be ahead of the server's clock; a batch with one further ahead is refused (see [Writing readings](#writing-readings)). `0` takes any time |
| `--index-cache` | `256` | Megabytes of memory kept for where recently queried tags' history is stored, so asking for them again reads less from disk. More helps a server whose dashboards read many tags; the history itself is never held in memory |
| `--license` | the data directory's `license` | License file to run under (see [License](license.md)); a data directory without one gets the free edition's, 10,000 tags |
| `--read-only` | off | Serve the data directory without changing it (see [Read-only](#read-only)) |

It prints `listening on ADDRESS` once it is ready. Ctrl-C or SIGTERM stops it: it finishes the requests in flight, seals, and exits. If it is killed or the machine loses power instead, it replays its write-ahead log on the next start, so no acknowledged reading is lost.

Without `--tokens` the API has no authentication, so the default address only accepts connections from the same machine. Before listening on any other address, set up [authentication and TLS](#authentication-and-tls); started on another address without `--tokens`, the server logs a `WARNING` at start.

### Read-only

```sh
vajradb-server --dir /srv/backups/20261220T101500Z --read-only
```

With `--read-only` the server answers every query (HTTP, SQL, MCP, subscriptions to stored readings) and changes nothing in the data directory: it writes no file and seals nothing, so it serves a backup where it lies, a restored copy for a drill or an audit, or a directory on read-only media. Writes, tag definitions, renames, deletions, retention, purges, backups and holds are refused with `403` and a message saying the server is read-only (MCP's tools answer the same error; SQL takes queries only anyway). `GET /server` gives `"read_only": true`. Several read-only servers can serve one directory at once, but not beside a server writing to it: whichever starts second refuses to. Readings in the directory's write-ahead log (one copied from a running server) are answered too.

A directory a crash left part way through tidying itself is refused: start the server on it once without `--read-only` (on a copy, if it must stay as it is), which finishes the work, then serve it read-only.

### Threads

The server answers requests on a pool of worker threads, one per CPU core by default, started whatever the load. Disk work and queries run on further threads, started as needed and ended after 10 seconds idle, so an idle server holds none of them. One server rarely needs `--threads`. Running many servers on one machine does: each would start a thread per core (25 on a 24-core machine, so 25,000 for 1,000 servers, nearly all idle). Give each `--threads 1` or `2`: a server's throughput depends little on its worker threads.

### As a systemd service

See [Install](install.md#as-systemd-services) for the unit file. `systemctl reload` sends SIGHUP, which [rereads the tokens and the certificate](#5-change-tokens-or-renew-the-certificate). Running as a Windows service is planned.

### In a container

Each release publishes an image of the server for x86_64 and aarch64, `ghcr.io/vajradb/vajradb` (tagged with the version, and `latest`). It runs as a non-root user (uid 65532) with its data directory in a volume at `/data`:

```sh
docker run -d --name vajradb -p 127.0.0.1:8650:8650 -v vajradb-data:/data ghcr.io/vajradb/vajradb
curl localhost:8650/tags
```

Inside the container the server listens on `0.0.0.0:8650`, every address, since a published port arrives from outside the container. Without `--tokens` that means anyone who can reach the published port can read and write everything, so the example publishes it on `127.0.0.1` only. To publish it on a network other machines share, give it [tokens and a certificate](#authentication-and-tls): options after the image name are added to the defaults (`--dir /data --listen 0.0.0.0:8650`).

```sh
docker run -d --name vajradb -p 8650:8650 -v vajradb-data:/data -v /etc/vajradb:/etc/vajradb:ro \
  ghcr.io/vajradb/vajradb --tokens /etc/vajradb/tokens \
  --tls-cert /etc/vajradb/cert.pem --tls-key /etc/vajradb/key.pem
```

The files must be readable by uid 65532. `docker stop` sends SIGTERM, so the server seals before it exits; give it time to (`docker stop -t 60`) if a seal takes long.

## Authentication and TLS

With `--tokens`, every request needs a bearer token, and each token has a role that says what it may do. With `--tls-cert` and `--tls-key`, the server speaks HTTPS only, so tokens and data are encrypted on the network. Use both whenever the server listens beyond `127.0.0.1`.

On a loopback address (`127.0.0.1`, the default, or `[::1]`), the server answers only requests addressed to `localhost`, `127.x.x.x` or `[::1]`, and refuses others with `403`. This keeps web pages open in a browser on the same machine from reaching it under another host name. A host name of your own that points at 127.0.0.1 is refused too: use `localhost` or the address.

| Role | May |
|---|---|
| `read` | Query: `GET /tags`, `/states`, `/browse`, `/server`, `/metrics`, `/snapshot`, `/recorded`, `/interpolated`, `/plot`, `/time-weighted`, `/stats`, `/time-in-state`, `/wide`, [`/events`](events.md), [`/subscribe`](#subscribing-to-new-readings), [SQL](sql.md) and [MCP](mcp.md) (`/mcp`) |
| `write` | What `read` may, and write readings (all tags, or [those starting with a prefix](#1-make-tokens)): `POST /readings` and MCP's `write_readings`; and [events](events.md#who-may-write-what): `POST /events`, MCP's `write_event` and `annotate`, and `DELETE /events/ID` and MCP's `delete_note` for a note the token wrote. For connectors and importers. Limited to a prefix, also [create tags](#creating-tags-only) under it: `POST /tags/create` and MCP's `create_tag` |
| `admin` | What `write` may, and change and delete tags (their metadata too) and state sets: `PUT /tags`, `DELETE /tags`, `POST /tags/rename`, `PUT /states`, `PUT /retention`, `DELETE /events/ID`, `POST /purge` and MCP's `define_tag`, `define_states`, `rename_tag`, `delete_tag` and `purge`; and [change a connector's files](#changing-a-connectors-files): `PUT /connectors/NAME/config` and MCP's `configure_connector` |

A request without a token, or with one the server does not know, gets `401 Unauthorized`; a known token whose role is too low gets `403 Forbidden`. Only the [web page](web.md)'s own files (`/` and `/ui/`) are served without a token: they hold no data, and the page asks for a token to read any.

### 1. Make tokens

`vajradb-cli token` makes a token (32 random bytes, in hex), writes it to a new file only its owner can read, and prints the line for the server's tokens file:

```sh
vajradb-cli token --role admin --name "ops team" ops.token >> /etc/vajradb/tokens
vajradb-cli token --role write --name "mqtt line 1" mqtt.token >> /etc/vajradb/tokens
vajradb-cli token --role read --name grafana grafana.token >> /etc/vajradb/tokens
```

Hand each token file to the client that uses it, and keep the tokens file with the server. The tokens file holds one token per line: the token's SHA-256 hash, its role and a name for people; blank lines and lines starting with `#` are skipped:

```text
# hash role name
3f0a...e91c admin ops team
b77d...04a2 write mqtt line 1
```

A `write` or `admin` token can be limited to the tags whose names start with a prefix, by adding `:PREFIX` to its role: it may then write readings and define and delete tags only for those. A `write` token limited to a prefix may also [create](#creating-tags-only) the tags under it that are not defined, never changing one that is: what a connector creating its tags needs, without the right to change or delete the rest. A batch with any other tag is refused whole with `403 Forbidden`, naming the tag, and nothing is written. The limit is on writes only: a limited token still reads every tag, as any token with its role does. To limit a token `vajradb-cli token` made, edit its line:

```text
b77d...04a2 write:plant/area1/ mqtt line 1
9c41...7f3b admin:derived/ analytics agent
```

The prefix is plain text, compared character for character with no wildcards, so end it with the separator (`plant/area1/`, not `plant/area1`, which also matches `plant/area10/...`); it cannot hold spaces. A `read` token cannot be limited, and `write:` with no prefix is an error. Lines without a limit keep access to every tag, as before.

A token limited this way can be let write [notes](events.md#notes) more widely, without the right to write those tags' readings or other events: add `notes:PREFIX` between its role and its name, once for each prefix. This one writes under `agents/forecast/`, and notes there and on any tag under `plant/` or `lab/`:

```text
1d64...9c38 write:agents/forecast/ notes:plant/ notes:lab/ forecast agent
```

The prefixes are compared as the first one is. `notes:` with no prefix, or on a token without a `:PREFIX` after its role, is an error: an unlimited `write` token writes notes on every tag already, and a `read` token writes none. A name cannot start with `notes:`.

It holds only hashes, so it does not reveal the tokens; still, keep it writable by root only, since whoever can change it can add a token. The server reads it at start: to add or revoke a token, change the file and [reload it](#5-change-tokens-or-renew-the-certificate). A file with an unreadable line, or with no tokens, stops the server at start with the line's number.

### 2. Get a certificate

Any certificate and key in PEM files work: from the plant's own CA, or from a public CA if the server has a public name. The certificate must name the host clients connect to (its DNS name or IP address). For a test, a self-signed one does:

```sh
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 365 \
  -subj /CN=historian -addext "subjectAltName=DNS:historian,IP:10.0.0.5" \
  -addext basicConstraints=critical,CA:FALSE \
  -keyout /etc/vajradb/key.pem -out /etc/vajradb/cert.pem
```

Clients then need that certificate (or the private CA's) as their CA file. `CA:FALSE` matters: without it, `openssl req -x509` makes a CA certificate, which `vajradb-cli` and the connectors refuse as a server's certificate (`CaUsedAsEndEntity`). Keep the key readable by the server's user only. After renewing one, [reload it](#5-change-tokens-or-renew-the-certificate).

### 3. Start the server

```sh
vajradb-server --dir /var/lib/vajradb --listen 0.0.0.0:8650 --tokens /etc/vajradb/tokens \
  --tls-cert /etc/vajradb/cert.pem --tls-key /etc/vajradb/key.pem
```

### 4. Use the tokens

Each client sends its token in an `Authorization: Bearer TOKEN` header, over `https://`:

```sh
curl --cacert /etc/vajradb/cert.pem -H "Authorization: Bearer $(cat grafana.token)" \
  'https://historian:8650/snapshot?tag=plant%2Farea1%2FTI-101'
```

Flight SQL clients send the token the same way; see [SQL](sql.md) for Python and JDBC, and [Grafana](grafana.md) for dashboards. The [command-line tool](cli.md) takes `--ca` and `--token-file` (or the `VAJRADB_TOKEN` variable), and the [MQTT connector](mqtt.md#tls-and-logins) `--server-ca` and `--token-file`. Tokens and passwords are never taken on a command line, where other users of the machine can see them.

### 5. Change tokens or renew the certificate

On SIGHUP (`kill -HUP <pid>`, or `systemctl reload vajradb`) the server rereads its tokens file and its certificate and key, for HTTP, MCP and Flight SQL alike, without a restart: the next request needs a token in the new file, and the next connection gets the new certificate. It logs `reloaded FILE: N tokens` and `reloaded TLS certificate FILE`.

- A tokens file that cannot be read, has a bad line or holds no tokens is refused, and the server keeps the tokens it had; a certificate or key that cannot be read, or that do not belong together, likewise leaves the old pair in use. Either logs a `WARNING` with the reason. The two are taken separately: a bad certificate does not hold back a change of tokens, nor the other way round. Check the log after revoking a token.
- A request in progress goes on with the token it was let in with. That includes an open [subscription](#subscribing-to-new-readings), which lasts until either side closes it: to end those of a revoked token at once, restart the server.
- Connections already open keep the certificate they started with.
- The options themselves are read at start only: a server started without `--tokens`, or without a certificate, needs a restart to get them. Without either, SIGHUP does nothing.

Windows has no SIGHUP: restart the server there.

### 6. See who was refused

With `--tokens`, the server logs each request it refuses for its token, over HTTP, [MCP](mcp.md) (a tool call its token may not make) and [Flight SQL](sql.md), so a client set up wrong, or someone probing the server, shows in its log:

```text
vajradb-server: refused 10.0.0.7:51234 GET /tags: no token
vajradb-server: refused 10.0.0.9:40112 GET /snapshot: unknown token
vajradb-server: refused 10.0.0.8:38820 PUT /tags: role too low, token "grafana": this needs the admin role; the token's role is read
vajradb-server: refused 10.0.0.5:49310 POST /readings: outside the token's prefix, token "mqtt line 1": the token may only write tags starting with "plant/area1/", and "plant/area2/TI-201" does not
```

Each line gives the client's address, the method and path, and the reason; a known token is named by its name in the tokens file. The token itself, its hash and the request's query are never logged. Behind a reverse proxy, the address is the proxy's.

At most 10 refusals a minute from one address, and 60 in all, are logged, so that a client retrying, or a flood, neither fills the log nor hides the others. The rest are counted, and a line a minute says how many there were (`4213 more requests refused in the last minute, not logged`). `/metrics` counts every one, logged or not: `vajradb_refused_requests_total`, by reason ([Monitoring](#monitoring)).

Other refusals are not logged: those for a [host name](#authentication-and-tls) on a loopback address, by a [read-only](#read-only) server or at the [license](license.md)'s limit.

## Tags

A tag must be in the catalog before readings for it are accepted. See [Tags and compression](tags.md) for choosing the codec, `dev`, `step` and `max_gap`.

```sh
curl -X PUT localhost:8650/tags -H 'Content-Type: application/json' \
  -d '{"tag": "plant/area1/TI-101", "codec": "swinging_door", "dev": 0.5, "step": 0.1, "max_gap": 60000}'
curl localhost:8650/tags
```

`codec` is one of `swinging_door`, `pla`, `deadband` or `lossless` (which needs no `dev` or `step`), or `state` (with `states`, the name of a state set) or `string` for [states and text](tags.md#states-and-text); `PUT /states` defines state sets and `GET /states` lists them. `max_gap`, the maximum time between stored points, is optional (default 0, none). Putting a tag that exists changes its settings; readings already received keep the old settings until the next seal.

### Metadata

A tag's `description`, `unit` (its engineering unit), `labels` (see [Names, paths and metadata](tags.md#names-paths-and-metadata)), `stale_after` (see [Tags that stop updating](tags.md#tags-that-stop-updating)) and `retention` (see [Keeping history for a set time](#keeping-history-for-a-set-time)) go in the same request, with the settings or alone. Without `codec`, the settings stay as they are (`dev`, `step` and `max_gap` are refused) and the tag must exist (`404` if not). Each metadata field left out stays as it is; one given replaces it, `""`, `{}` or a `stale_after` of 0 clearing it. So putting a tag's settings again keeps its metadata:

```sh
curl -X PUT localhost:8650/tags -H 'Content-Type: application/json' \
  -d '{"tag": "plant/area1/TI-101", "description": "Boiler 1 outlet temperature", "unit": "degC", "labels": {"area": "1", "kind": "boiler"}}'
```

`GET /tags` gives each tag's settings, and the metadata fields that are set.

### Many tags in one request

`PUT /tags` also takes a JSON array of such bodies, up to 10,000 of them in a body of at most 16 MiB (a larger body is refused with `413`). They are applied in order, so an entry sees the ones before it (a tag defined earlier in the array can take metadata alone after), and all in one transaction: every entry is checked first, the token's tag prefix too, and if one is refused nothing is changed, and the answer, with that entry's status (`400`, `403` or `404`), names it by its index from 0 and its tag:

```sh
curl -X PUT localhost:8650/tags -H 'Content-Type: application/json' \
  -d '[{"tag": "plant/area1/TI-101", "codec": "lossless"}, {"tag": "plant/area1/TI-102", "codec": "pla", "dev": -1}]'
# entry 1 ("plant/area1/TI-102"): dev must be finite and at least 0, not -1
```

A single object is answered as before. MCP's `define_tag` defines one tag at a time.

### Trying a change first

`PUT /tags?dry_run=true` checks the body exactly as `PUT /tags` does (the token's tag prefix, the codec, the bound, the metadata, every entry of an array, refused with the same status and message) but changes nothing, and answers `200` with what it would do: an array with an entry per entry of the body, in order, each with the `tag`, `change` (`new`, `changed` or `unchanged`) and `fields`, each field that would change with its `old` and `new` value as `GET /tags` gives them (`null` when unset, and every `old` of a new tag):

```sh
curl -X PUT 'localhost:8650/tags?dry_run=true' -H 'Content-Type: application/json' \
  -d '[{"tag": "plant/area1/TI-101", "codec": "swinging_door", "dev": 0.2, "step": 0.1, "max_gap": 60000}, {"tag": "plant/area1/TI-102", "codec": "lossless"}]'
```

```json
[{"tag": "plant/area1/TI-101", "change": "changed", "fields": {"dev": {"old": 0.5, "new": 0.2}}},
 {"tag": "plant/area1/TI-102", "change": "new", "fields": {"codec": {"old": null, "new": "lossless"}, "dev": {"old": null, "new": 0.0}, "max_gap": {"old": null, "new": 0}, "step": {"old": null, "new": 0.0}}}]
```

An entry sees the ones before it, as when applied. Nothing is held between the dry run and the change: another change made in between is what the real request applies to. MCP's `define_tag` takes `dry_run` too, and [`vajradb-cli settings` and `metadata`](cli.md#settings) `--dry-run`.

### Creating tags only

`POST /tags/create` takes the same body as `PUT /tags` (one object, or an array of up to 10,000) and defines only the tags that are not yet defined: a tag already in the catalog, or earlier in the array, is left exactly as it is, whatever the entry says. Every entry needs a `codec` (`400` without one). It answers `200` with an entry per entry of the body, in order, saying whether it created the tag:

```sh
curl -X POST localhost:8650/tags/create -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $(cat mqtt.token)" \
  -d '[{"tag": "plant/area1/TI-101", "codec": "lossless"}, {"tag": "plant/area1/TI-102", "codec": "pla", "dev": 0.2}]'
```

```json
[{"tag": "plant/area1/TI-101", "created": false}, {"tag": "plant/area1/TI-102", "created": true}]
```

It needs an `admin` token, or a `write` token [limited to a prefix](#1-make-tokens), and every entry's tag under the token's prefix, existing or not; otherwise the whole request is refused with `403`, naming the entry, and nothing is created. A `write` token that covers every tag cannot create tags: creating any tag at all is an administrator's right. Entries are checked and applied as `PUT /tags` applies them, all or none. The [connectors](mqtt.md#creating-tags) create their tags this way.

### Finding tags

`GET /tags?search=TEXT` finds the tags with every word of `TEXT` somewhere in their name, description, unit or labels (keys or values), ignoring case; `path` keeps only the tags under a path. The words may be in any order, each in a different one of these, and each may be a part of a longer word: `reactor outlet temperature` finds a tag described as "Reactor R-1 outlet temperature", and `flow pump3` finds `plant/area1/pump3/flow`. Only spaces separate words, so `area1/pump3` and `TI-101` are one word each, found as they are written. An empty `TEXT` finds every tag. It answers as MCP's `find_tags` does: an object with the `tags` found, as `GET /tags` gives them, by name, and `truncated`, true if more than `limit` matched (default 100, at most 10000; narrow the text or the path). Any of `search`, `path` or `limit` makes this answer; `GET /tags` with none of them lists every tag, as above.

```sh
curl 'localhost:8650/tags?search=pump&path=plant%2Farea1'   # several words: search=pump+flow
# {"tags":[{"tag":"plant/area1/pump3/flow",...},{"tag":"plant/area1/pump3/speed",...}],"truncated":false}
```

### Finding stale tags

`GET /tags?stale=true` lists the tags that stopped updating: those whose current value is older than their `stale_after`, or that never had one (see [Tags that stop updating](tags.md#tags-that-stop-updating)). Each comes with `last`, the time of its current value, null if it has none. With `stale_after=AGE` (in the directory's unit), every tag not updated within `AGE` is listed instead, whether it has a `stale_after` or not. It combines with `search`, `path` and `limit`, and answers as [Finding tags](#finding-tags) does:

```sh
curl 'localhost:8650/tags?stale=true&path=plant%2Farea1'
# {"tags":[{"tag":"plant/area1/FT-102",...,"stale_after":60000,"last":1767225600000}],"truncated":false}
curl 'localhost:8650/tags?stale=true&stale_after=3600000'   # not updated for an hour
```

The clock is the server's. Only the current values the server holds in memory are looked at, no archive file is read: a request costs one in-memory lookup per tag in the catalog; writes wait for that pass, and the request waits for a seal in progress. `stale_after` below 0 is refused (`400`); without `stale=true` it is ignored, and the answer is the one without it.

### Browsing

`GET /browse?path=plant/area1` lists what is directly beneath a path (tag names are paths separated by `/`): the `paths` one level down, each with the number of `tags` anywhere under it, then the `tags` directly in it, as `GET /tags` gives them. Without `path`, the root. `limit` caps the paths and tags together (paths first), and `truncated` is true if it left some out:

```sh
curl 'localhost:8650/browse?path=plant%2Farea1'
# {"paths":[{"path":"plant/area1/pump3","tags":2}],"tags":[{"tag":"plant/area1/state",...}],"truncated":false}
```

### Deleting a tag

```sh
curl -X DELETE 'localhost:8650/tags?tag=plant%2Farea1%2FTI-101'
```

answers `204 No Content` once the deletion is on disk, or `404` if there is no such tag. The tag leaves the catalog, and at once every query, `/snapshot`, the [SQL](sql.md) tables and MCP stop answering for it; readings for it are refused, as for any unknown tag, so stop the connectors feeding it first. Its readings not yet sealed and its current value are dropped (the server seals every tag to do this). Its history stays in the archive files, unreachable: nothing is rewritten, so deleting frees no disk space until the history is [purged](#purging-deleted-tags), and the server offers no undelete. Putting the tag again starts it empty: queries answer only the readings written after, whatever their times. A deletion survives a restart or a crash right after it; a crash part way leaves the tag either as it was or deleted, so if a delete fails, send it again. A stopped data directory is deleted from with [`vajradb-cli delete --dir`](cli.md#delete), the same way. See also [Data on disk](data-on-disk.md#deleted-tags).

### Renaming a tag

```sh
curl -X POST 'localhost:8650/tags/rename?tag=plant%2Farea1%2FTI-101&to=plant%2Farea2%2FTI-101'
```

answers `204 No Content` once the rename is on disk: the tag's history, current value, settings and metadata are under the new name at once, in every query, `/snapshot`, the [SQL](sql.md) tables and MCP, and the old name is gone, as for a tag never defined: readings for it are refused, so point the connectors feeding it at the new name. It answers `404` if there is no such tag, `409` if the new name is already a tag, and `400` for a name that is not valid; nothing changes then. Renaming is quick whatever the tag's history, as no reading is moved or rewritten. A rename survives a restart or a crash right after it. A stopped data directory's tags are renamed with [`vajradb-cli rename --dir`](cli.md#rename). A [token limited to tags](#1-make-tokens) may rename only from and to names under its prefix.

### Purging deleted tags

```sh
curl -X POST localhost:8650/purge
# {"tags":["plant/area1/TI-101"],"files":12,"bytes":48213990,"events":3}
```

removes deleted tags' history, and deleted [events](events.md), from disk for good, to get the space back or to show the data is gone, while the server runs (role `admin`; a token [limited to tags](#1-make-tokens) is refused with `403`, since a purge applies every tag's deletions). It answers once it is done: `tags`, the deleted tags whose history is gone; `files`, the archive files removed; `bytes`, the bytes freed (those files less the ones written in their place); `events`, the deleted events removed, if there were any. With nothing deleted it changes nothing and answers `{"tags":[],"files":0,"bytes":0}`. No query answer changes, since deleted tags are already gone from every answer.

It works in bounded steps, rewriting up to 256 MiB of archive files at a time, so it needs about that much free disk. Writes and queries go on while it runs, waiting only briefly between steps. A tag deleted while a purge runs is purged too. If the server stops or crashes part way, the next start finishes or undoes the step it was in, every other tag answering as before; send the purge again to finish it. A stopped data directory is purged with [`vajradb-cli purge --dir`](cli.md#purge), the same way.

### Backing up

```sh
curl -X POST localhost:8650/backup -H 'Content-Type: application/json' \
  -d '{"target": "/srv/backups", "with": ["/etc/vajradb/tokens"]}'
# {"name":"20261220T101500Z","path":"/srv/backups/20261220T101500Z","files":186,"bytes":4183920412,"copied":0,"reused":0}
```

writes a backup of the data directory into a new folder of `target`, with the files and folders in `with` (role `admin`; a token [limited to tags](#1-make-tokens) is refused with `403`, since a backup holds every tag). Both are absolute paths on the server's machine, written and read as the server's user. It answers once the backup is on disk: its `name` and `path`, its `files` and `bytes`, of those the bytes `copied` rather than hard-linked, and the files `reused` from earlier backups in the target. Writes and queries go on while it runs. A second backup while one runs is refused with `409`. [`vajradb-cli backup`](cli.md#backup) does the same from the command line. What a backup holds and how to keep and restore one: [Backup and restore](backup.md).

### Holding the directory for a snapshot

```sh
curl -X POST localhost:8650/backup/hold -H 'Content-Type: application/json' -d '{"timeout": 300}'
# {"until":1766225700000}
curl -X POST localhost:8650/backup/release
# {"released":true}
```

`POST /backup/hold` seals, then holds the data directory's files still for a snapshot taken by another tool, answering once they are held (after any tidying already running has finished) with when the hold ends on its own: after `timeout` seconds (600 if left out, the body is optional), unless `POST /backup/release` ends it first. Meanwhile the server's tidying, purges, deletions and seals wait and writes go only to the write-ahead log; writes and queries are answered. `release` answers `{"released":false}` if no hold was on (its timeout may have ended it). Both need the role `admin` (a token [limited to tags](#1-make-tokens) is refused with `403`); a second hold while one is on answers `409`. `GET /server` gives `held_until` while one is on. See [Backup and restore](backup.md#backing-up-with-a-snapshot).

### Keeping history for a set time

```sh
curl -X PUT localhost:8650/retention -H 'Content-Type: application/json' \
  -d '{"retention": 31536000000}'
curl -X PUT localhost:8650/tags -H 'Content-Type: application/json' \
  -d '{"tag": "plant/area1/TI-101", "retention": 0}'
```

sets how long history is kept: `PUT /retention` for every tag of the data directory, `retention` in `PUT /tags` for one tag, overriding the directory's (both role `admin`; a token [limited to tags](#1-make-tokens) is refused `PUT /retention` with `403`). A period is a whole number in the directory's [time unit](#time-unit) (365 days in milliseconds above); 0 keeps everything, the default. A tag's `retention` of 0 keeps its history whatever the directory's period; `null` gives it the directory's period back; left out, it stays as it is. `GET /tags` shows a tag's `retention` when it has its own, and [`GET /server`](#how-the-server-runs) the directory's.

A reading has expired once it is older than the period by the server's clock. From that moment, every query treats it as never recorded: `/recorded`, `/interpolated`, `/plot`, `/time-weighted`, `/stats`, `/wide`, `/snapshot`, [SQL](sql.md), MCP, [subscriptions](#subscribing-to-new-readings) catching up and exports do not answer it, and nothing is interpolated across the cut-off (before the first reading kept, a tag has no value, as before its first reading ever). A tag whose current value has expired has none: `/snapshot` answers `404` and it counts as [stale](#finding-stale-tags). A reading written with a time already expired is accepted and never answered.

The server removes expired readings from disk on its own, in the background, while writes and queries go on; how soon the disk shrinks is not promised, and no answer changes when it happens. [`vajradb-cli retention --dir`](cli.md#retention) does it at once to a stopped data directory. Tools reading the archive files directly may see expired readings until they are removed. Treat expired readings as gone: lengthening or removing a period later may bring back some of those not yet removed, and not the others.

Events have a period of their own, `event_retention`, which `PUT /retention` takes too: see [Keeping events for a set time](events.md#keeping-events-for-a-set-time). A period left out of the request stays as it is.

## Time unit

Every timestamp in a data directory is a whole number in one unit since the Unix epoch (1970-01-01 UTC): seconds (`s`), milliseconds (`ms`), microseconds (`us`) or nanoseconds (`ns`). It is chosen when the directory is created, with `--unit` (milliseconds if not given), kept in the directory, and cannot change: starting the server on an existing directory with another `--unit` is an error naming both units. A directory created by a version from before units were recorded is in milliseconds.

`GET /tags` gives the unit in its `vajradb-time-unit` header:

```sh
curl -si localhost:8650/tags | grep -i vajradb-time-unit
# vajradb-time-unit: ms
```

The [MQTT](mqtt.md) and [OPC UA](opcua.md) connectors read it and send their times in it. Choose the unit for the finest times you need to tell apart: the connectors' times are milliseconds, so a server in seconds keeps one reading per tag per second (the last), and one in `us` or `ns` gets whole milliseconds from them. Nanoseconds reach only the years 1677 to 2262.

## Writing readings

`POST /readings` takes a batch of readings, of one tag or many:

```sh
curl -X POST localhost:8650/readings -H 'Content-Type: application/json' -d '[
  {"tag": "plant/area1/TI-101", "t": 1000, "v": 21.37},
  {"tag": "plant/area1/TI-101", "t": 1001, "v": 21.40, "q": 1073741824}
]'
```

- `t` is a whole number in the server's [time unit](#time-unit), milliseconds since the Unix epoch unless the directory was created with another.
- `q` is the [quality code](quality.md), 0 (Good) if left out.
- `v` is a number, or for a [state tag](tags.md#states-and-text) a state's name (or its code) and for a string tag a string: `{"tag": "plant/area1/pump3/state", "t": 1000, "v": "Running"}`. A string for a numeric tag, a number for a string tag, or a name or code not in a state tag's set is rejected. A Bad reading of a state or string tag holds no value, so its `v` is not checked.
- The answer, `204 No Content`, comes once the batch is on disk.
- Readings may come in any order. One not later than its tag's last reading is **late**: it is stored exactly (not compressed) and merged in when the tag is read, older than sealed readings or not. A late reading at a time that already has one replaces it; of two at one time, the last written wins.
- If any reading in a batch is rejected (unknown tag, a value that is not a number), the whole batch is rejected with `400` and a message, and nothing is stored.
- A reading more than `--max-ahead` (10 minutes by default) ahead of the server's clock is rejected the same way, the message naming it: from a device or connector whose clock is wrong, it would become the tag's current value, make every real reading after it late, and keep the tag from counting as stale. A connector splits the rejected batch to store its other readings, and logs, counts and drops the readings rejected alone. To store future times on purpose (forecasts, say), start the server with `--max-ahead 0`.
- JSON cannot express NaN or infinity, so such values cannot be sent over this API.

## Queries

Every query takes the tag as `tag`, URL-encoded (`/` is `%2F`), and a time range `start` to `end`, both included. Points come back as `{"t": ..., "v": ..., "q": ...}`, `t` a whole number in the [time unit](#time-unit). A [state or string tag](tags.md#states-and-text)'s `v` is its state's name or its text, null where Bad, in every answer (`/wide` and `/subscribe` too); `/time-weighted` and `/stats` refuse such tags with `400`, and [`/time-in-state`](#time-in-state) answers how long each state held.

`start` and `end` are each a whole number in the time unit or an RFC 3339 timestamp with `Z` or an offset (`2026-01-01T00:00:00Z`, `2026-01-01T01:00:00+01:00`; URL-encode `+` as `%2B`), converted exactly. A timestamp finer than the unit is rounded inwards (`start` up, `end` down), as in [SQL](sql.md) and [MCP](mcp.md): stored times are whole units, so the range holds exactly the points it would at the finer time, and a dashboard's millisecond times work in a directory in seconds. A time that is neither, or beyond the unit's range, is refused with `400` naming the parameter.

| Query | Parameters | Answer |
|---|---|---|
| `GET /snapshot` | `tag` | The tag's current value |
| `GET /recorded` | `tag`, `start`, `end`, optional `limit` | The stored points in the range; with `limit`, a page (below) |
| `GET /interpolated` | `tag`, `start`, `end`, `interval` | The value at `start`, `start + interval`, ... up to `end` |
| `GET /plot` | `tag`, `start`, `end`, `intervals` or `interval` | The range cut into `intervals` parts (one per pixel, say), or into parts at most `interval` wide; per part, the first and last point and the points with the smallest and largest value |
| `GET /time-weighted` | `tag`, `start`, `end` | `average`, `integral` (value × time unit) and `duration`: the time covered |
| `GET /wide` | `tag` (repeated), `start`, `end`, `interval`, optional `format` | Several tags on one grid: a row per time, each tag's value and quality ([below](#wide-tables)) |
| `GET /stats` | `tag`, `start`, `end`, optional `interval` | Statistics of the range, or of each interval `interval` wide: averages, minimum and maximum with their times, count, range, standard deviation and the percentage Good ([below](#statistics-per-interval)) |
| `GET /time-in-state` | `tag`, `start`, `end`, optional `interval` | For a state or string tag, the time in each state and the entries into it, over the range or per interval ([below](#time-in-state)) |

```sh
curl 'localhost:8650/interpolated?tag=plant%2Farea1%2FTI-101&start=1000&end=2000&interval=60'
```

```sh
curl 'localhost:8650/recorded?tag=plant%2Farea1%2FTI-101&start=2026-01-01T00:00:00Z&end=2026-01-01T01:00:00Z'
```

**Several tags in one query.** `/recorded`, `/interpolated`, `/plot`, `/time-weighted`, `/stats` and `/time-in-state` take up to 100 tags, `tag` repeated (`tag=a&tag=b`). With one tag the answer is as above; with several it is an object of those answers by tag, each exactly what the tag alone would answer:

```sh
curl 'localhost:8650/plot?tag=plant%2Farea1%2FTI-101&tag=plant%2Farea1%2FTI-102&start=1000&end=2000&intervals=100'
# {"plant/area1/TI-101": [{"t": 1000, "v": 21.37, "q": 0}, ...], "plant/area1/TI-102": [...]}
```

A tag given twice is refused with `400`, and a tag not in the catalog with `404`, for the whole query. The bounds below count all the tags together: `/interpolated`'s and `/wide`'s values and `/plot`'s, `/stats`' and `/time-in-state`'s intervals are summed over the tags, and `/recorded`'s `limit` times the number of tags is at most 1,000,000.

How values are read:

- **Between stored points** a value is interpolated linearly, or held from the earlier point for a `deadband` tag. Every value read this way is within the tag's `dev` of the reading at that time, except in the newest stretch, from the last point the codec has fixed to the current value, which is still open until the next seal.
- **Quality.** A value read between two points has the worse of their qualities (for a held value, the earlier point's). Where that is Bad, `v` is `null` and the time counts in no average. Outside the stored points both `v` and `q` are `null`.
- **Recorded and plot** return points as stored: for a Bad stretch of a tag that is not lossless, that is the stretch's first point with value 0.
- **Bad values as null.** `/recorded`, `/plot` and `/snapshot` give a Bad stored point's `v` as `null`, as SQL and MCP do, so a chart breaks its line there instead of drawing it to 0; `t` and `q` are unchanged. `bad=stored` gives the value as stored instead (as releases before 0.8 did by default; `vajradb-cli export` asks for it, so an import reads back what was exported), and `bad=null`, the default, may still be given. Any other value is refused with `400`.
- **Late readings** read back exactly. For a tag that is not lossless, each also brings two points one time unit either side, holding the values read there before it arrived, so that no other reading moves.
- **Snapshot** is the last reading received. After a restart, for a tag whose readings have all been sealed, it is the last point as stored: within `dev` of the reading.
- A query returns at most 1,000,000 values.
- **Plot by count or by width.** `/plot` takes either `intervals`, a count, or `interval`, a width in the time unit (Grafana's `${__interval_ms}` in a millisecond directory): the range is then cut into the fewest equal parts no wider than `interval`. Either way it makes 1 to 250,000 parts (so at most 1,000,000 points); both, neither, or a width that would make more parts is refused with `400`.
- **Recorded in pages.** With `limit` (1 to 1,000,000), `/recorded` answers `{"points": [...], "next": t}`: the first `limit` points of the range, and `next`, the time of the first point left out, from which to ask for the next page (same `end`), or `null` when the range is done. Without `limit` the answer is the plain list of points. With several tags, each tag gets its own page of up to `limit` points and its own `next`: continue each tag whose `next` is not `null` from that time, alone or with the tags that share it. A query reads only the stored files its range needs, and a page only as far as it needs.

```sh
curl 'localhost:8650/recorded?tag=plant%2Farea1%2FTI-101&start=0&end=9223372036854775807&limit=100000'
```

### Statistics per interval

`/stats` answers what an operator report needs, such as each hour's average, minimum and maximum over a week, in one query. Without `interval` it answers one row for the whole range; with it, the range is cut into intervals `interval` wide (a whole number in the time unit) from `start`, the last ending at `end` and narrower if the range does not divide evenly. An interval holds the stored points from its start up to, not including, its end; the last also holds the point at `end`. The intervals, all tags together, are at most 250,000; `start` after `end` is refused with `400`.

```sh
curl 'localhost:8650/stats?tag=plant%2Farea1%2FTI-101&start=2026-01-01T00:00:00Z&end=2026-01-08T00:00:00Z&interval=3600000'
# [{"t": 1767225600000, "t_end": 1767229200000, "count": 412, "event_average": 21.4, "time_average": 21.38,
#   "min": 20.9, "min_t": 1767226012000, "max": 22.1, "max_t": 1767228801000, "range": 1.2,
#   "std_dev": 0.31, "percent_good": 100.0}, ...]
```

Each row is one interval, `t` to `t_end`, and two kinds of statistic, which differ for a compressed tag:

- **Event-weighted, over the stored points** in the interval that are not Bad, each counted once whatever time it stands for. For a tag that is not lossless these are the points the codec kept, not every reading received, so they describe the stored series; each is within `dev` of its reading. `count` is how many there are; `event_average` their mean; `min` and `max` the smallest and largest value, with `min_t` the time of the first point holding the minimum and `max_t` of the last holding the maximum (as `/plot` picks them); `range` is `max - min`; `std_dev` the population standard deviation of their values (the root of the mean squared difference from `event_average`).
- **Time-weighted, over the line read between stored points** (interpolated, or held for a `deadband` tag, as `/interpolated` reads it), from `t` to `t_end`. `time_average` is `/time-weighted`'s average over the interval: Bad stretches and time outside the stored points are left out. `percent_good` is the share of the interval, in percent, where the line's quality is Good: neither Uncertain nor Bad, and within the stored points.

A statistic with nothing to cover is `null`: everything but `count` and `percent_good` in an interval without a stored point that is not Bad (`time_average` is `null` only if no time is covered), and `percent_good` in an interval of no width (`start` = `end`). The minimum and maximum are of stored points, so in an interval between two points the line's value at the interval's edges is not among them.

### Time in state

`/time-in-state` answers what a plant asks of a [state or string tag](tags.md#states-and-text): how long a pump was `Running` in each shift, how often it tripped, how long each recipe ran. It takes the range and `interval` as [`/stats`](#statistics-per-interval) does (one interval for the whole range without it, the same bounds), and answers a row per state held or entered in each interval, in the order of the state set's codes (a string tag's strings in the order first written), then one for Bad if there was any:

```sh
curl 'localhost:8650/time-in-state?tag=plant%2Farea1%2Fpump3%2Fstate&start=2026-01-01T06:00:00Z&end=2026-01-01T22:00:00Z&interval=28800000'
# [{"t": 1767247200000, "t_end": 1767276000000, "value": "Stopped", "bad": false, "time": 1260000, "entries": 2},
#  {"t": 1767247200000, "t_end": 1767276000000, "value": "Running", "bad": false, "time": 27360000, "entries": 2},
#  {"t": 1767247200000, "t_end": 1767276000000, "value": "Tripped", "bad": false, "time": 180000, "entries": 1},
#  {"t": 1767276000000, "t_end": 1767304800000, "value": "Running", "bad": false, "time": 28800000, "entries": 0}]
```

- **`time`** is how long the state held within `t` to `t_end`, in the time unit. A state holds from its reading until the next stored reading, whatever that is, and the tag's last reading holds until now: a pump running since 08:00 has run all of an 08:00 to 16:00 shift, though nothing was recorded after 08:00. Time before the tag's first reading, or after now, is in no state, so an interval's times add up to its width only where readings cover it.
- **`entries`** counts the readings in the interval (from its start up to, not including, its end; the last also holds `end`) that change to the state: from another state, from Bad, or as the tag's first reading. A reading that repeats the state it follows enters nothing, and a state already held at the interval's start is not entered in it (`entries` 0, as in the second shift above).
- **Bad** readings hold no state. Their time, and the readings that turn Bad, are counted apart, in a row with `bad` true and `value` null, so the states' times are only the time known. Uncertain readings count in their state.
- An interval in which nothing was held or entered has no rows. A numeric tag is refused with `400`.

### Wide tables

Analysis and machine learning start from a table with one row per time and a column per tag. `/wide` gives it in one query: the tags (`tag` repeated, up to 100) at `start`, `start + interval`, ... up to `end`, each read exactly as `/interpolated` reads it (interpolated, or held for a `deadband` tag), at most 1,000,000 values (rows times tags). Each row has `t`, then per tag its value under the tag's name and its quality under the name with `.q`: the value is `null` where the quality is Bad, and both are `null` outside the tag's stored points.

```sh
curl 'localhost:8650/wide?tag=plant%2Farea1%2FTI-101&tag=plant%2Farea1%2FFQ-200&start=0&end=120000&interval=60000'
# [{"t": 0, "plant/area1/TI-101": 21.4, "plant/area1/TI-101.q": 0, "plant/area1/FQ-200": null, "plant/area1/FQ-200.q": null}, ...]
```

With `format=csv` the answer is CSV (`text/csv`): a header `t,<tag>,<tag>.q,...` (a name holding a comma or quote quoted), then a line per time, a `null` left empty. Two columns may not share a name, so a tag named `t`, or `a` and `a.q` in one query, is refused with `400`. [`vajradb-cli export --wide`](cli.md#wide-tables) writes the same table to a CSV or Parquet file of any length.

The same queries, and ordinary SQL on top of them, are available over [Arrow Flight SQL](sql.md), and to AI agents over [MCP](mcp.md). [Grafana](grafana.md) charts them over either.

## Subscribing to new readings

`GET /subscribe` (role `read`) keeps the connection open and sends each new reading of the tags asked for as it is written, as [server-sent events](https://html.spec.whatwg.org/multipage/server-sent-events.html): plain HTTP that passes through proxies, read by a browser's `EventSource` or any HTTP client. A dashboard, a model scoring each new value or another system copying a tag no longer has to poll.

| Parameter | |
|---|---|
| `tag` | A tag to follow; repeat it for several. A tag not in the catalog is refused with `404` |
| `path` | Follow every tag whose name starts with it (`plant/area1/`), those defined later too |
| `after` | Optional cursor: a time (a whole number in the [time unit](#time-unit) or RFC 3339). The stored points after it come first |

At least one `tag` or a `path` is needed. Each event is one reading, its data a JSON object:

```sh
curl -N -H "Authorization: Bearer $(cat dashboard.token)" \
  'localhost:8650/subscribe?path=plant%2Farea1%2F&after=1767225600000'
```

```text
event: recorded
data: {"tag":"plant/area1/TI-101","t":1767225601000,"v":21.37,"q":0}

event: reading
data: {"tag":"plant/area1/TI-101","t":1767225660000,"v":21.40,"q":0}

event: reading
data: {"tag":"plant/area1/TI-101","t":1767225630000,"v":21.38,"q":0,"late":true}
```

- **`reading`**: a reading as written, sent only once it is on disk (after the write is acknowledged), in the order written. A [late](#writing-readings) one has `"late": true`. A value that is not a number is `null`.
- **`recorded`**: with `after`, first each tag's stored points after the cursor, as `/recorded` gives them (thinned by the tag's codec once sealed, late readings merged in), tag by tag; then the live `reading`s, none of them twice. To pick up where a lost connection left off, subscribe again with `after` set to the last time received (the smallest, over several tags: points of a tag at or before its own last time come again, so drop those). A late reading at or before the cursor that was written while away is not sent again; `/recorded` has it. A cursor covers at most 100 tags (`400` beyond), and at most 100,000 points per tag: beyond that the subscription is dropped (below), and the points are read with `/recorded` in pages first.
- **`dropped`**: the subscription ends, its data a message saying why: the client fell 65,536 readings behind (a slow client never holds up writes), or its catch-up was too long. Subscribe again from a cursor.

A comment line is sent every 15 seconds while there are no readings, so proxies keep the connection open. When the server stops, subscriptions end; a browser's `EventSource` reconnects by itself, without a cursor.

An AI agent, whose tools must each return, waits for readings with MCP's [`wait_for_readings`](mcp.md#waiting-for-readings).

## How the server runs

`GET /server` (role `read`) says how the server runs, for a person or an agent explaining the setup, or why recent readings are not in archive files yet:

```sh
curl localhost:8650/server
```

```json
{"version": "0.10.3", "unit": "ms", "seal_every": 600, "format": "vortex",
 "max_ahead": 600, "flight": "127.0.0.1:8651", "tls": false, "tokens": false,
 "read_only": false, "bytes": 18734120, "data_files": 42, "late_files": 3, "summary_files": 45,
 "last_seal": 1765190400000, "retention": 0, "event_retention": 0, "event_hot": 2592000000,
 "last_backup": {"time": 1765190100000, "ok": true, "bytes": 4183920412},
 "held_until": null, "role": "admin", "prefix": null, "note_prefixes": [], "token_name": null,
 "license": {"id": "free", "licensee": "Anyone", "edition": "free", "tags": 10000,
   "in_use": 1234, "features": [], "issued": "2026-12-23", "expires": null,
   "updates": null, "server": null, "released": "2026-12-23", "covered": true,
   "state": "ok", "problem": null}}
```

| Field | |
|---|---|
| `version` | The server's version |
| `unit` | The data directory's [time unit](#time-unit) |
| `seal_every` | `--seal-every`: seconds between seals. Readings are answered from the write-ahead log until a seal puts them in archive files |
| `last_seal` | When the last seal since the server started ended, in the time unit since the Unix epoch; `null` before the first |
| `format` | `--format`: the file format of new archive files |
| `max_ahead` | `--max-ahead`: seconds a reading may be ahead of the server's clock before its batch is refused; `0` with the check off |
| `flight` | The address [Flight SQL](sql.md) listens on, `null` when it is off |
| `tls`, `tokens` | Whether the server speaks HTTPS, and whether every request needs a token |
| `bytes` | The data directory's size, every file in it counted |
| `last_backup` | The last [backup](#backing-up) since the server started: when it ended (in the time unit since the Unix epoch), whether it succeeded, and its bytes (0 if it failed); `null` before the first |
| `held_until` | While the directory is [held for a snapshot](#holding-the-directory-for-a-snapshot), when the hold ends unless released, in the time unit since the Unix epoch; else `null` |
| `read_only` | Whether the server was started [`--read-only`](#read-only) |
| `retention` | The data directory's [retention period](#keeping-history-for-a-set-time), in its time unit; `0` keeps everything |
| `event_retention`, `event_hot` | How long [events](events.md#keeping-events-for-a-set-time) are kept after they end (`0`: forever), and how long before they move to compact files, in the time unit |
| `role`, `prefix` | The asking token's [role](#1-make-tokens), and the prefix it may write under (`null` for every tag); `admin` and `null` without `--tokens`. The [web page](web.md) offers entering readings by them |
| `note_prefixes` | The further prefixes under which the token may write [notes](events.md#who-may-write-what) only; empty for none |
| `token_name` | The asking token's name, the `author` of the events it writes; `null` for a token without one, and without `--tokens` |
| `license` | The [license](license.md) the server runs under: the tags it allows and how many are in use, its features, expiry, the releases it covers and whether this is one, and its `state` |
| `data_files`, `late_files`, `summary_files` | Archive files: one data file per seal, a late file per seal that had [late readings](#writing-readings) until a compaction folds them in, and a summary file beside each (see [Data on disk](data-on-disk.md)) |

It never gives a path or a secret: not the data directory, nor the tokens file, certificate or key. The options change only on the command line, with a restart. Agents get the same answer from MCP's `server` tool.

## Connectors

Each connector ([MQTT](mqtt.md), [OPC UA](opcua.md), [Modbus](modbus.md)) reports its configuration to the server at start and after each reload (SIGHUP): its files as they are on its disk and what it connects to, so a person or an agent looking into a missing or wrong tag sees how the connector is set up without logging in to its machine. A file that does not parse is not reported, as the connector does not run it: the server keeps the last one that did.

`GET /connectors` (role `read`) lists the connectors that reported, by name:

```sh
curl localhost:8650/connectors
```

```json
[{"name": "vajradb-mqtt@gw1", "kind": "mqtt", "reported": 1767225600000, "files": ["map"],
  "connection": {"broker": "broker:1883", "client_id": "vajradb-mqtt", "topics": "plant/#"}}]
```

`GET /connectors/NAME/config` (role `read`) gives one connector's files' text by role, exactly as on its disk; `404` for a name that never reported:

```sh
curl localhost:8650/connectors/vajradb-mqtt@gw1/config
```

```json
{"name": "vajradb-mqtt@gw1", "kind": "mqtt", "reported": 1767225600000,
 "files": {"map": "include\ttopic=plant/+/temp\ttag=site/{2}/temp\n"},
 "connection": {"broker": "broker:1883", "client_id": "vajradb-mqtt", "topics": "plant/#"}}
```

| Field | |
|---|---|
| `name` | The connector's `--name`, as in its health tags (`_vajradb/connector/NAME/`) |
| `kind` | `mqtt`, `opcua` or `modbus` |
| `reported` | When the server took the report, in the [time unit](#time-unit) since the Unix epoch |
| `files` | Each file by its role: `map` (the MQTT topic map or the Modbus register map), `nodes` (the OPC UA node list), `discover` (OPC UA discovery rules), `create` (tag creation rules) |
| `connection` | What it connects to: `broker`, `client_id` and `topics` (one per line) for MQTT, `endpoint` for OPC UA; nothing for Modbus, whose links are in its map |

Secrets are never reported: no token, password, key or certificate, only the files named above. A connector reports with its own token, which must be one that may write its health tags under `_vajradb/connector/NAME/`: a `write` or `admin` token for every tag, or one [limited to a prefix](#1-make-tokens) that covers them; with another the server refuses the report (`403`), and the connector logs that and goes on collecting. Reports are kept in the data directory, across restarts, and in [backups](#backing-up); a read-only server refuses them. Agents get the same answers from MCP's `connectors` tool.

### Changing a connector's files

`PUT /connectors/NAME/config` (role `admin`; a token [limited to tags](#1-make-tokens) is refused with `403`, since a connector's files decide what it collects for any tag) changes a connector's files without anyone editing them on its machine or restarting it. Give the whole new text of each file to change, by role; files not named stay as they are:

```sh
curl -X PUT localhost:8650/connectors/vajradb-mqtt@gw1/config -H 'Content-Type: application/json' \
  -d '{"files": {"map": "include\ttopic=plant/+/temp\ttag=site/{2}/temp\n"}}'
```

```json
{"version": 4, "dry_run": false, "verdict": "applied"}
```

The connector checks the files as it does on a reload, with the same rules, and applies all of them or none: it writes them where they are on its disk, so a restart starts from them even without the server, and rereads them as on SIGHUP. The server waits a few seconds for its answer, the `verdict`:

| `verdict` | |
|---|---|
| `applied` | The connector runs the new files; its next report shows them |
| `refused` | A file did not pass the connector's check: `message` says which and why (`map.tsv: line 3: ...`), and the connector goes on running what it had |
| `pending` | The connector did not answer within a few seconds (it is down, or the server cannot reach it): it applies the change when it next looks, as when it starts |
| `would_apply` | With `?dry_run=true`: the files pass the connector's check, and nothing was changed, on the connector or the server |

With `?dry_run=true` the connector only checks: use it to try a change, or to show it to someone, before making it. A dry run is answered `refused` with its message as a change is, and `pending` if the connector does not answer; it is not kept.

`{"revert": true}` in place of `files` asks for the files the last change replaced, as they ran before it, checked and applied like any change: the undo for a change that turned out wrong, such as a map that parses but collects the wrong topics. A second revert makes the change again. Only the last change can be reverted.

`GET /connectors/NAME/config` also answers, once a change was made, `desired` (the last change: its `version`, `files`, `by`, the name of the token that made it, and `at`), `previous` (the files it replaced) and `verdict` (the connector's answer to it). A change is refused (`400`) for a role the connector did not report, and (`404`) for a connector that never reported. The creation rules (role `create`) are read at the start only, so the connector refuses a change to them: change them on its machine and restart it. Changing a connector's files is not available on Windows, where connectors do not reload. A read-only server refuses changes. Agents change files with MCP's `configure_connector` tool.

## Monitoring

`GET /metrics` (role `read`) answers in the [Prometheus](https://prometheus.io) text format, for Prometheus or any tool that scrapes it (Grafana Agent, VictoriaMetrics, Datadog, ...):

```sh
curl localhost:8650/metrics
```

The connectors report their own state as tags, not metrics: see the health tags of the [MQTT](mqtt.md#health-tags), [OPC UA](opcua.md#health-tags) and [Modbus](modbus.md#health-tags) connectors.

```text
# HELP vajradb_write_readings_total Readings in write requests, accepted or refused.
# TYPE vajradb_write_readings_total counter
vajradb_write_readings_total{outcome="accepted"} 1250000
vajradb_write_readings_total{outcome="refused"} 3
...
```

| Metric | |
|---|---|
| `process_cpu_seconds_total`, `process_resident_memory_bytes`, `process_virtual_memory_bytes`, `process_threads`, `process_open_fds`, `process_max_fds`, `process_start_time_seconds` | The server process, with the standard names. Linux only for now: elsewhere they are left out |
| `vajradb_volume_free_bytes`, `vajradb_volume_size_bytes` | The volume holding the data directory: bytes free for the server's user, and its size (Unix) |
| `vajradb_archive_files{kind}`, `vajradb_archive_bytes{kind}` | Archive files and their bytes, by `kind`: `data`, `late` and `summary` (see [Data on disk](data-on-disk.md)) |
| `vajradb_archive_summary_memory_bytes` | An estimate of the memory the archive's index takes: where the stored readings are, and the recently read tags' share of it, up to `--index-cache` |
| `vajradb_tags` | Tags defined in the catalog |
| `vajradb_stale_tags` | Tags with a [`stale_after`](tags.md#tags-that-stop-updating) not updated within it, or never. Counted at each scrape |
| `vajradb_snapshot_tags`, `vajradb_snapshot_unsealed_readings` | Tags written since the server started, and readings written since the last seal (in the write-ahead log, waiting for a seal) |
| `vajradb_write_requests_total{outcome}`, `vajradb_write_readings_total{outcome}` | Write requests (`POST /readings` and MCP's `write_readings`) and their readings, `accepted` or `refused` (invalid, not allowed for the token, or failed) |
| `vajradb_refused_requests_total{reason}` | Requests [refused for their token](#6-see-who-was-refused) (HTTP, MCP tool calls and Flight SQL): `no_token`, `unknown_token`, `role` (too low) or `prefix` (a tag outside the token's) |
| `vajradb_wal_write_duration_seconds` | Histogram: time to append an accepted write to the write-ahead log and sync it to disk, which a write waits for |
| `vajradb_seal_duration_seconds`, `vajradb_seal_failures_total`, `vajradb_seal_files_written_total`, `vajradb_seal_bytes_written_total`, `vajradb_last_seal_timestamp_seconds` | Seals: how long they took (a histogram, its `_count` the number of seals), failures, the archive files they wrote (merged files included) and their bytes, and when the last one since the start ended (Unix time, 0 before the first) |
| `vajradb_compaction_*` | The same for [compactions](#writing-readings) |
| `vajradb_last_backup_timestamp_seconds`, `vajradb_last_backup_success`, `vajradb_last_backup_bytes` | The last [backup](#backing-up) since the server started: when it ended (Unix time), 1 if it succeeded and 0 if it failed, and its bytes; all 0 before the first |
| `vajradb_http_request_duration_seconds{route,method,status}` | Histogram of HTTP requests, by route (as the server names it, `/readings`; `unmatched` for none), method and status class (`2xx`, `4xx`, ...), until their answer's headers; `_count` counts them. Refused requests (401) are counted too |
| `vajradb_flight_request_duration_seconds{method,code}` | Histogram of [Flight SQL](sql.md) calls, by gRPC method (`GetFlightInfo`, `DoGet`, ...) and gRPC status code (0 for OK, 16 for a missing token), until their answer starts streaming |
| `vajradb_mcp_tool_call_duration_seconds{tool,outcome}` | Histogram of [MCP](mcp.md) tool calls, by tool and outcome (`ok`, or `error` for a tool error); `wait_for_readings`' time includes its wait |

The histograms' buckets run from 0.5 ms to 10 s. Rates come from the counters, as usual: `rate(vajradb_write_readings_total{outcome="accepted"}[5m])` is the readings written per second.

A scrape is cheap enough to run every few seconds: it reads counters kept in memory, a few files under `/proc/self` and the volume's free space, and does not walk the data directory or wait for a seal or a query (the archive's files are listed once after each seal or compaction, not at each scrape).

A Prometheus scrape config, for a server with tokens and TLS (give a token with the `read` role in a file, see [Make tokens](#1-make-tokens)):

```yaml
scrape_configs:
  - job_name: vajradb
    scrape_interval: 15s
    scheme: https
    authorization:
      credentials_file: /etc/prometheus/vajradb.token
    tls_config:
      ca_file: /etc/prometheus/vajradb-ca.pem
    static_configs:
      - targets: ["historian:8650"]
```

Without tokens and TLS, leave out `scheme`, `authorization` and `tls_config`. Alerts worth having: the volume running out of space (`vajradb_volume_free_bytes`), seals failing (`increase(vajradb_seal_failures_total[1h]) > 0`) or not happening (`time() - vajradb_last_seal_timestamp_seconds` well past `--seal-every`), refused writes (`rate(vajradb_write_readings_total{outcome="refused"}[5m]) > 0`), backups failing or not happening (`vajradb_last_backup_success == 0`, `time() - vajradb_last_backup_timestamp_seconds` past the backup schedule; a restart resets both), which a connector with a misconfigured tag causes, and tags that stopped updating, which a failed device or connector causes; `GET /tags?stale=true` then names them:

```yaml
groups:
  - name: vajradb
    rules:
      - alert: VajraDBStaleTags
        expr: vajradb_stale_tags > 0
        for: 5m
        annotations:
          summary: "{{ $value }} tags stopped updating: GET /tags?stale=true lists them"
```
