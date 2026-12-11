# Compression

What the `codec` module does today, the guarantee it gives, and the questions still open.

Every codec is streaming (`SwingingDoor`, `Pla`, `Deadband`): `push` takes one point and appends any point that is now final, and `finish` ends a block. The functions named below run one over a slice. A codec never revises a point it has emitted, so the snapshot can log and serve them at once.

## Continuous tags: swinging door with a strict bound

`codec::swinging_door(points, dev, step)` keeps only the points needed so that linear interpolation between kept points is within `dev` of every input value.

Classic swinging door stores the raw value at the point where the doors close. The line to that point can miss earlier points by up to 3 × `dev`, so the bound does not strictly hold. VajraDB stores each point on a line that passes inside every point's error band in its segment, which keeps the bound. This is the **Swing filter** (Elmeleegy et al., [VLDB 2009](https://www.cs.purdue.edu/homes/ake/pub/online_vldb09.pdf)); VajraDB takes the middle slope between the doors where the paper minimises squared error.

The Swing filter is a baseline, not the end point. Its segments must connect, which costs points; `pla` below drops that constraint, and later methods go further (see Next). A 2026 preprint also reports that the Swing filter degrades on rough input, which fits the low ratios at small `dev` below. The cost is that stored values are not the raw readings; each is within `dev` of its raw reading. Tags that need actual readings will use lossless mode (see Decisions).

## Continuous tags: segments that need not connect

`codec::pla(points, dev, step)` fits the fewest straight segments that each pass within `dev` of every point they cover (O'Rourke 1981; the optimal streaming PLA of Luo and Yi, ICDE 2015; the Slide filter of the same VLDB 2009 paper is a near-optimal version). For each segment it keeps the set of feasible lines as a small convex polygon of (slope, start value), clips it with each new point's error band, and ends the segment when the polygon would become empty. It fits with `dev − step/2` and snaps both ends, as swinging door does.

Each segment is stored as its two end points. Between segments the reader interpolates from one segment's last sample to the next one's first, where there are no samples to bound, so `codec::interpolate` reads `pla` output exactly as it reads swinging door's, and the file layout is the same.

Fewer segments cost two points each. Where segments are short, at tight bounds or on rough data, that makes `pla` up to 6% larger than swinging door; at loose bounds and on smooth or slowly varying data it is up to 2.7x smaller (see the numbers below).

## Step tags: deadband

`codec::deadband(points, dev, step)` is for setpoints and states, read back by holding each stored value until the next one (`codec::hold`). It stores a point when the value moves more than `dev` from the last stored value, so every reading is within `dev` of the held value.

## Maximum time between stored points

Each codec also takes `max_gap` (`SwingingDoor::new(dev, step).max_gap(g)`, likewise `Pla` and `Deadband`; 0, the default, is none). When a reading arrives more than `max_gap` after the last stored point, and the reading before it is not stored, the codec stores a point at that earlier reading first:

- **Swinging door** ends its segment there, as when the doors close: the point lies on a line inside every band of the segment, and the next segment starts from it.
- **`pla`** ends its segment there and starts a new one at the arriving reading, as when the polygon would empty. That costs two points per segment.
- **Deadband** stores its held value again at that reading. What `hold` reads back is unchanged.

Each of these is a point the codec could already store, so the bound is untouched; the tests run the bound checks with and without a maximum. What it guarantees: a gap between stored points is longer than `max_gap` only when the input has no reading inside it. That is the one sensible meaning when the input itself is silent for longer: inventing a point inside an outage would claim a value nobody read. A Bad stretch is not run through a codec (see Quality), so it still stores only its first point and its status changes; it reads as Bad throughout. With 0 the output is the same as before (the benchmark is unchanged).

## Snapping to a grid

All three codecs round stored values to multiples of a per-tag `step` (0 turns snapping off), so the file format can store them as whole numbers `value / step` and pack them as integers. Sim-Piece (VLDB 2023) quantizes segment starts to multiples of the error bound for the same reason.

- `codec::default_step(dev)` is the largest power of ten no bigger than `dev / 4`; for example, dev 0.5 gives 0.1. A tag can set its own step, such as the sensor's resolution, anywhere from 0 to 2 × `dev`.
- Swinging door runs its doors with `dev − step/2`. Each segment starts at an exact stored point and only its end moves when snapped, by at most `step/2`, so the total error stays within `dev`.
- Deadband needs no adjustment: snapping a kept point moves it by at most `step/2`, which is within `dev`.

The tests check the bound for both codecs at steps of 0, the default and 2 × `dev`, and that every stored value lies on the grid.

## Current numbers

`cargo run --release -p vajradb-cli -- bench` compresses 100,000 points of a noisy sine (noise ±0.1) at the default step. Bytes per point is the file size over the number of **input** points, so it compares directly with lossless figures such as Gorilla's ~1.37 bytes per point.

| dev | step | swinging door | B/pt | pla | B/pt | deadband | B/pt | Parquet B/pt (door) |
|---|---|---|---|---|---|---|---|---|
| lossless | – | 100,000 | 5.725 | | | | | 13.044 |
| 0.01 | 0.001 | 86,941 | 1.043 | 90,090 | 1.061 | 91,239 | 1.049 | 5.825 |
| 0.05 | 0.01 | 51,667 | 0.527 | 49,810 | 0.507 | 57,962 | 0.510 | 3.064 |
| 0.1 | 0.01 | 21,126 | 0.297 | 5,794 | 0.111 | 26,740 | 0.289 | 1.135 |
| 0.2 | 0.01 | 4,474 | 0.106 | 1,140 | 0.049 | 8,850 | 0.127 | 0.271 |
| 0.5 | 0.1 | 1,233 | 0.050 | 638 | 0.037 | 3,919 | 0.062 | 0.073 |
| 1.0 | 0.1 | 717 | 0.043 | 426 | 0.034 | 1,973 | 0.047 | 0.050 |

B/pt is Vortex bytes per input point. The example also checks that every input is within `dev` of what each codec stores, and stops if not.

What they show:
- **`pla` is 2.7x smaller than swinging door at dev 0.1**, where the noise band is about the noise width and connected segments keep breaking; at dev 0.01 it is slightly larger.
- **Snapping to a grid pays off more than dropping points at tight bounds.** At dev 0.01 the door keeps 87% of the points, but storing them as whole grid steps still brings Vortex from 5.7 to 1.0 bytes per point.
- **Vortex's compact preset beats Parquet with zstd** at every bound, by up to 5.6x. With Vortex's default preset (FastLanes bit-packing, no Pco), Vortex was 1.06 bytes per point at dev 0.1 and lost to Parquet at dev 0.2 and above.
- **The lossless row is a worst case.** The synthetic values carry random noise in every bit of the mantissa, so nothing compresses them much. Real sensor values have a few decimal digits and do far better (see Public datasets and Lossless storage).
- **Fixed cost per file:** an empty Vortex file is about 1.6 KB, an empty Parquet file about 0.35 KB. At these sizes that is over a third of the smallest Vortex output (dev 1.0), so a file should hold many points or many tags.

These are on synthetic data and say little about real plants. A sine is a continuous signal, so the deadband column only shows what it would cost to treat it as a step tag.

## Public datasets

`scripts/public-datasets.sh` runs the same example on the series Sim-Piece and Mix-Piece are evaluated on: five from the UCR archive (Cricket, FaceFour, Lightning, MoteStrain, Wafer) and three sensor series (WindSpeed, WindDirection, Pressure). Deviations are fractions of each series' value range, as in those papers. Vortex bytes per input point at the default step, swinging door / `pla`; every run also checks the bound on every point:

| dataset | points | lossless | 0.1% | 0.5% | 1% | 2% | 5% |
|---|---|---|---|---|---|---|---|
| Cricket | 702,000 | 3.524 | 1.035 / 1.068 | 0.455 / 0.438 | 0.300 / 0.270 | 0.150 / 0.126 | 0.074 / 0.054 |
| FaceFour | 39,200 | 2.268 | 0.959 / 0.971 | 0.720 / 0.721 | 0.623 / 0.615 | 0.458 / 0.445 | 0.216 / 0.217 |
| Lightning | 122,694 | 3.183 | 0.859 / 0.867 | 0.380 / 0.349 | 0.258 / 0.225 | 0.135 / 0.111 | 0.066 / 0.052 |
| MoteStrain | 106,848 | 3.427 | 0.885 / 0.925 | 0.424 / 0.437 | 0.316 / 0.336 | 0.245 / 0.252 | 0.138 / 0.125 |
| Wafer | 1,088,928 | 1.352 | 0.333 / 0.320 | 0.166 / 0.159 | 0.135 / 0.136 | 0.114 / 0.118 | 0.073 / 0.065 |
| WindSpeed | 4,119,081 | 0.955 | **0.965** / **1.003** | 0.790 / 0.814 | 0.639 / 0.640 | 0.336 / 0.303 | 0.144 / 0.078 |
| WindDirection | 1,169,510 | 1.603 | 1.555 / 1.571 | 1.053 / 1.076 | 0.938 / 0.958 | 0.534 / 0.517 | 0.336 / 0.282 |
| Pressure | 12,098,677 | 0.188 | 0.075 / 0.048 | 0.015 / 0.007 | 0.008 / 0.003 | 0.005 / 0.001 | 0.001 / 0.001 |

What they show:
- **Bounded storage wins on the UCR series**, by 2.4x to 4.1x at 0.1% of the range and 10x to 48x at 5% (swinging door). Their values are 32-bit floats printed with 12 to 14 decimals, so lossless storage has little to work with.
- **Neither line codec wins everywhere.** `pla` is smaller at 5% on six series (up to 1.8x on WindSpeed) and on Pressure up to 2%, by 1.5x or more; swinging door is smaller at 0.1% on six series, by up to 5%, and up to 6% at 1% (MoteStrain).
- **On the wind series it barely wins, or loses, at tight bounds.** WindSpeed has two decimals: at 0.1% the default step (0.001) is finer than its resolution (0.01), and the bounded file is larger than the lossless one. WindDirection is rough enough that the door keeps 93% of its points. Both are cases for picking the smaller of bounded and lossless storage per block (see Decisions).
- **Deadband sometimes keeps fewer points than swinging door**: on Pressure, which moves in steps, at every bound, on FaceFour up to 1% and on Wafer from 0.5% up. Both readers meet the bound, so a block could also use whichever codec is smaller.
- **Timestamps here are regular** (0, 1, 2, ...), which flatters the lossless rows: real plant timestamps are irregular, so these lossless figures are a best case.

Sim-Piece and Mix-Piece on the same files and bounds are not measured yet. Their benchmark reports ratios against 8 bytes per point, so bytes per point is 8 divided by their ratio.

## Lossless storage

Values stored without a grid (step 0, as for lossless tags) are kept exactly. `file::to_batch` finds the fewest decimals `d` such that every value comes back bit for bit as the whole number `round(v × 10^d)` divided by `10^d`, and stores those whole numbers as Int64 with `d` in a constant column; when no `d` up to 15 works (noise in every bit, NaN, −0.0), it stores the raw Float64. Vortex then packs the whole numbers with Pco. Vortex bytes per point, lossless, with timestamps:

| dataset | decimals | Float64 | whole numbers |
|---|---|---|---|
| Pressure | 5 | 0.359 | 0.188 |
| Wafer | 12 | 1.854 | 1.352 |
| FaceFour | 12 | 2.622 | 2.268 |
| Cricket | 13 | 3.928 | 3.524 |
| Lightning | 14 | 3.470 | 3.183 |
| MoteStrain | 13 | 3.632 | 3.427 |
| WindSpeed, WindDirection, 2-decimal sensor series | 2 | 0.955, 1.604, 0.683 | 0.955, 1.603, 0.682 |

Vortex's own decimal float encoder, ALP, does worse on this data: with Pco for floats excluded so that ALP is chosen, Pressure is 0.398 and Lightning 4.185. The benchmark checks the round trip bit for bit on every file it reads.

## Decisions

- **Stored values are whole numbers**: on the per-tag grid for bounded tags, and at the data's own decimals for lossless ones (falling back to raw floats when there are none). VajraDB does this scaling itself, in a few lines, because it beats both Pco on raw floats and Vortex's ALP (see Lossless storage).
- **Encodings come from the file format.** Kept points are written as Arrow batches to Vortex files (Parquet as fallback). Beyond scaling values to whole numbers, VajraDB does not hand-write integer or float encoders.
- **Vortex uses its compact preset**, which encodes numbers with Pco (pcodec) and binary with zstd. It is several times smaller than Vortex's default preset on this data (see Current numbers), at some cost in decoding speed; for stored historian data, size matters more. Revisit if query latency suffers. The `file` module does this: values go in as whole numbers of grid steps (Int64), or as raw Float64 when the step is 0, and come back exactly.
- **Step tags use deadband**, not swinging door.
- **A block is stored losslessly when that is smaller than its bounded form.** At bounds close to the data's own resolution there is little to drop, and the kept points' irregular timestamps cost more than the raw, regular ones. Measured with `dev` at 0.1% of the range: on WindSpeed (resolution 0.01) the kept values take 0.905 bytes per point against 0.954 raw, but their timestamps take 0.060 against 0.002, so the bounded block is larger; the 2-decimal sensor series in the same position is 0.738 against 0.682. Sealing forms both and keeps the one estimated smaller (the `snapshot` and `archive` modules, `file::Format::estimate`), the lossless form on a tie, since it is exact at no cost; see the next decision for the estimate. The lossless form is every on-time reading of the block as written, with its quality, and value 0 for a Bad reading, as in the bounded form, since it is not a measurement; late points stay in their own exact block. It is read like the tag's bounded blocks (interpolated, or held for step tags), so every value read is within `dev`, and late points merge in with the same brackets. Sealed Vortex bytes per input point, swinging door at the default step, a seal every 100,000 points, data files only:

  | dataset | 0.1% | 1% | 5% |
  |---|---|---|---|
  | WindSpeed | 0.995 → **0.984** (31 of 42 blocks lossless); 0.996 as estimated (42 of 42) | 0.674 | 0.180 |
  | WindDirection | 1.585 | 0.920 | 0.369 |
  | Wafer | 0.368 | 0.170 | 0.105 |
  | Pressure | 0.109 | 0.041 | 0.033 |
  | Cricket | 1.069 | 0.338 | 0.107 |

  Every other cell is the same before and after: no block there is smaller stored losslessly, and the estimate picks bounded for all of them.

  The gain is where the measurement above predicted, and only there: on WindDirection at 0.1% the bounded form stays smaller (1.585 against 1.603 lossless). In Parquet, whose zstd has no delta coding, the bounded form's fewer rows count for more, so it wins more often. Storing a Bad reading's value as 0 matters here: kept as written, one NaN would leave the whole lossless form only raw float bits, and the bounded form would nearly always win.
- **Which form of a block is smaller is estimated, not measured.** Encoding each form alone in the file format to compare them took about 0.2 ms a block whatever its size, most of it the format's fixed cost per file, and so most of a seal: 156 s for a million tags with a reading each (scale.md). `Format::estimate` instead gives a cost of the block's whole-number columns (`t`, `v`, `q`) without encoding them. For Parquet it is the rows, as zstd without delta coding favours fewer of them, with the Vortex cost breaking a tie. For Vortex it has the shape of Pco, which its compact preset uses for numbers: per column, the first value whole, then the first or second differences (whichever costs less), coded by their empirical entropy either exactly or grouped by sign and bit length plus the bits within the group (whichever is less), plus 16 bits per distinct value or group as its table. Exact entropy alone favoured the lossless form badly on small blocks of noisy data (FaceFour, 16% larger); magnitude alone missed Pressure, whose few levels make lossless 26% smaller in 100,000-point blocks at 0.1% of the range of its first 1.2 million points (the table cost was fitted: 32 and 64 bits each did worse). Counting the first value matters for a block of one reading, as each tag has when a seal follows one write to many tags: without it both forms cost nothing, the tie went to lossless, and a value with no short decimal form was stored as raw float bits, making the seal's file 8 times larger at 10^5 tags. Measured with `estimate_against_encoding` (archive.rs, ignored) on five of the public datasets, swinging door at the default step, blocks of 600 and 100,000 points, bounds of 0.1%, 1% and 5% of the range, both formats: the blocks stored as estimated take at most 1.27% more than the smaller form of each (WindSpeed at 0.1% in 100,000-point blocks, Vortex: 0.996 bytes per point, against 0.984 and 0.995 bounded alone, the estimate picking lossless for 11 blocks that were larger that way, one by 36%), and at most 0.45% more elsewhere (Parquet: WindSpeed at 0.1% in 600-point blocks, where counting rows misses the small gain lossless has there); in 56 of the 60 cases the totals agree to 0.01%. So the stored size is within about 1% of the smaller form, rather than never above it, in exchange for a seal many times faster (scale.md). A block's choice changes only its bytes: either form reads back within `dev`.
- **A suggested bound comes from the noise floor.** `vajradb-cli suggest` estimates a series' noise as the median absolute second difference, scaled to a standard deviation σ for Gaussian noise (`codec::noise`): second differences cancel a trend near straight over three samples, and the median ignores steps and spikes, which a standard deviation would not. It proposes `dev` = 3σ rounded up to 1, 2 or 5 times a power of ten (`codec::suggest_dev`), so the codec does not store the noise, and the default step at it. Uniform noise reads about 11% high (the scaling assumes Gaussian); unevenly sampled series and a signal that curves sharply between samples read high too, so the bound errs loose rather than tight, and it is a suggestion to review against the instrument's accuracy. A series whose second differences are mostly zero (a step tag, or values quantised more coarsely than their noise) has no noise to measure and is suggested lossless.
- **The default step stays `dev / 4` rounded down to a power of ten.** Setting it to the data's resolution where that is coarser only helped at 0.1% of the range (WindSpeed 0.965 to 0.938, the sensor series 0.738 to 0.691) and changed nothing at wider bounds, too little for detecting resolution from the data. A tag can still set its step to the sensor's resolution, and the lossless fallback covers the rest.
- **A sealed block of a continuous tag keeps the smaller of swinging door and `pla`.** Neither wins everywhere (see Public datasets), and both are read by interpolation, so the reader does not need to know which one wrote the block. Together with the lossless fallback above, sealing encodes a block three ways and keeps the smallest. *(Not built yet.)*
- **Deadband is not used for continuous tags, even where it is smaller.** It keeps fewer points than the line codecs on some series, but its held values draw a continuous signal as a staircase. `pla` takes most of that gain on Pressure, though not at 0.1% (deadband 0.043, `pla` 0.048) or on Wafer.
- **Raw values come from lossless mode, not classic swinging door.** Each tag is either `bounded` (the default) or `lossless`. A lossless tag skips the error-bounded stage and is written with step 0, which stores every value exactly (see Lossless storage). Classic swinging door is not offered: it stores real readings but breaks the bound. *(The storage side is built; per-tag settings arrive with the storage engine.)*

## Quality

Every reading carries a quality code. The snapshot and the archive carry it as below (the `snapshot` and `archive` modules).

- **Codes are OPC UA status codes**: a `u32` per point, 0 meaning Good. The top two bits give the severity, Good, Uncertain (`0x40000000`) or Bad (`0x80000000`); the rest hold the sub-code and the limit bits. The OPC UA connector passes them through. OPC DA qualities, which Sparkplug B payloads carry by convention (192 is Good), map onto them. A reading without a quality is Good.
- **A quality change ends a segment.** The snapshot runs a tag's codec separately on each stretch of equal status code: at a change it finishes the codec, storing the stretch's last point, and starts afresh at the next point. The bound holds within every stretch and no line crosses a change. A change costs a point or two, and quality changes are rare.
- **A Bad stretch keeps its status, not its values.** A Bad reading's value is not a measurement (often 0 or NaN). Of a Bad stretch, a bounded tag stores the first point and a point at each change of status code within it, with value 0; the stretch reads as Bad until the next stored point. Lossless tags keep every point and value. Good and Uncertain stretches are compressed to the tag's bound.
- **Readers never interpolate into Bad.** A value between two stored points takes the worse of their two severities; if either is Bad, the reader returns that status and no value.
- **A plain per-point column.** Each stored point carries its code in a `q` column (UInt32), and the file format run-length encodes it. Measured in Vortex on WindSpeed and Wafer, lossless and swinging door at 1%: an all-Good column adds 0.0001 bytes per input point, and one with a 100-point Bad stretch every 10,000 points about 0.006. A separate run-length structure would save nothing worth its code.
- **The codecs stay `(timestamp, value)`.** Quality lives in the snapshot, its log and the files, which keeps the codecs and their bound tests as they are.

## Open questions

1. **End-to-end bound.** Exception reporting at the connector also drops readings, so the archive's bound holds against what it receives, not what the sensor read. Proposal: turn exception reporting off by default in VajraDB's connectors. Where a tag uses it, the connector also sends the reading just before each value change, so the combined error is at most the exception deviation plus the compression deviation, with a test for that.

## Next

1. Measure on real plant data; then on the datasets in Matt et al.
2. Mix connected and disconnected segments in one pass (Luo and Yi's mixed-PLA), so short segments cost one point, not two.
3. Merge similar segments (Sim-Piece, Mix-Piece). Run their code on the public datasets above for a direct comparison.
4. Compare with TimescaleDB (configured as in [design.md](design.md)), IoTDB, ModelarDB and published figures for commercial historians on the same data, at the same error bound.
