# Data on disk

VajraDB keeps recent readings in a write-ahead log and seals them periodically into immutable files. All of it lives in one directory:

```text
data/
  lock                              held by the process that has the directory open
  catalog.redb                      tags, their ids, settings and metadata, and the
                                      unit of every timestamp: s, ms, us or ns
  snapshot/wal                      recent readings, not yet sealed
  archive/<hash>.vortex             one file per seal, or several merged, all tags
  archive/<hash>.summary.vortex     per-tag summaries of that file
  archive/<seq>.late.vortex         late readings of one seal, all tags, with
  archive/<seq>.late.summary.vortex   their summaries
  archive/compaction                only while a compaction, merge or purge runs: its journal
  archive/deleted                   deleted tags and the files holding their history
```

One process at a time opens a data directory: the server while it runs, or `vajradb-cli import --dir` / `export --dir` while the server is stopped. It holds a lock on the `lock` file, which the operating system releases when the process ends, however it ends; a second process exits with an error naming the directory. Deleting the `lock` file does not unlock it, and it never needs deleting.

A data directory written by VajraDB 0.4 or later opens in every later release as it is, with no migration step. A directory written by 0.3 or earlier does not open in 0.4 or later: export it with `vajradb-cli export --dir` of the release that wrote it, then `vajradb-cli import --dir` the export into a new directory with the new release ([The command-line tool](cli.md)). Going back to an older release after a newer one has written to the directory is not supported, so back it up before upgrading if you might (see [Versioning](../design.md#versioning)).

## Other files in the directory

VajraDB reads, writes and removes only the names listed above, and their temporary files: in `archive/` a name above with `.tmp` added while it is written. `<hash>` and `<seq>` are 16 lowercase hexadecimal digits, and `vortex` may be `parquet`. When the archive opens, it removes the temporary files a crash left behind, and a data or late file whose summary was never written (a crash mid-seal); a compaction or merge removes the files it replaced, and the journal names only files of the archive's own.

Any other file or folder, at the top level or in `archive/`, is left alone: VajraDB never reads, moves or removes it, and it does not stop the directory from opening. A backup agent's marker, another tool's notes or exports, or a folder of copies can sit beside VajraDB's files. Keep them out of `snapshot/`, and do not give them names of the shapes above: `archive/notes.vortex` is left alone, but `archive/0123456789abcdef.vortex` is taken for an archive file. Files of other tools count toward the data directory's size in [`GET /server`](server.md), but not among its data, late or summary files.

## The time unit

The catalog holds the unit of every timestamp in the directory: `s`, `ms`, `us` or `ns` (whole seconds, milliseconds, microseconds or nanoseconds since the Unix epoch). It is set when the directory is created and never changes: storing times in another unit is an export and an import (see [Time unit](server.md#time-unit)).

## The catalog

`catalog.redb` is a [redb](https://www.redb.org) database: each tag's name, its id (a number given when the tag is defined, in order, never given again after the tag is deleted), its settings and its metadata, and the directory's time unit. Every change is on disk before it is acknowledged, and a crash leaves it as it was before or after the change, never between. It is not a text file to edit: tags are defined and changed through the server, or with `vajradb-cli settings --dir` and `metadata --dir` while the server is stopped ([Tags and compression](tags.md)).

## Sealing

A reading reaches the disk twice. When it arrives, it is appended to the write-ahead log, `snapshot/wal`, and synced before the write is acknowledged: fast, safe, and as large as the readings themselves. Periodically the server **seals**: for each tag with new readings, it runs the tag's codec over them, keeping only the points needed to stay within its error bound (see [Tags and compression](tags.md)), writes every tag's block into one new data file in `archive/` with its summary file, and empties the log. Readings older than a tag's current value go to a late file instead and are folded in later (see [Archive files](#archive-files)). Compressing and writing a columnar file only pays off in batches, which is why there are two stages.

Queries do not wait for a seal: they read the archive and the readings not yet sealed together, so a reading is in every answer as soon as its write is acknowledged.

The server seals every `--seal-every` seconds (600 by default; [Running the server](server.md)), when it stops (Ctrl-C or SIGTERM), and before a deletion or a purge. `vajradb-cli import --dir`, `compact`, `delete` and `purge` seal a stopped directory too. Choosing the interval:

- **Shorter** keeps the log, and the unsealed readings the server holds in memory, small, and a restart after a crash replays less of the log.
- **Longer** writes fewer, larger files, so fewer need merging (below).
- **Each seal holds the store's lock** while it compresses and writes, so writes and queries wait for it: about 0.6 s at 100,000 tags and 7 s at a million tags with a reading each ([Scale](../scale.md)).

The default suits most sites. `/metrics` reports seals and their failures, and `GET /server` the last seal ([Monitoring](server.md#monitoring)).

## The write-ahead log

Every write is appended to `snapshot/wal` and synced to disk before it is acknowledged, so an acknowledged reading survives a crash or power loss. On restart VajraDB replays the log. After each seal the log is emptied. It is VajraDB's own binary format and not meant to be read by other tools.

## Archive files

Sealed data is stored in [Vortex](https://github.com/vortex-data/vortex), an open columnar format, or in Parquet if VajraDB is set to use it; the extension (`.vortex` or `.parquet`) says which, and an archive can hold both. Each data file holds every tag's block from one seal, or from several seals merged (see below):

| Column | Type | Content |
|---|---|---|
| `tag` | text | Tag name |
| `t` | 64-bit integer | Timestamp |
| `v` | 64-bit integer | The value as a whole number (see below) |
| `q` | 32-bit unsigned integer | [Quality code](quality.md) |

To keep files small, values are stored as whole numbers and decoded with the tag's row in the summary file:

- If `step` is above 0, the value is `v × step`.
- Otherwise the block holds the readings exactly: if `decimals` is 0 or more, the value is `v / 10^decimals`; if it is -1, `v` holds the raw bits of a 64-bit float. That is every block of a lossless tag, and any block of a compressed tag that was smaller stored exactly.

The summary file also gives, per tag, the first and last reading, the minimum and maximum with the time and quality of the readings holding them (`min_t`, `min_q`, `max_t`, `max_q`; summary files written by 0.1 lack these), and the time-weighted integral with the time it covers. Plot and time-weighted queries over a long range answer from these instead of reading every point.

Readings that arrived late are in the `.late` files, with the same columns, stored exactly (step 0), and numbered in the order written. VajraDB merges them in when it reads a tag.

Once 16 late files have piled up, the server compacts the archive right after a seal: it merges the late readings into the data files they belong to, writes those data files again under new names, and removes the old ones and the late files. Queries answer exactly as before, and writes and queries go on while it runs. A compacted tag can have several rows in one summary file, one per run of its block (readings on its grid, decoded with `step`, and readings stored exactly, with step 0), following one another in time. While a compaction runs, `archive/compaction` lists the files it replaces and the ones it writes; if the server stops part way, it finishes or undoes the compaction the next time it opens the directory. [`vajradb-cli compact --dir`](cli.md#compact) compacts a stopped directory on demand.

## Merged files

Every seal writes a data file, and VajraDB keeps each file's summaries in memory, a summary per tag's block, so small files are merged as they pile up. A data file is small when it has fewer than 524,288 rows, or when its blocks average fewer than 32 points (a seal of many tags with a few readings each, however many rows). Once there are 64 small data files, the oldest of them are merged at the next seal (by the server right after it, while writes and queries go on), up to 67,108,864 rows in all, read and written a group of tags of up to 1,048,576 rows at a time so that memory stays bounded, into new files, joining each tag's blocks from them into one block of up to 16,384 stored points, and the old files are removed. Readings and query answers are the same as before; the files and the summaries kept in memory then grow with the readings stored rather than with the number of seals, and the directory opens and answers faster. A merged tag can have several rows in one summary file, as after a compaction. A merge runs behind the same `archive/compaction` journal, so a server stopped part way finishes or undoes it the next time it opens the directory.

## Deleted tags

[Deleting a tag](server.md#deleting-a-tag) rewrites no archive file: it appends a line to `archive/deleted`, rewritten atomically, holding the tag and the names of the files (data and late) that held its blocks, separated by tabs:

```text
plant/area1/TI-101	0000000000000003.late.vortex	1f0c...9a2e.vortex	7b41...03d5.vortex
```

When the archive opens, it sets those blocks of that tag aside, so no query reads them; blocks of the tag in other files, written after it was defined again, are read as usual. A compaction that rewrites a file holding such blocks writes them under a name no tag can have (the line's number and the tag between NUL characters), so they stay hidden once the line's file names are gone. A directory without the file has no deleted tags.

A purge ([`POST /purge`](server.md#purging-deleted-tags) on a running server, or [`vajradb-cli purge --dir`](cli.md#purge) on a stopped directory) removes that history for good, in steps, each behind the compaction journal: the oldest late files are folded in as a compaction does, dropping deleted tags' late readings, as many as fit in a group of up to 256 MiB of files at a time; then the data files holding hidden blocks are rewritten without them (a file left with none is removed), a group of up to 256 MiB of files at a time, so the extra disk it needs is about one group's; then `archive/deleted` is removed, once nothing it hides is left on disk. Stopped part way, the step it was in is finished or undone as a compaction is, and running it again carries on. Do not edit it: removing a line brings that history back, under the tag if it is defined, mixed with any new readings. Tools that read the files directly, such as the DuckDB view below, still see a deleted tag's blocks.

Files are never modified after they are written, which makes backup a matter of copying them. A compaction replaces some files with new ones, though, so a copy taken while one runs can miss readings: copy the directory with the server stopped.

## Reading the files with DuckDB

The [design](../design.md#storage) chapter gives a DuckDB view, `points`, that joins each data file with its summary and returns plain `(tag, t, value, quality)`. It reads Vortex files; for Parquet files use `read_parquet` with the same globs ending in `.parquet`. It has not been tested against DuckDB yet, it cannot decode lossless blocks stored as raw bits, and it leaves late readings out. [`vajradb-cli export`](cli.md#export) writes every tag, or one, as plain `(tag, t, value, quality)` Parquet or CSV with no such gaps: values decoded exactly and late readings merged in, as the server reads them.

The file format is an implementation detail: VajraDB may change formats in the future, keeping old files readable. For anything long-lived, prefer the server's query API or the export command over reading the files directly.
