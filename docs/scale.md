# Scale

The aim is a million tags on one server (see design.md, "Planned: tag ids, a catalog database, ..."). This page records how VajraDB behaves at 10^4, 10^5 and 10^6 tags, so the limits are measured rather than guessed: before and after the catalog moved to a redb database, with tag ids in storage still to come.

## How it is measured

```sh
cargo test --release -p vajradb-server --test scale -- --ignored --nocapture
```

`crates/vajradb-server/tests/scale.rs`, ignored, so CI never runs it. `VAJRADB_SCALE_SIZES` picks the sizes (default `10000,100000,1000000`), `VAJRADB_SCALE_ONE_BY_ONE` the largest size at which tags are also defined one by one (default 10000), and `VAJRADB_SCALE_DIR` where the directories go (default the target directory; not a tmpfs, where syncing costs nothing).

For each size the test runs its own binary twice as a child process, so each phase's peak memory is its own:

- **build**, through the core library: define the tags, open the directory, write one batch with a reading for every tag and seal it, 64 times (once if a seal's data file is too large to be merged: the archive merges only files under 512 KiB), then one merge (`Archive::merging`, `apply`). Each tag is `plant/aAAA/uUU/tTT`, 100 tags to a unit and 100 units to an area, codec `swinging_door`, `dev` and `step` 0.01.
- **serve**, through the server's library over HTTP: open the directory as the server does (`Server::open`: catalog, archive, snapshot), then browse the root (`/browse?path=plant`, every tag beneath it) and one unit (100 tags), search for text in 1 tag in 10,000 and for text in none (`/tags?search=`, both a scan of every tag), one tag's `/recorded` and `/interpolated` over the 64 readings, and `/wide` over 100 tags spread across the catalog.

Times are wall-clock seconds for one run of each step. Memory is the process's VmRSS after the step and VmHWM (its peak so far), from `/proc/self/status`.

Machine: Intel Core Ultra 9 275HX (24 cores), 64 GB of memory, an NVMe SSD (Crucial P310) under btrfs, Linux 7.3 (Fedora 45), Rust 1.98.0, release build.

## The two runs

- **Before #210 (0.3)**, commit `ba329ef`: the catalog is `catalog.tsv`, held whole in memory, rewritten and synced on every change and parsed whole on open. There was no batch definition, so the test wrote the file whole, as a batch would ("(file)" below). One by one ran at 10^4 and, once, at 10^5.
- **After #210**, commit `1ba3788` with this test on it: the catalog is one redb file, `catalog.redb`, read from disk rather than held in memory; each definition is a transaction, and `Catalog::define_all` defines a batch in one; browsing a path is a range read over ordered names. Tags have ids in the catalog, but storage (log, snapshot, archive) still uses names. One by one ran at every size (`VAJRADB_SCALE_ONE_BY_ONE=1000000`). The archive, snapshot and query code are the same in both runs.

Steps that do not touch the catalog (seal, merge, the queries) differ between the runs only by noise, which is up to about 30% for one run of a step: the 10^4 seal took 2.2 s in one run and 1.6 s in another of the same archive code.

## Results

| Step | 10^4 before | 10^4 after | 10^5 before | 10^5 after | 10^6 before | 10^6 after |
|---|---|---|---|---|---|---|
| Define one by one | 37.7 s | 8.9 s | 1013 s | 96.7 s | not run (hours) | 923 s |
| Define in one batch | 0.001 s (file) | 0.019 s | 0.012 s (file) | 0.163 s | 0.073 s (file) | 1.63 s |
| Write one batch (a reading per tag) | 0.011 s | 0.025 s | 0.105 s | 0.285 s | 1.04 s | 3.10 s |
| Seal it | 2.24 s | 1.60 s | 21.3 s | 15.8 s | 156 s | 166 s |
| Seal file | 12 KiB | 12 KiB | 89 KiB | 89 KiB | 890 KiB | 890 KiB |
| Mean write over the seals | 0.006 s (64) | 0.004 s (64) | 0.092 s (64) | 0.035 s (64) | 1.04 s (1) | 3.10 s (1) |
| Mean seal | 2.22 s (64) | 1.63 s (64) | 17.7 s (64) | 16.2 s (64) | 156 s (1) | 166 s (1) |
| Summaries in memory before, after merge | 152, 2 MB | 152, 2 MB | 1521, 1307 MB | 1521, 1307 MB | 254 MB, no merge | 254 MB, no merge |
| Merge | 0.74 s | 0.52 s | 2.47 s | 2.40 s | nothing to merge | nothing to merge |
| Build peak memory | 325 MB | 326 MB | 2023 MB | 1997 MB | 2662 MB | 2460 MB |
| Open (`Server::open`) | 0.029 s | 0.031 s | 2.92 s | 2.86 s | 2.21 s | 3.53 s |
| Memory after open | 54 MB | 54 MB | 1780 MB | 1755 MB | 1876 MB | 1707 MB |
| Browse the root (every tag) | 0.0045 s | 0.0040 s | 0.022 s | 0.047 s | 0.163 s | 0.405 s |
| Browse a unit (100 tags) | 0.0004 s | 0.0002 s | 0.0021 s | 0.0006 s | 0.015 s | 0.0004 s |
| Search, some found | 0.0023 s | 0.0043 s | 0.016 s | 0.038 s | 0.160 s | 0.391 s |
| Search, none found | 0.0022 s | 0.0036 s | 0.016 s | 0.039 s | 0.151 s | 0.390 s |
| One tag, `/recorded` | 0.0030 s | 0.0014 s | 0.025 s | 0.020 s | 0.0021 s | 0.0057 s |
| One tag, `/interpolated` | 0.0017 s | 0.0011 s | 0.015 s | 0.015 s | 0.0015 s | 0.0008 s |
| `/wide`, 100 tags | 0.051 s | 0.042 s | 1.30 s | 1.43 s | 0.034 s | 0.030 s |
| Serve peak memory | 63 MB | 63 MB | 1787 MB | 1762 MB | 2183 MB | 2014 MB |

At 10^4 the archive holds 64 seals merged into one file; at 10^5, 64 seals of which the merge joined about 10 (a merge writes at most 2^20 rows); at 10^6, one seal. So the 10^5 and 10^6 columns of open and the queries do not hold the same history: 10^5 has 55 files per tag, 10^6 one.

## What #210 changed

- **Defining tags scales.** One by one costs about 0.9 ms a tag at every size (a synced transaction), down from a file rewrite that grew with the catalog: 10^5 in 97 s instead of 17 minutes, and 10^6 in 15 minutes where it would have taken hours. A batch is one transaction: 1.6 s for 10^6 tags.
- **Browsing a path is a range read.** A unit of 100 tags takes under 1 ms at any size, down from 15 ms at 10^6.
- **Scans of every tag got slower**: browsing the root of 10^6 tags (every tag is under it) and searching take 0.4 s, up from 0.16 s, since each tag's record is now read and decoded from the database rather than from memory, through a lookup by id per name (the `ponytail:` comment in `Catalog::tags_under` names this). Open at 10^6 takes 3.5 s, up from 2.2 s, for the same reason: it reads every tag to resume each one's last sealed point.
- **The first write to each tag got slower**: 3.1 s for 10^6 tags, up from 1.0 s. The snapshot reads a tag's settings from the catalog when it first sees the tag, now a database read rather than a map lookup; later writes do not (the mean over 64 writes at 10^5 is not slower).
- **Memory is lower by the catalog**: about 170 MB less after open at 10^6, as the catalog no longer lives in memory.
- **Sealing, merging, summaries and queries are unchanged**, as the archive and snapshot are.

## Sealing: estimating the smaller form (#213)

Sealing encoded each block alone in both its bounded and lossless forms to keep the smaller (`Archive::smaller`): timed around the seal's steps at 10^5 tags, 97% of the seal (41.7 s of 42.3 s on a loaded machine; reading the log back, building the blocks, writing the file and resetting each tag took 1.7 s together). Each encode is a whole file in the format, about 0.1 ms whatever the block's size. Now the archive estimates which form is smaller without encoding either (`Format::estimate`; docs/compression.md, "Which form of a block is smaller is estimated").

Measured back to back on the same machine, both built from this worktree (before: a copy of `40439f5`, after: the change on it), `VAJRADB_SCALE_SIZES=100000,1000000`, with other work possibly running on the machine:

| Step | 10^5 before | 10^5 after | 10^6 before | 10^6 after |
|---|---|---|---|---|
| Seal it | 17.1 s | 0.57 s | 168 s | 7.4 s |
| Seal file | 89 KiB | 89 KiB | 890 KiB | 890 KiB |
| Mean seal | 16.9 s (64) | 0.56 s (64) | 168 s (1) | 7.4 s (1) |

The seal files are the same size: every block took the same form. The target was a seal of 10^6 tags in seconds rather than minutes; it is 7.4 s, about 7 µs a tag, 30 times faster at 10^5 and 23 times at 10^6. The other steps are unchanged within noise.

## Where the limits are (after #210)

- **Sealing was the first wall; after #213 it takes seconds.** A seal cost about 155–220 µs per tag that has new points, whatever the number of points: 156–168 s for 10^6 tags with one reading each, most of it `Archive::smaller` encoding each block alone twice. With the smaller form estimated it is about 6–7 µs a tag: 0.57 s at 10^5, 7.4 s at 10^6. The seal still holds the store's lock throughout, so writes and queries wait those seconds once per seal interval (10 minutes by default); what is left is reading the log back for the lossless forms, building the blocks, writing one file, and reading each tag's settings from the catalog to reset it. Preparing the seal's file without the lock, as compaction does, is the next step if those seconds matter.
- **Memory grows with tags times seals until merged.** Each block's summary in memory is about 240 bytes with its tag name. 64 seals of 10^5 tags held 1.5 GB of summaries, and one merge (capped at 2^20 rows) reclaimed only 15% of it; the server merges again after each seal, so a running server catches up over several seals. At 10^6 tags a seal's file (890 KiB) is above the 512 KiB merge threshold, so files are never merged and summaries grow by about 250 MB per seal: about 36 GB a day at the default interval. The threshold should follow the number of blocks, not only bytes; tag ids in storage (#211) shrink each summary.
- **Open reads the summaries and every tag.** About 3 s and 1.7 GB at 10^5 and 10^6: mostly summaries at 10^5, and per-tag state in the snapshot at 10^6 (about 1.4 KB a tag beyond the summaries). Ids instead of names in storage is the planned reduction.
- **Scans of every tag take 0.4 s at 10^6.** Browsing a deep path is fast; browsing near the root and searching walk every tag under the path. That is fine for an interactive page; one table keyed by name, or counting a path's children without decoding each record, is the fix if it matters.
- **Queries depend on files per tag, not tags.** One tag's query and `/wide` over 100 tags take milliseconds with one file per tag, at any number of tags; with 55 unmerged files per tag (10^5) `/wide` took 1.3–1.4 s. Merging keeps queries fast.
- **Writes scale linearly**: 1–3 µs per reading in one batch, the first write to a tag the dearer.
