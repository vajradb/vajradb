# Sizing disk and memory

How much disk and memory a server needs depends on how many tags it keeps, how often they change, and how tightly each is stored. This page gives figures to plan with, how to measure them on your own data, and what to watch once the server runs. The disk examples were measured with VajraDB 0.6 and the memory figures with the public benchmark on 0.7.4 and 0.7.5 ([vajradb-benchmarks](https://github.com/vajradb/vajradb-benchmarks), where its [results](https://github.com/vajradb/vajradb-benchmarks/blob/main/RESULTS.md) say how to repeat each run); treat them as a starting point, not a promise.

## Disk

A tag's disk per year is roughly

```text
readings per year × bytes per reading
```

where bytes per reading depends on the tag's [error bound](tags.md#the-error-bound) and on how noisy its values are: a tag stored to a bound keeps only the points it needs and stores them compactly, so a reading often costs a small fraction of a byte; a lossless tag keeps every reading exactly. A reading a second is 31.5 million readings a year.

### Worked examples

Measured on disk: the one-second rows over a week of a thousand such tags, loaded both through a server and with `vajradb-cli import --dir`, each row the larger of the two (the [benchmark's results](https://github.com/vajradb/vajradb-benchmarks/blob/main/results/0.7.7/README.md#disk-per-tag-2026-12-20) give both, and how to repeat them):

| Tag | Readings | Stored | Bytes per reading | Disk per tag per day | Per year |
|---|---|---|---|---|---|
| A temperature read every second, two decimals, noise about 0.05 | 86,400 a day | `swinging_door`, `dev` 0.2 (as `suggest` proposes) | 0.015 | 1.3 KB | 0.5 MB |
| The same tag | 86,400 a day | `lossless` | 1.14 | 98 KB | 36 MB |
| A tank level read every minute, one decimal | 1,440 a day | `swinging_door`, `dev` 1 | under 0.6 | under 1 KB | under 0.3 MB |

So 10,000 such one-second tags at that bound need about 5 GB a year, and losslessly about 360 GB.

The cost of a reading stays where it settles as the history grows: at the benchmark's plant rates a million tags took 8.9 GB after a week and 39 GB after a month, 0.37 bytes a reading both times ([the month](https://github.com/vajradb/vajradb-benchmarks/blob/main/results/0.9.0/README.md#a-month-of-106-tags-on-a-rented-server-2026-12-23)).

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
| 1,000,000, a week (8 virtual cores, SSD) | 2.0 / 3.3 GB | 74 MB | 114 MB |
| 1,000,000, a week (24 cores, data in memory) | 1.5 / 3.6 GB | 74 MB | — |
| 1,000,000, a month (8 virtual cores, SSD) | 2.0 / 3.0 GB | 80 MB | 322 MB |
| 10,000,000, a week (16 virtual cores, SSD) | 9.0 / 16.8 GB | 377 MB | 402 MB |

The week at a million tags, 2.42 × 10^10 readings written at 40 times real time (about 6.6 × 10^9 points stored, an estimate at the week of 10 million tags' 3.7 readings a point: these runs did not count them), ran twice: on a rented server with 8 virtual cores and its own SSD, and on a 24-core machine with the data directory in memory (tmpfs), where disk speed plays no part and the server averaged 1.5 GB instead of 2.0. On the 24-core machine the server held 0.4 to 1.0 GB through the first half of the week and 0.7 to 2.5 GB through the second, and its peaks came as seals ran, highest in the second half; that run has no figure after queries. The benchmark's [results](https://github.com/vajradb/vajradb-benchmarks/blob/main/RESULTS.md#machines) list each machine in full. The month at a million tags, 1.07 × 10^11 readings written at 40 times real time and stored as 2.9 × 10^10 points, ran on the same rented server as the week: it averaged 2.0 GB, and its peak stayed at 2.9 to 3.0 GB from its first days to its last ([the month](https://github.com/vajradb/vajradb-benchmarks/blob/main/results/0.10.3/README.md#a-month-of-106-tags-on-a-rented-server-2026-12-24)). The week at 10 million tags ran on a rented server with 16 virtual cores and 64 GB: between seals the server held 2.0 to 2.8 GB, and its peaks, up to 16.8 GB, came as seals ran.

Plan for about 2 KB per tag on a server that writes and seals, with room for up to 3.5 KB per tag at its peak (at a million tags the peak was 3.3 GB over a week and 3.0 GB over a month, level through the month; longer has not been measured), and 0.2 KB per tag for one that only answers queries, plus up to `--index-cache` (256 MB by default) as tags are queried. At 10 million tags the server needed less per tag, about 0.9 KB on average and 1.7 KB at its peak; the plan above leaves that room.

### Throughput

Measured with the same benchmark over the week of 10 million tags, on the server with 16 virtual cores and its own SSD: the week's readings, 2.42 × 10^11, stored as 6.59 × 10^10 points (3.7 readings a point), were written at twice their real-time rate, a week of readings in half a week, and the server took them in and stored them, each within its tag's bound, at about 800,000 readings a second, sustained, with no seal longer than its interval. While writing it took readings in over HTTP at 3.8 million a second, using 3 of its 16 cores. Every reading checked afterwards (58.8 million) was within its tag's bound.

The two rates measure different things. 3.8 million a second is how fast the server accepts readings over HTTP while they are sent, as for a burst or a backfill. 800,000 a second is readings taken in and stored, averaged over the whole week, and it is the rate the benchmark sent at, not the server's limit: its seals took about 95 s of each 300 s interval, storing about 2.5 million readings a second, so it could have kept up with more. The limit has not been measured.

### Larger servers: an estimate

On the same server, 16 virtual cores and 64 GB, about 30 million tags is the estimated limit, set by memory at a seal's peak (about 50 GB). This is extrapolated from the week of 10 million tags, not measured. At the benchmark's rates (a reading every 25 seconds a tag on average, about 1.3 KB of disk a tag a day):

| | 10 million tags (the week measured) | 30 million tags (estimated limit) |
|---|---|---|
| A day | 3.5 × 10^10 readings, 13 GB | 1.0 × 10^11 readings, 38 GB |
| A week | 2.4 × 10^11 readings, 89 GB | 7.3 × 10^11 readings, 267 GB |
| A year | 1.3 × 10^13 readings, 4.6 TB | 3.8 × 10^13 readings, 13.9 TB |
| 26 trillion readings (about 9.6 TB, 11 TB with room) | about 2 years 1 month | about 8 months |

These are the readings alone: add the catalog (about 230 bytes a tag) and the room under Disk above.

Throughput at 30 million tags, also estimated: at those rates they send about 1.2 million readings a second, which the server should keep up with in real time, its seals busy about half the time (a seal stored 240 million readings in 95 s in the week of 10 million tags). It took readings in at 3.8 million a second in that week, using 3 of its 16 cores, and should take them in at about that rate with 30 million tags too.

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
