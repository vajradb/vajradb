# Compression

What the `codec` module does today, the guarantee it gives, and the questions still open.

## Continuous tags: swinging door with a strict bound

`codec::swinging_door(points, dev, step)` keeps only the points needed so that linear interpolation between kept points is within `dev` of every input value.

Classic swinging door stores the raw value at the point where the doors close. The line to that point can miss earlier points by up to 3 × `dev`, so the bound does not strictly hold. VajraDB stores each point on a line that passes inside every point's error band in its segment, which keeps the bound. This is the **Swing filter** (Elmeleegy et al., [VLDB 2009](https://www.cs.purdue.edu/homes/ake/pub/online_vldb09.pdf)); VajraDB takes the middle slope between the doors where the paper minimises squared error.

The Swing filter is a baseline, not the end point. Its segments must connect, which costs points: the same paper's Slide filter, whose segments need not connect, compresses up to 2x better, and later methods go further (see Next). A 2026 preprint also reports that the Swing filter degrades on rough input, which fits the low ratios at small `dev` below. The cost is that stored values are not the raw readings; each is within `dev` of its raw reading. Tags that need actual readings will use lossless mode (see Decisions).

## Step tags: deadband

`codec::deadband(points, dev, step)` is for setpoints and states, read back by holding each stored value until the next one (`codec::hold`). It stores a point when the value moves more than `dev` from the last stored value, so every reading is within `dev` of the held value.

## Snapping to a grid

Both codecs round stored values to multiples of a per-tag `step` (0 turns snapping off), so the file format can store them as whole numbers `value / step` and pack them as integers. Sim-Piece (VLDB 2023) quantizes segment starts to multiples of the error bound for the same reason.

- `codec::default_step(dev)` is the largest power of ten no bigger than `dev / 4`; for example, dev 0.5 gives 0.1. A tag can set its own step, such as the sensor's resolution, anywhere from 0 to 2 × `dev`.
- Swinging door runs its doors with `dev − step/2`. Each segment starts at an exact stored point and only its end moves when snapped, by at most `step/2`, so the total error stays within `dev`.
- Deadband needs no adjustment: snapping a kept point moves it by at most `step/2`, which is within `dev`.

The tests check the bound for both codecs at steps of 0, the default and 2 × `dev`, and that every stored value lies on the grid.

## Current numbers

`cargo run --release --example ratio` compresses 100,000 points of a noisy sine (noise ±0.1) at the default step. Bytes per point is the file size over the number of **input** points, so it compares directly with lossless figures such as Gorilla's ~1.37 bytes per point.

| dev | step | swinging door | ratio | Vortex B/pt | Parquet B/pt | deadband | ratio |
|---|---|---|---|---|---|---|---|
| lossless | – | 100,000 | 1.0x | 5.725 | 13.044 | | |
| 0.01 | 0.001 | 86,941 | 1.2x | 1.043 | 5.825 | 91,239 | 1.1x |
| 0.05 | 0.01 | 51,667 | 1.9x | 0.527 | 3.064 | 57,962 | 1.7x |
| 0.1 | 0.01 | 21,126 | 4.7x | 0.297 | 1.135 | 26,740 | 3.7x |
| 0.2 | 0.01 | 4,474 | 22.4x | 0.106 | 0.271 | 8,850 | 11.3x |
| 0.5 | 0.1 | 1,233 | 81.1x | 0.050 | 0.073 | 3,919 | 25.5x |
| 1.0 | 0.1 | 717 | 139.5x | 0.043 | 0.050 | 1,973 | 50.7x |

What they show:
- **Snapping to a grid pays off more than dropping points at tight bounds.** At dev 0.01 the door keeps 87% of the points, but storing them as whole grid steps still brings Vortex from 5.7 to 1.0 bytes per point.
- **Vortex's compact preset beats Parquet with zstd** at every bound, by up to 5.6x. With Vortex's default preset (FastLanes bit-packing, no Pco), Vortex was 1.06 bytes per point at dev 0.1 and lost to Parquet at dev 0.2 and above.
- **The lossless row is a worst case.** The synthetic values carry random noise in every bit of the mantissa, so nothing compresses them much. Real sensor values have a few decimal digits and should do far better (ALP and Pco target exactly that).
- **Fixed cost per file:** an empty Vortex file is about 1.6 KB, an empty Parquet file about 0.35 KB. At these sizes that is over a third of the smallest Vortex output (dev 1.0), so a file should hold many points or many tags.

These are on synthetic data and say little about real plants. A sine is a continuous signal, so the deadband column only shows what it would cost to treat it as a step tag.

## Decisions

- **Stored values are whole numbers on a per-tag grid**, not arbitrary floats. Values on this path skip ALP, the decimal-aware float encoder; ALP is only for lossless tags.
- **Encodings come from the file format.** Kept points are written as Arrow batches to Vortex files (Parquet as fallback). VajraDB does not hand-write integer or float encoders.
- **Vortex uses its compact preset**, which encodes numbers with Pco (pcodec) and binary with zstd. It is several times smaller than Vortex's default preset on this data (see Current numbers), at some cost in decoding speed; for stored historian data, size matters more. Revisit if query latency suffers. The `file` module does this: values go in as whole numbers of grid steps (Int64), or as raw Float64 when the step is 0, and come back exactly.
- **Step tags use deadband**, not swinging door.
- **Raw values come from lossless mode, not classic swinging door.** Each tag is either `bounded` (the default) or `lossless`. A lossless tag skips the error-bounded stage and goes straight to lossless encoding. Classic swinging door is not offered: it stores real readings but breaks the bound. *(Not built yet.)*

## Open questions

1. **End-to-end bound.** Exception reporting at the collector also drops readings, so the archive's bound holds against what it receives, not what the sensor read. Proposal: turn exception reporting off by default in VajraDB's collectors. Where a tag uses it, the collector also sends the reading just before each value change, so the combined error is at most the exception deviation plus the compression deviation, with a test for that.
2. **Quality.** `Point` is `(i64, f64)`; quality codes are not carried yet. Proposal: never interpolate across a quality change. The caller runs the codec separately on each stretch of equal quality, and quality goes in its own run-length column in the block format.

## Next

1. Measure on public datasets used in the literature (the UCR archive and the datasets in Matt et al.), then on real plant data.
2. A codec whose segments need not connect (Slide filter or optimal streaming PLA), compared with the Swing filter in bytes per point.
3. If it pays off, merge similar segments (Sim-Piece, Mix-Piece).
4. Compare with TimescaleDB (configured as in [design.md](design.md)), IoTDB, ModelarDB and published PI figures on the same data, at the same error bound.
