# Data on disk

VajraDB keeps everything in one data directory:

```text
data/
  lock            held by the process that has the directory open
  catalog.redb    the tags, their settings and metadata, and the time unit
  snapshot/       recent readings, not yet sealed
  archive/        sealed readings, in Vortex or Parquet files, and their summaries
  events.redb     recent and open events, once there is one
  events/         older events, in Vortex or Parquet files, and their summaries
  license         the license the server runs under (see License)
```

One process at a time opens a data directory: the server while it runs, or `vajradb-cli` with `--dir` while the server is stopped. It holds a lock on the `lock` file, which the operating system releases when the process ends, however it ends; a second process exits with an error naming the directory. Deleting the `lock` file does not unlock it, and it never needs deleting.

A data directory written by VajraDB 0.6 or later opens in every later release as it is, with no migration step. A directory written by 0.5 or earlier does not open in 0.6 or later: export it with `vajradb-cli export --dir` of the release that wrote it, then `vajradb-cli import --dir` the export into a new directory with the new release ([The command-line tool](cli.md)). Going back to an older release after a newer one has written to the directory is not supported, so back it up before upgrading if you might.

## Other files in the directory

VajraDB never reads, moves or removes a file or folder it did not write, and one does not stop the directory from opening: a backup agent's marker or another tool's notes can sit at the top level. Keep `snapshot/`, `archive/` and `events/` for VajraDB's own files.

## The time unit

The catalog holds the unit of every timestamp in the directory: `s`, `ms`, `us` or `ns` (whole seconds, milliseconds, microseconds or nanoseconds since the Unix epoch). It is set when the directory is created and never changes: storing times in another unit is an export and an import (see [Time unit](server.md#time-unit)).

## The catalog

`catalog.redb` is a database file holding each tag's name, settings and metadata, and the directory's time unit. Every change is on disk before it is acknowledged, and a crash leaves it as it was before or after the change, never between. It is not a file to edit: tags are defined and changed through the server, or with `vajradb-cli settings --dir` and `metadata --dir` while the server is stopped ([Tags and compression](tags.md)).

## Sealing

A reading reaches the disk twice. When it arrives, it is written to the log in `snapshot/` and synced before the write is acknowledged, so an acknowledged reading survives a crash or power loss, and a restart replays it. Periodically the server **seals**: it compresses each tag's new readings to its error bound (see [Tags and compression](tags.md)), writes them to a new file in `archive/`, and empties the log.

Queries do not wait for a seal: they read the archive and the readings not yet sealed together, so a reading is in every answer as soon as its write is acknowledged.

The server seals every `--seal-every` seconds (600 by default; [Running the server](server.md)), when it stops (Ctrl-C or SIGTERM), and before a deletion or a purge. It also seals sooner when the readings not yet sealed pile up past what a seal can hold in a few GB of memory, as in a backfill through the API or with very many tags read every second: a seal's memory grows with the readings it stores, so this keeps it bounded however fast they come. `vajradb-cli import --dir`, `compact`, `delete` and `purge` seal a stopped directory too. Choosing the interval:

- **Shorter** keeps the log, and the unsealed readings the server holds in memory, small, and a restart after a crash replays less of the log.
- **Longer** writes fewer, larger files.
- **Writes and queries go on while a seal runs**, waiting only briefly as it starts and as it ends: at a million tags, writes sent while a seal ran answered in 1 ms at the median, in under 25 ms at the 99th percentile and in about 0.1 s at most.
- **Readings sent faster than the server can seal them slow the writes down**: once twice what starts an early seal is waiting, each write is answered only when the seal running ends, so the sender is held back to the pace the server stores at instead of the server's memory growing.

The default suits most sites. `/metrics` reports seals and their failures, and `GET /server` the last seal ([Monitoring](server.md#monitoring)).

The server also tidies the archive on its own, between seals: late readings are folded into the files they belong to, small files are combined into larger ones, and long stretches of history get coarser summaries, so a plot or statistics over months answer quickly. Queries answer the same before and after, writes and queries go on while it runs, and a server stopped part way finishes or undoes it the next time it opens the directory. [`vajradb-cli compact --dir`](cli.md#compact) folds in late readings in a stopped directory on demand.

## Events

[Events](events.md) are written to `events.redb`, a database file, and are on disk before a write is acknowledged. Some time after an event ended (30 days, unless [`event_hot`](events.md#keeping-events-for-a-set-time) says otherwise) the server moves it to a file in `events/`, where it takes far less room; every answer stays the same, and an old event can still be changed. `events.redb` does not get smaller when events leave it: the room is used again. Neither exists until the first event is written, and an older release of VajraDB opening the directory does not see them.

## Deleted tags

[Deleting a tag](server.md#deleting-a-tag) hides its history at once (a tag defined again with the same name starts empty), but its readings stay on disk until a purge: [`POST /purge`](server.md#purging-deleted-tags) on a running server, or [`vajradb-cli purge --dir`](cli.md#purge) on a stopped directory, removes them for good. A purge runs in bounded steps, so the extra disk it needs stays small, and a purge stopped part way carries on when run again. Tools that read the archive files directly still see a deleted tag's readings until it is purged.

## Expired history

With a [retention period](server.md#keeping-history-for-a-set-time), readings older than it are answered by no query from the moment they expire, and the server removes them from disk on its own, in the background; how soon is not promised. [`vajradb-cli retention --dir`](cli.md#retention) removes them at once from a stopped directory. Tools that read the archive files directly may still see expired readings until they are removed.

## Backups

Back up with `vajradb-cli backup` or `POST /backup`, which work while the server runs: see [Backup and restore](backup.md). Files in `archive/` are never modified once written, but the server replaces some of them as it tidies the archive, so a copy of the directory taken file by file while it runs can miss readings, unless the server [holds it still](backup.md#backing-up-with-a-snapshot) meanwhile. A backup can be served where it lies with `vajradb-server --read-only`. While a backup is written, the directory holds a `backup.staging` folder, removed when it is done.

## Archive files

The archive's files are in [Vortex](https://github.com/vortex-data/vortex) or [Parquet](https://parquet.apache.org), open columnar formats; the extension (`.vortex` or `.parquet`) says which. Each data file has these columns:

| Column | Type | Content |
|---|---|---|
| `id` | 32-bit unsigned integer | The tag's id: a number the server gives each tag when it is defined, never given to another tag |
| `t` | 64-bit integer | Timestamp, in the directory's time unit |
| `v` | 64-bit integer | The value, as a whole number decoded with the summary file beside it |
| `q` | 32-bit unsigned integer | [Quality code](quality.md) |

To read your data by tag name with other tools, use [`vajradb-cli export`](cli.md#export): it writes every tag, or the ones named, as plain `(tag, t, value, quality)` Parquet or CSV, with values decoded exactly and late readings merged in, as the server reads them. The archive's file layout may change between releases, keeping old files readable; for anything long-lived, prefer the export command or the server's query API over reading the archive files directly.
