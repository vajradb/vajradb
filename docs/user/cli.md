# The command-line tool

`vajradb-cli` does admin and offline work: importing CSV series, exporting tags as plain files, loading tag metadata and settings from files, compacting a stopped data directory, renaming or deleting a tag in one, purging deleted tags' history from it, looking inside archive files, and measuring compression.

```sh
vajradb-cli COMMAND [OPTIONS]
```

`import` and `export` work through a server, or with `--dir DIR` on a stopped data directory (one of the two, not both). Commands that talk to a server take `--server URL` (default `http://127.0.0.1:8650`; `http://` or `https://`). For a server that requires a token (see [Authentication and TLS](server.md#authentication-and-tls)), give it with `--token-file FILE` or the `VAJRADB_TOKEN` variable, never on the command line; for an `https://` server whose certificate is not from a public CA, give its CA's certificate with `--ca FILE`:

```sh
vajradb-cli export --server https://historian:8650 --ca cert.pem --token-file ops.token all.parquet
```

`import` needs a `write` token, or `admin` with `--codec` (it defines the tag); `metadata` and `settings` need `admin`; `export` needs `read`; `mcp` needs the role its tools need. Run `vajradb-cli --help` for the full list of options.

## import

Imports CSV files into a running server, in batches:

```sh
vajradb-cli import --tag plant/area1/TI-101 --codec swinging_door --dev 0.5 TI-101.csv
vajradb-cli import TI-101.csv TI-102.csv     # tags named after the files, already defined
```

Each file is one tag's series, in the same formats as the benchmark reads: `timestamp,value` per line (integer timestamps, strictly increasing) or just `value` (timestamps 0, 1, 2, ...); a header line is skipped, and commas, semicolons or tabs separate the fields. A third column, `timestamp,value,quality`, gives each reading's [quality code](quality.md), an OPC UA status code in decimal (`2147483648`) or hex (`0x80000000`); without it, readings get Good quality. A value that is not a number is text, for a [state or string tag](tags.md#states-and-text): a state's name or a string (without a comma, semicolon or tab in it; an exported CSV file quotes any text).

A file that `export` wrote imports back as it is: a `.parquet` file, or a CSV file whose header line is an export's (`tag,t_ms,value,quality`, or `tag,t,value,quality` from before exports named their unit). Each row goes to the tag it names (so `--tag` is not taken), with its quality, and its time is converted from the unit the file names to the server's or directory's, as `--unit` would (a `--unit` naming another unit is refused; for an export from before units were named, `--unit` says what it is in, and without it the times go in as they are). Into lossless tags, the readings, Bad ones included, come back bit for bit:

```sh
vajradb-cli export --server http://old:8650 all.csv
vajradb-cli import --server http://new:8650 --codec lossless all.csv
```

State and string tags import as they were exported: in CSV their names and strings, in Parquet the `text` column (below). A value a tag's kind does not take, text for a numeric tag, a number for a string tag, or a name or code the state tag's set does not have, stops the import with its line before anything is written. A state tag's set is defined first, with [`settings`](#settings).

Parquet written by other tools (pyarrow, pandas, Polars, DuckDB, Spark) imports the same way if it has the export's columns: `tag` as text (any Arrow string type, dictionary-encoded or not), `t` a timestamp in any unit (with or without a time zone; converted exactly, as `--unit` would) or a 64-bit integer (no unit: give `--unit`, or the times go in as they are), `value` a 64-bit float and `quality` a 32-bit unsigned integer, none of them null; compressed with zstd or Snappy, or not at all. A new directory (`--dir`) takes the unit of the first file's `t`, its metadata's for an export of a directory in seconds (see [export](#export)).

| Option | Default | |
|---|---|---|
| `--tag` | the file's name without its extension | The tag; only with a single file |
| `--codec` | | `swinging_door`, `pla`, `deadband`, `lossless` or `string`: define the tag (or change its settings) before importing; through a server, 1,000 tags per `PUT /tags` request. Without it the tag must already exist |
| `--dev` | 0 | The error bound |
| `--step` | the largest power of ten no bigger than `dev / 4` | The grid step (see [Tags and compression](tags.md)) |
| `--max-gap` | 0 (none) | The maximum time between stored points, in the file's time unit (see [Tags and compression](tags.md)) |
| `--batch` | 10000 | Readings per request, and per batch read from a file |
| `--parallel` | | Read each file once, every file at the same time (below) |
| `--max-ahead` | 600 | Seconds a time may be ahead of this computer's clock: a file with a time further ahead is refused with its line, and nothing is written, as the server refuses such readings (see [Writing readings](server.md#writing-readings)). `0` turns the check off, for a deliberate import of future times; into a server, start it with `--max-ahead 0` too |
| `--unit` | the unit an exported file names, else the server's or directory's | The unit of the file's times: `s`, `ms`, `us` or `ns`. Times (and `--max-gap`) are converted to the server's or existing directory's unit exactly; a time that would lose precision (`1500` us into milliseconds) or not fit in 64 bits (seconds past the year 2262 into nanoseconds) is refused with its file and line, never rounded, and nothing of that import is written. A new directory (`--dir`) is created in it, or without it in the unit the first exported file names, else in milliseconds (see [Time unit](server.md#time-unit)) |

Each batch is acknowledged once it is in the server's write-ahead log, as for any write. Readings older than the tag's current value are stored as late readings.

Import reads each file twice, a batch (`--batch` readings) at a time, so memory holds a batch, not the file: first it checks every file given, every line and time, and sends or writes nothing; then it reads them again and sends or writes them. So a bad line, a tag's time that does not increase, or a time that cannot be converted, anywhere in any of the files, is refused with its file and line before anything is written, as when files were read whole; the price is reading each file twice. If the server fails partway through the second pass, the batches sent before it are stored. Offline (`--dir`), the directory is sealed every million readings as well as at the end, so its unsealed readings, which it holds in memory, stay bounded too.

### Into a data directory, offline

With `--dir DIR` instead of a server, `import` writes the data directory itself, exactly as a server would store the readings, and seals it, so a server started on it afterwards serves them. The directory is created if it does not exist; an existing one must not be in use: the command takes the directory's lock (see [Data on disk](data-on-disk.md)) and refuses a directory a running server holds. Without `--codec` the tags must already be in its catalog. `--format vortex|parquet` picks the file format of the archive files it writes, and `--unit` the time unit of a new directory (milliseconds by default).

```sh
vajradb-cli import --dir data --codec lossless FQ-200.csv FQ-201.csv
vajradb-server --dir data
```

A tag `import --dir` defines counts against the data directory's [license](license.md), as one the server defines does: past its limit the import is refused, naming it, and nothing is written.

### Many files at once

With `--parallel`, `import` reads each file once, as it comes, and all the files at the same time, each on a thread of its own, so a large history loads on every core and a CSV file may be a pipe from another program (standard input is `/dev/stdin`):

```sh
vajradb-cli settings --dir data settings.jsonl
vajradb-cli import --dir data --parallel <(gen --part 0/2) <(gen --part 1/2)
```

- Each tag's readings must all be in one file, in increasing time. Into a directory, a tag found in a second file is refused, and so is a state or string tag: import those without `--parallel`.
- The tags must be in the catalog already, so `--codec` is not taken: define them first with [`settings`](#settings), which also creates a new directory.
- Each line is checked as it is read, not in a pass before, so a bad line, an unknown tag or a time too far ahead stops the import, naming its file and line, and the readings before it are kept, sealed into the directory or stored by the server. Fix the file and import the rest from after the last reading kept.
- Into a directory, each file's readings not yet sealed into it are kept in a log in the temporary directory (`TMPDIR`, `/tmp` by default): up to about a million readings, about 25 MB, per file at a time. So the temporary directory needs about 25 MB free for each file given, 400 MB for 16 files. Each log is removed when its file is done.
- **If the import is stopped part way**, killed or by a power cut, the directory holds every reading sealed before that, which is all of them but up to about a million a file, and opens as usual: a server serves it and an import can go on with it. The readings not yet sealed are lost, and their log stays in the temporary directory as a folder named `vajradb-import-…`, which can be deleted. Running the same import again works: the readings the directory already holds are stored a second time as [late readings](server.md#writing-readings), which read back the same (a lossless tag's exactly, a compressed tag's within its `dev`) but take more disk. To avoid that, delete the directory and load it again from the start (`settings`, then `import`), or start each file after the last reading its tags have in the directory (as `export --dir` shows it).
- Through a server, each file's batches are sent as `POST /readings` requests side by side.
- It prints the readings written, and offline the tags, instead of a line per tag.

## export

Writes every tag's readings, or the tags given with `--tag` (repeated for several), from a running server, or with `--dir DIR` from a stopped data directory, to one file of plain rows:

```sh
vajradb-cli export everything.parquet
vajradb-cli export --tag plant/area1/FQ-200 FQ-200.csv
vajradb-cli export --dir /var/lib/vajradb everything.parquet   # the server stopped
```

| Column | Type | |
|---|---|---|
| `tag` | text | Tag name |
| `t` (CSV: `t_s`, `t_ms`, `t_us` or `t_ns`) | timestamp in the directory's unit, UTC | Timestamp |
| `value` | 64-bit float | The stored value, decoded exactly |
| `quality` | 32-bit unsigned integer | [Quality code](quality.md) |
| `text` | text | Only in Parquet, and only if the export holds a [state or string tag](tags.md#states-and-text): its state's name or string, `value` then being empty (null); null for numeric tags |

A state or string tag's values are its states' names and its strings: in CSV in `value`, always quoted (`"Running"`), so that text never reads as a number; in Parquet in `text`. Its Bad readings have no value (empty, or null in both columns). An export without such tags has the same columns as before.

The file's extension picks the format: `.parquet` (zstd-compressed) or `.csv` (with a header line; tag names holding a comma or quote are quoted). Both say the unit of their times, the server's or directory's (see [Time unit](server.md#time-unit)): in Parquet, `t` is a UTC timestamp in that unit, Parquet's own `TIMESTAMP` type, which any Parquet reader (DuckDB, pyarrow, Polars, Spark) reads as a timestamp. Parquet has no timestamp type for seconds, so a directory in seconds exports `t` as a millisecond timestamp, the same instants exactly, and names its unit in `t`'s field metadata (`vajradb:time_unit` = `s`), so that importing the file into a new directory creates it in seconds. In CSV, the time column's name says it: `t_ms` holds milliseconds since the Unix epoch. The rows are the tag's stored points as `GET /recorded` returns them over all time: sealed and unsealed, with late readings merged in. A lossless tag's values come back bit for bit, in both formats; a bounded tag's are the stored points, within its `dev` of the readings.

Any tool that reads Parquet or CSV can then use the data without knowing the archive's encoding (see [Data on disk](data-on-disk.md)). With `--dir` it reads the directory as the server would, so the file is the same either way; it refuses a directory a running server holds, so export through that server instead.

Export reads each tag in pages of about 100,000 points (`--page N` to change it) and writes each page to the file as it goes, so a long history needs memory for a page, not for the whole export. From a server, a page is one `GET /recorded` answer with that many points as its `limit` (at most 1,000,000), the next one starting where the server says; from a stopped directory (`--dir`), the same query is read from the directory, opening only the archive files the page's time range needs. Either way, however the tag's density changes, no page holds more than that many points. Readings written to a running server during an export are in the file if their page is read after they arrive. If the export fails, the partial file is removed.

### Wide tables

With `--wide INTERVAL`, export writes one row per time instead, for analysis and machine learning: from `--start` to `--end` every `INTERVAL` (all three whole numbers in the server's or directory's [time unit](server.md#time-unit)), the time, then for each tag its value and its quality, each tag read as [`GET /wide`](server.md#wide-tables) reads it (interpolated, or held for a `deadband` tag). Up to 100 tags, named with `--tag` (every tag if there are no more than 100):

```sh
vajradb-cli export --wide 60000 --start 1767225600000 --end 1767312000000 \
    --tag plant/area1/TI-101 --tag plant/area1/FQ-200 day.parquet
```

| Column | Type | |
|---|---|---|
| `t` (CSV: `t_ms` and the like) | timestamp in the directory's unit, UTC, as above | The time |
| `<tag>` | 64-bit float, empty (null) where Bad or outside the tag's stored points; text for a state or string tag (quoted in CSV) | The tag's value |
| `<tag>.q` | 32-bit unsigned integer, empty (null) outside the tag's stored points | Its [quality code](quality.md) |

A Bad value is empty, so training data never takes a Bad reading's stored 0 for a measurement; its quality says why. Two columns may not share a name (a tag `t`, or tags `a` and `a.q` together). The file is written a page of about `--page` values (rows times tags) at a time, each page one `GET /wide` request or, with `--dir`, the same query read from the stopped directory, so both give the same file. Wide files are for analysis; `import` does not read them.

## metadata

```sh
vajradb-cli metadata metadata.tsv
vajradb-cli metadata --dir ./data metadata.tsv
vajradb-cli metadata --dry-run metadata.tsv
```

Sets tags' [metadata](tags.md#names-paths-and-metadata) on a server, or with `--dir` in a stopped data directory, from a file, a line per tag: the tag, its description and its unit, separated by tabs, then optionally a label per column, `key=value`. Blank lines and lines starting with `#` are skipped. An empty field, and no labels, leave the tag's as they are; labels given replace its labels. [`vajradb-opcua browse --metadata`](opcua.md#browse-a-server-for-its-nodes) writes such a file.

```text
# tag	description	unit	labels...
plant/area1/pump3/flow	Pump 3 discharge flow	m3/h	area=1	kind=pump
plant/area1/TI-101		degC
```

The whole file is checked first: a line without a tag, a tag listed twice, or a label without `=` stops it, naming the line, before anything is sent. Tags not in the server's catalog are skipped and named; the others are set through `PUT /tags`, 1,000 tags per request, so it needs an `admin` token (limited to tags, it may set only those).

With `--dir`, it works on a stopped data directory instead, for setting one up before the server first starts (define the tags first, with `import --dir --codec`): the directory is locked as `import --dir` locks it, so it refuses while a server has it, and it must already exist. It sets the metadata as `PUT /tags` would, and skips and names the tags not in the catalog the same way. Before writing, it also checks every tag's new metadata as the catalog will (no control characters; see [Names, paths and metadata](tags.md#names-paths-and-metadata)), so a refused line writes nothing; through a server, a request the server refuses changes none of its 1,000 tags, but the requests before it are already applied.

`--dry-run` makes every check the same way, through a server or with `--dir`, writes nothing, and prints what would change, as `settings --dry-run` does.

## compact

```sh
vajradb-cli compact --dir data
```

Folds the late readings of a stopped data directory into its archive (see [Data on disk](data-on-disk.md#sealing)), as the server does on its own: after an offline import of late readings, say. It first seals what the directory's snapshot holds, as the server does when it stops, then prints how many late files it folded in. Every query answers as before. Like an offline import, it takes the directory's lock and refuses a directory a running server holds, and it refuses a path that is not a data directory. `--format vortex|parquet` picks the file format of the data files it rewrites (Vortex by default; old and new files can differ).

## delete

```sh
vajradb-cli delete --dir data --tag plant/area1/TI-101
```

Deletes a tag in a stopped data directory, exactly as [`DELETE /tags`](server.md#deleting-a-tag) does on a running server: it seals what the directory's snapshot holds, sets the tag's history apart in the archive, drops its current value, then removes it from the catalog. A server started on the directory afterwards answers as after a delete through the API, and defining the tag again starts it empty. A tag not in the catalog is an error naming it, and nothing changes. It takes the directory's lock, as `compact` does, and `--format vortex|parquet` picks the format of the file the seal writes.

## rename

```sh
vajradb-cli rename --dir data --tag plant/area1/TI-101 --to plant/area2/TI-101
```

Renames a tag in a stopped data directory, exactly as [`POST /tags/rename`](server.md#renaming-a-tag) does on a running server: its history, current value, settings and metadata follow it to the new name, and no reading is rewritten. A tag not in the catalog, or a new name that is not valid or is already a tag, is an error naming it, and nothing changes. It takes the directory's lock, as `compact` does.

## purge

```sh
vajradb-cli purge --dir data
```

Removes deleted tags' history from a stopped data directory for good, to get the disk space back or to show the data is gone; a running server does the same with [`POST /purge`](server.md#purging-deleted-tags). A deletion only hides a tag's history (see [Deleting a tag](server.md#deleting-a-tag)); purge rewrites the archive without it, up to 256 MiB of files at a time (so it needs about that much free disk, not the archive's size again), then prints the deletions it applied, the tags, the files removed and the bytes freed:

```text
purged 1 deletion (plant/area1/TI-101): 12 files removed, 48213990 bytes freed
```

It seals first, and folds in late readings as [`compact`](#compact) does where deleted tags have them. Every other tag answers exactly as before, while it runs and after; if it is stopped part way (killed, or the power fails), the next open of the directory finishes or undoes the step it was in, and running it again carries on from there. A name deleted, purged and defined again starts empty. A directory with nothing deleted (such as one from 0.1) is left exactly as it is, and it prints `nothing to purge`. It takes the directory's lock, as `compact` does, and `--format vortex|parquet` picks the format of the files it writes. There is no undo: back up the directory first if you might want the data. Deleted [events](events.md#deleting-an-event) are removed too, and counted on a line of their own.

## retention

```sh
vajradb-cli retention --dir data 31536000000
vajradb-cli retention --server http://historian:8650 31536000000
vajradb-cli retention --server http://historian:8650 --events 94608000000
```

Sets how long the data directory keeps its tags' history, a whole number in its time unit (0 keeps everything): every query then treats readings older than that, by the clock, as never recorded (see [Keeping history for a set time](server.md#keeping-history-for-a-set-time); a tag's own period is set with `PUT /tags`). With `--dir`, on a stopped directory, it then removes the expired readings from disk at once (without a period, it removes those already expired by the period set) and prints the period, the files removed and the bytes freed:

```text
retention 31536000000 ms: 12 files removed, 48213990 bytes freed
```

Answers stay the same while it runs and after; if it is stopped part way, the next open of the directory finishes or undoes the step it was in, and running it again carries on. A directory where nothing has expired is left as it is. It takes the directory's lock, as `compact` does, and `--format vortex|parquet` picks the format of the files it writes. Without `--dir`, it sets a running server's period (`PUT /retention`, role `admin`), and the server removes expired readings on its own.

`--events PERIOD` sets how long [events](events.md#keeping-events-for-a-set-time) are kept after they end, and `--event-hot PERIOD` how long before they move to compact files, with or without a period for the readings; what is not given stays as it is. With `--dir`, events that have expired are removed and those due are moved too.

## backup

```sh
vajradb-cli backup --server https://historian:8650 --with /etc/vajradb/tokens /srv/backups
vajradb-cli backup --dir data /srv/backups
```

Writes a backup of a server's data directory, or with `--dir` of a stopped one, into a new folder of the target, named by its time, with each `--with` file or folder (repeat it for several), and prints where, its files and bytes, how many files it took from earlier backups in the target, and how many bytes it copied rather than hard-linked:

```text
backed up to /srv/backups/20261220T101500Z: 186 files, 4183920412 bytes (0 files from earlier backups, 0 bytes copied, the rest hard-linked)
```

A backup into a target holding earlier backups takes the files they hold from them and copies only what is new; each backup stays complete on its own. A backup stopped part way leaves a `<name>.tmp` folder, which the next backup into the target removes.

Through a server it is [`POST /backup`](server.md#backing-up): the server writes the backup, so the target and the `--with` paths are on its machine (a relative path is taken from the folder the command runs in), the token needs the `admin` role, and writes and queries go on meanwhile. With `--dir` it takes the directory's lock, as `compact` does, and seals what the directory's snapshot holds first. What a backup holds, how to keep it and how to restore it: [Backup and restore](backup.md).

### backup hold and release

```sh
vajradb-cli backup hold --server https://historian:8650 --timeout 120
vajradb-cli backup release --server https://historian:8650
```

Hold a running server's data directory still while another tool takes a snapshot of it, and let it go on after: [`POST /backup/hold` and `/backup/release`](server.md#holding-the-directory-for-a-snapshot), for pre- and post-snapshot scripts. The hold ends on its own after `--timeout` seconds (600 by default); `release` prints `released`, or `no hold was on` if the timeout came first. See [Backup and restore](backup.md#backing-up-with-a-snapshot).

### backup prune

```sh
vajradb-cli backup prune --keep 7 /srv/backups
vajradb-cli backup prune --keep-for 30d /srv/backups
```

Removes the backups in a target folder but the newest `--keep` and those taken less than `--keep-for` ago (`30d`, `12h`, `90m`, `3600s`; with both, a backup either keeps stays), always keeping the newest, and prints which it removed. Files a kept backup shares with a removed one stay. It works on the folder where the command runs. See [Backup and restore](backup.md#backing-up-often-and-keeping-a-few).

## restore

```sh
vajradb-cli restore --with /srv/restored-config /srv/backups/20261220T101500Z data-new
```

Restores a [backup](#backup) into a new or empty data directory, checking every file against the backup's manifest; the directory then opens as the original did when the backup was taken. A file that does not match stops it, naming the file, and nothing is left in the directory. `--with` names the folder the backup's extra files go into; without it they are not restored. The backup's license is restored too; a `license` file already in the directory is replaced by it, and kept as `license.before-restore`, only if the backup's is valid now and not the free edition's. A backup taken by a release this one does not open is refused, naming the release. See [Backup and restore](backup.md#restoring).

## verify

```sh
vajradb-cli verify /srv/backups/20261220T101500Z
```

Checks every file of a backup against its manifest, as `restore` does, without restoring it, and fails naming the files that do not match. See [Backup and restore](backup.md#verifying-a-backup).

## license

Prints what a [license](license.md) file allows and whether it is valid now: `ok`, `expiring` (within 30 days of its expiry), `expired`, or `uncovered` (this release was built after the last day its `updates` cover; `release` gives this release's date). A file that cannot be used (changed, or not a license) fails, saying why. Its output is for people and may change between releases.

```sh
vajradb-cli license plant.license
```

```text
licensee: Example Plant
id: example-1
edition: standard
tags: 50000
features: none
issued: 2026-12-23
expires: 2027-12-31
updates: 2027-12-31
release: 2026-12-23, covered
state: ok
```

## inspect

Prints a Vortex or Parquet file's schema and size. For an archive file, it also prints its bytes per stored point and, per tag, its count, first and last reading, minimum and maximum. Its output is for people and may change between releases.

```sh
vajradb-cli inspect data/archive/a8d6d028fd2e22ee.vortex
```

```text
data/archive/a8d6d028fd2e22ee.vortex: vortex, 2 rows, 3296 bytes
  tag: Utf8View
  t: Int64
  v: Int64
  q: UInt32
```

A Vortex file costs about 1.6 KB however small, so a tiny file like this one has a large figure per point.

## bench

Measures how many points each codec keeps and the bytes per point on disk, on a synthetic signal or on your own CSV series; see [Getting started](getting-started.md#measure-compression-on-your-data) for reading the output.

```sh
vajradb-cli bench             # 100,000 points of a noisy sine
vajradb-cli bench my-tag.csv  # error bounds from 0.1% to 5% of the series' value range
```

It also checks that every codec stays within its bound on every reading and that lossless storage gives back every value bit for bit, and fails if not.

## suggest

Suggests a `dev` and `step` for each tag from its own readings: it estimates the noise floor, the standard deviation of the noise, proposes `dev` at three times it rounded up to 1, 2 or 5 times a power of ten (`swinging_door`, with the default step), and prints `bench`'s table at that bound (see [Tags and compression](tags.md#the-error-bound)):

```sh
vajradb-cli suggest TI-101.csv TI-102.csv              # CSV series, as bench reads them
vajradb-cli suggest --server http://historian:8650 --out suggested.jsonl
```

```
TI-101: 20000 readings, noise 0.0994: swinging_door dev 0.5 step 0.1
       dev      step      door    B/pt       pla    B/pt  deadband    B/pt  parquet
  lossless         -     20000   2.567                                        8.850
    0.5000       0.1       582   0.186       154   0.156       780   0.184    0.196
```

Each file is a tag, named after the file as `import` names it. Without files it reads from a server: `--tag TAG`, or every lossless tag in its catalog (a compressed tag's readings have lost their noise already, so import a stretch of a tag losslessly first), `--points` readings of each (default 100,000) from `--start` on (a whole number in the server's time unit; default the first reading). Bad readings are left out; the readings should be evenly spaced in time. A series with no noise to measure (a step tag, or values quantised more coarsely than their noise) is suggested lossless.

`--out FILE` writes the suggestions as a `PUT /tags` body per line (codec, `dev` and `step`), to review, edit and load with [`settings`](#settings). An agent can ask for the same suggestion over [MCP](mcp.md), with the `suggest_bound` tool.

## settings

```sh
vajradb-cli settings suggested.jsonl
vajradb-cli settings --dir ./data suggested.jsonl
vajradb-cli settings --dry-run suggested.jsonl
vajradb-cli settings --create-only suggested.jsonl
```

Sets tags' settings on a server, or with `--dir` in a stopped data directory, from a file of `PUT /tags` bodies, one per line, as `suggest --out` writes them: `tag`, `codec`, `dev`, `step` and optionally `max_gap` and `retention` (in the server's or directory's time unit); `dev` and `step` may be left out for `lossless`, `state` and `string` tags, and a state tag names its set in `states`. A line may also define a [state set](tags.md#states-and-text), as a `PUT /states` body: `set` and `states`. Sets are defined before the tags, so a tag may name a set the file defines. Blank lines are skipped. With `--dir`, new tags count against the data directory's [license](license.md) as on a server: a file defining a tag past its limit is refused, naming it, and defines none of its tags.

```text
{"tag":"TI-101","codec":"swinging_door","dev":0.5,"step":0.1}
{"tag":"FI-7","codec":"pla","dev":2,"step":0.1,"max_gap":60000}
{"set":"PumpState","states":{"Stopped":0,"Running":1,"Tripped":2}}
{"tag":"P-101/state","codec":"state","states":"PumpState"}
{"tag":"batch/recipe","codec":"string"}
```

The whole file is checked first: a line that is not such a body (a metadata field too), an unknown codec, a set or settings the catalog refuses (see [Tags and compression](tags.md)) or a tag listed twice stops it, naming the line, before anything is set. Each tag keeps its `max_gap` and its [retention](server.md#keeping-history-for-a-set-time) unless its line sets them (a `retention` of `null` gives the tag the directory's period back, as in `PUT /tags`), and keeps its other metadata; a tag not in the catalog is defined (with `max_gap` 0 unless set). Through a server it goes through `PUT /tags`, 1,000 tags per request, each applied whole or not at all, so it needs an `admin` token. With `--dir`, the directory is locked as `import --dir` locks it, so it refuses while a server has it; a directory that does not exist is created, in milliseconds (a `--dry-run` needs it to exist). Readings already stored keep their settings; new settings apply from the next seal.

`--create-only` defines only the tags not yet in the catalog and leaves every other tag exactly as it is, whatever its line says, then prints how many were created and kept. Through a server it goes through [`POST /tags/create`](server.md#creating-tags-only), so a `write` token limited to a prefix is enough for tags under it (state sets in the file still need an `admin` token). It is not taken with `--dry-run`.

`--dry-run` makes every check the same way (through a server, [`PUT /tags?dry_run=true`](server.md#trying-a-change-first), so the token's tag prefix too), writes nothing, and prints what would change: `new`, `changed` or `unchanged` and the tag, then a line per field that would change, its old and new value as JSON (`null` when unset), and `dry run: nothing written` at the end:

```text
changed TI-101
  dev: 0.5 -> 0.2
new FI-7
  codec: null -> "pla"
  dev: null -> 2.0
  max_gap: null -> 60000
  step: null -> 0.1
dry run: nothing written
```

## token

Makes an API token for a server that requires them:

```sh
vajradb-cli token --role write --name "mqtt line 1" mqtt.token >> /etc/vajradb/tokens
```

It writes a new token, 32 random bytes in hex, to the file given (which must not exist; on Unix it is made readable by its owner only), and prints the line for the server's tokens file: the token's SHA-256 hash, the role (`read`, `write` or `admin`) and the name, if given. The token itself is not printed. See [Authentication and TLS](server.md#authentication-and-tls) for the roles and the rest of the setup.

## mcp

Serves [MCP](mcp.md) on standard input and output, for AI clients that only launch local servers, relaying every message to a server's `/mcp`:

```sh
vajradb-cli mcp --server https://historian:8650 --ca cert.pem --token-file agent.token
```

The tools are the server's, as the token's role allows (see [Which token](mcp.md#which-token)). It writes nothing but protocol messages on standard output (errors go to standard error), answers a request the server cannot (unreachable, a refused token) with an error naming why, and exits when its input ends. Configuring a client: [AI agents](mcp.md#stdio-clients).
