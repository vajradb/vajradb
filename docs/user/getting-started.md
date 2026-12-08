# Getting started

VajraDB has no installer or release yet. You can build it, run the historian server, and measure how small it stores your own data with the [command-line tool](cli.md).

## Build

You need a recent stable Rust toolchain ([rustup.rs](https://rustup.rs)).

```sh
git clone https://github.com/vajradb/vajradb
cd vajradb
cargo test
```

## Run the server

```sh
cargo run --release -p vajradb-server
```

See [Running the server](server.md) for adding tags, writing readings and querying them.

## Measure compression on your data

Export one tag's history to a CSV file with one reading per line, either `timestamp,value` (integer timestamps, in any unit, strictly increasing) or just `value`. A header line is skipped, and commas, semicolons or tabs all work as separators.

```sh
cargo run --release -p vajradb-cli -- bench my-tag.csv
```

The output lists, for error bounds from 0.1% to 5% of the series' value range, how many points each codec keeps and the size on disk in bytes per input point:

```text
my-tag.csv: 50000 points, value range 10.340000000000002
       dev      step      door    B/pt       pla    B/pt  deadband    B/pt  parquet
  lossless         -     50000   0.682                                        5.049
    0.0103     0.001     42268   0.738     43858   0.786     41724   0.650    5.082
    0.0517      0.01     21066   0.470     18744   0.426     21948   0.435    2.201
...
```

- **dev**: the error bound for that row, in the tag's units.
- **door**, **pla**, **deadband**: points kept by each codec (see [Tags and compression](tags.md)).
- **B/pt**: bytes per input point in a Vortex file. For comparison, the well-known Gorilla encoding stores about 1.37 bytes per point losslessly.
- **lossless**: storing every reading exactly.

The run also checks that every codec stays within its bound on every reading, and that lossless storage gives back every value bit for bit; it stops with an error if not.

## Compare with published results

`scripts/public-datasets.sh` downloads eight public time series used in the compression literature and runs the same measurement on each. Results are in the [compression](../compression.md) chapter.
