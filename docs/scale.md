# Scale

The aim is a million tags on one server (see design.md, "Planned: tag ids, a catalog database, ..."). This page records how VajraDB behaves at 10^4, 10^5 and 10^6 tags, so the limits are measured rather than guessed. These are the numbers **before** the catalog moves to a database and tags get ids; the same run after those changes goes next to them.

## How it is measured

```sh
cargo test --release -p vajradb-server --test scale -- --ignored --nocapture
```

`crates/vajradb-server/tests/scale.rs`, ignored, so CI never runs it. `VAJRADB_SCALE_SIZES` picks the sizes (default `10000,100000,1000000`), `VAJRADB_SCALE_ONE_BY_ONE` the largest size at which tags are defined one by one (default 10000), and `VAJRADB_SCALE_DIR` where the directories go (default the target directory; not a tmpfs, where syncing costs nothing).

For each size the test runs its own binary twice as a child process, so each phase's peak memory is its own:

- **build**, through the core library: define the tags, open the directory (empty), write one batch with a reading for every tag and seal it, 64 times (once if a seal's data file is too large to be merged: the archive merges only files under 512 KiB), then one merge (`Archive::merging`, `apply`). Each tag is `plant/aAAA/uUU/tTT`, 100 tags to a unit and 100 units to an area, codec `swinging_door`, `dev` and `step` 0.01.
- **serve**, through the server's library over HTTP: open the directory as the server does (`Server::open`: catalog, archive, snapshot), then browse the root (`/browse?path=plant`) and one unit (100 tags), search for text in 1 tag in 10,000 and for text in none (`/tags?search=`, both a scan of every tag), one tag's `/recorded` and `/interpolated` over the 64 readings, and `/wide` over 100 tags spread across the catalog.

Times are wall-clock seconds for one run of each step. Memory is the process's VmRSS after the step and VmHWM (its peak so far), from `/proc/self/status`.

There is no batch definition today: `Catalog::define` rewrites and syncs `catalog.tsv` on every change. So the test writes the catalog file whole, as a batch would ("define, file written whole" below), and defines one by one apart, at 10^4 by default; 10^5 was run once with `VAJRADB_SCALE_ONE_BY_ONE=100000`.

Machine: Intel Core Ultra 9 275HX (24 cores), 64 GB of memory, an NVMe SSD (Crucial P310) under btrfs, Linux 7.3 (Fedora 45), Rust 1.98.0, release build, commit `ba329ef` (0.3.0).

## Results

| Step | 10^4 tags | 10^5 tags | 10^6 tags |
|---|---|---|---|
| Define one by one | 37.7 s | 1013 s | not run (hours) |
| Define, file written whole | 0.001 s | 0.012 s | 0.073 s |
| Write one batch (a reading per tag) | 0.011 s | 0.105 s | 1.04 s |
| Seal it | 2.24 s | 21.3 s | 156 s |
| Seal file | 12 KiB | 89 KiB | 890 KiB |
| Mean write, mean seal over the seals | 0.006 s, 2.22 s (64) | 0.092 s, 17.7 s (64) | 1.04 s, 156 s (1) |
| Summaries in memory before, after merge | 152 MB, 2 MB | 1521 MB, 1307 MB | 254 MB (no merge) |
| Merge | 0.74 s | 2.47 s | nothing to merge |
| Build peak memory | 325 MB | 2023 MB | 2662 MB |
| Open (`Server::open`) | 0.029 s | 2.92 s | 2.21 s |
| Memory after open | 54 MB | 1780 MB | 1876 MB |
| Browse the root | 0.0045 s | 0.022 s | 0.163 s |
| Browse a unit (100 tags) | 0.0004 s | 0.0021 s | 0.015 s |
| Search, some found | 0.0023 s | 0.016 s | 0.160 s |
| Search, none found | 0.0022 s | 0.016 s | 0.151 s |
| One tag, `/recorded` | 0.0030 s | 0.025 s | 0.0021 s |
| One tag, `/interpolated` | 0.0017 s | 0.015 s | 0.0015 s |
| `/wide`, 100 tags | 0.051 s | 1.30 s | 0.034 s |
| Serve peak memory | 63 MB | 1787 MB | 2183 MB |

At 10^4 the archive holds 64 seals merged into one file; at 10^5, 64 seals of which the merge joined about 10 (a merge writes at most 2^20 rows); at 10^6, one seal. So the 10^5 and 10^6 rows of open and the queries are not the same history: 10^5 has 64 files per tag, 10^6 has one.

## Where the limits are

- **Sealing is the first wall.** A seal costs about 155–220 µs per tag that has new points, whatever the number of points: 156 s for 10^6 tags with one reading each. Most of it is `Archive::smaller`, which encodes each block alone twice (bounded and lossless) in the file format to keep the smaller. The seal holds the store's lock, so writes and queries wait for it, and at 10^6 tags it takes a quarter of the default 10-minute seal interval. Estimating the smaller form from point counts, or encoding all blocks in one pass, is the fix to measure.
- **Defining tags one by one does not scale.** Each definition rewrites and syncs the whole catalog file: 38 s for 10^4 tags (3.8 ms each, mostly syncing), 17 minutes for 10^5 (10 ms each, as the file grows), so 10^6 would take hours and was not run. This is what the catalog database (a batch is one transaction) is for.
- **Memory grows with tags times seals until merged.** Each block's summary in memory is about 240 bytes with its tag name. 64 seals of 10^5 tags held 1.5 GB of summaries, and one merge (capped at 2^20 rows) reclaimed only 15% of it; the server merges again after each seal, so a running server catches up over several seals. At 10^6 tags a seal's file (890 KiB) is above the 512 KiB merge threshold, so files are never merged and summaries grow by about 250 MB per seal: about 36 GB a day at the default interval. The threshold should follow the number of blocks, not only bytes; tag ids shrink each summary.
- **Open is reading the summaries.** 2–3 s and about 1.8 GB at 10^5 and 10^6, almost all of it summaries (10^5) or per-tag state in the snapshot and catalog (10^6, about 1.6 KB a tag). Ids instead of names in both is the planned reduction.
- **Browsing and search are scans, and fast enough.** 0.15–0.16 s at 10^6 for the root or a search, 15 ms for a unit: every call walks every tag under the path. A range read over ordered names (the catalog database) makes browsing a unit independent of the catalog's size; search stays a scan until it is too slow.
- **Queries depend on files per tag, not tags.** One tag's query and `/wide` over 100 tags take milliseconds with one file per tag, at any number of tags; with 55 unmerged files per tag (10^5) `/wide` took 1.3 s. Merging keeps queries fast.
- **Writes scale linearly**: about 1 µs per reading in one batch, 1 s for 10^6.
