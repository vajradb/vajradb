# Sizing disk and memory

How much disk and memory a server needs depends on how many tags it keeps, how often they change, and how tightly each is stored. This page gives figures to plan with, how to measure them on your own data, and what to watch once the server runs. The disk examples were measured with VajraDB 0.6 and the memory figures with the public benchmark on 0.7.4 ([vajradb-benchmarks](https://github.com/vajradb/vajradb-benchmarks), where its [results](https://github.com/vajradb/vajradb-benchmarks/blob/main/RESULTS.md) say how to repeat each run); treat them as a starting point, not a promise.

## Disk

A tag's disk per year is roughly

```text
readings per year × bytes per reading
```

where bytes per reading depends on the tag's [error bound](tags.md#the-error-bound) and on how noisy its values are: a tag stored to a bound keeps only the points it needs and stores them compactly, so a reading often costs a small fraction of a byte; a lossless tag keeps every reading exactly. A reading a second is 31.5 million readings a year.

### Worked examples

Measured on disk: the one-second rows over a week of a thousand such tags, loaded both through a server and with `vajradb-cli import --dir`, each row the larger of the two (the [benchmark's results](https://github.com/vajradb/vajradb-benchmarks/blob/main/results/0.7.6/README.md#disk-per-tag-2026-12-19) give both, and how to repeat them):

| Tag | Readings | Stored | Bytes per reading | Disk per tag per day | Per year |
|---|---|---|---|---|---|
| A temperature read every second, two decimals, noise about 0.05 | 86,400 a day | `swinging_door`, `dev` 0.2 (as `suggest` proposes) | 0.025 | 2.2 KB | 0.8 MB |
| The same tag | 86,400 a day | `lossless` | 1.14 | 98 KB | 36 MB |
| A tank level read every minute, one decimal | 1,440 a day | `swinging_door`, `dev` 1 | under 0.6 | under 1 KB | under 0.3 MB |

So 10,000 such one-second tags at that bound need about 8 GB a year, and losslessly about 360 GB.

The most recent readings can take more room for a while after they are sealed, until the server has reorganised its stored files. Plan for the year's figure plus room for the last few days at about twice their size, and keep a margin besides: on a full volume the server can neither take readings nor seal them.

### The write-ahead log

Readings not yet sealed are kept in `snapshot/`, about 24 bytes each, and the log is emptied at each seal; while a seal runs, the next readings start a new log beside it. So the log needs about

```text
readings per second × --seal-every × 24 bytes × 2
```

10,000 tags read every second, sealed every 600 s (the default), need about 290 MB for it. A shorter `--seal-every` keeps it smaller. When the readings not yet sealed pile up past what a seal can hold in a few GB, as in a backfill or with very many tags read every second, the server seals sooner ([Sealing](data-on-disk.md#sealing)), which bounds the log and the memory a seal needs.

### Late readings

A late reading, one not after its tag's current value (a backfill, or a connector catching up out of order; see [Sealing](data-on-disk.md#sealing)), is stored exactly, as a lossless tag's reading is, until the server folds it into the files it belongs to. A backfill of old data costs about what the same readings would cost lossless, for a while; once folded in, they cost what the tag's bound gives.

### Measure your own data

Export a stretch of a tag as CSV (`timestamp,value`, from your current system or with [`vajradb-cli export`](cli.md#export)) and run [`suggest`](cli.md#suggest) or [`bench`](cli.md#bench) on it:

```sh
vajradb-cli suggest TI-101.csv
```

```
TI-101: 86400 readings, noise 0.0484: swinging_door dev 0.2 step 0.01
       dev      step      door    B/pt       pla    B/pt  deadband    B/pt  parquet
  lossless         -     86400   0.653                                        4.364
    0.2000      0.01      3879   0.100       242   0.038      1649   0.059    0.208
```

`B/pt` is bytes per reading for that one series on its own: multiply it by the tag's readings per year. For a short or slow series, a day of a one-minute tag, the figure is high because it carries a file's fixed cost alone; in a data directory many tags share each file. Use at least a day of readings, and the bound you mean to use: a tighter bound or a noisier signal keeps more points.

## Memory

The server's memory grows with the number of tags and, more slowly, with the readings it has stored. Measured with the public benchmark: a plant's typical rates (a reading every 25 seconds a tag on average, with bursts) written over HTTP, a seal every 10 minutes of readings, then the directory opened and queried:

| Tags | Writing and sealing, mean / peak | Opened | After queries |
|---|---|---|---|
| 10,000, 64 seals | 64 / 169 MB | 39 MB | 48 MB |
| 100,000, 64 seals | 140 / 450 MB | 42 MB | 52 MB |
| 1,000,000, 64 seals | 1.0 / 2.5 GB | 72 MB | 81 MB |
| 1,000,000, a week (24 cores) | 1.5 / 3.6 GB | 74 MB | 114 MB |

Over the week at a million tags, the server held 0.4 to 1.0 GB through the first half and 0.7 to 2.5 GB through the second, and its peaks came as seals ran, highest in the second half. The benchmark's results also give the same week on a smaller server, with 8 virtual cores; the week's 114 MB after queries is from that run.

Plan for about 2 KB per tag on a server that writes and seals, with room for up to 4 KB per tag at its peak, and 0.2 KB per tag for one that only answers queries, plus up to `--index-cache` (256 MB by default) as tags are queried.

Lossless tags also keep each reading not yet sealed in memory, about 20 to 40 bytes each: 10,000 lossless tags read every second, sealed every 600 s, hold about 120 to 240 MB of them. A tag stored to a bound keeps only the points its bound keeps.

These figures are the server process alone. Leave memory to spare for the operating system to cache recently read files: repeated queries over the same tags and ranges are then answered without reading the disk.

Queries add little: a tag's history is read from disk as it is asked for. An HTTP answer is built in memory before it is sent, so on a small server ask for long ranges in pages (`limit`) or with `/plot` and `/stats`; SQL answers are streamed.

## What to watch

[`GET /metrics`](server.md#monitoring) reports what this page estimates, so you can check the plan against the running server:

| Metric | Watch for |
|---|---|
| `vajradb_volume_free_bytes`, `vajradb_volume_size_bytes` | Free space on the data directory's volume: alert well before it runs out |
| `vajradb_archive_bytes{kind}` | The archive's size, by kind of file: its growth per day, against the disk plan |
| `vajradb_archive_summary_memory_bytes` | The memory the archive takes to find the readings stored, at most about `--index-cache` more than a few bytes per tag |
| `process_resident_memory_bytes` | The server's memory in all |
| `vajradb_snapshot_unsealed_readings` | Readings waiting for the next seal: the write-ahead log's size is about 24 bytes each |
| `vajradb_tags` | Tags defined |

`GET /server` gives the data directory's size and file counts too ([How the server runs](server.md#how-the-server-runs)).
