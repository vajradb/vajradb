# Tags and compression

## Tags

A tag is one measured or computed quantity: a temperature, a flow, a valve position, a setpoint. VajraDB stores one series per tag: each reading's timestamp, value and [quality](quality.md).

Timestamps are whole numbers in whatever unit you choose (seconds, milliseconds). Readings may arrive late or out of order, for example when a connector catches up after an outage: VajraDB stores them exactly and merges them in when the tag is read, without moving the values around them (see [Running the server](server.md)). A reading at a time that already has one replaces it.

## The error bound

Each tag that is compressed has a **deviation**, `dev`, in the tag's own units. VajraDB guarantees that reading a stored tag back gives every original reading to within `dev`. It drops the readings it can reconstruct within that bound, and stores the rest.

Choose `dev` from what the reading is worth, not from what the sensor reports: a temperature transmitter accurate to ±0.2 °C gains nothing from a 0.01 °C bound. A common starting point is the instrument's accuracy, or about 0.1% to 1% of its range.

A tag also has a **step**: stored values are rounded to multiples of it, which makes them much cheaper to store. By default it is the largest power of ten no bigger than `dev / 4` (for `dev` = 0.5, a step of 0.1). Setting it to the sensor's resolution is also a good choice.

## Codecs

| Codec | For | Read back by |
|---|---|---|
| **Swinging door** | Continuous signals: temperatures, pressures, flows | Straight lines between stored points |
| **Optimal line segments** (`pla`) | Continuous signals, especially smooth ones | Straight lines between stored points |
| **Deadband** | Step tags: setpoints, modes, states, counts | Holding each value until the next |
| **Lossless** | Tags that need every reading exactly: custody transfer, regulatory, audit | The readings as written |

For continuous signals, neither line codec wins everywhere: swinging door is a little smaller at tight bounds, optimal line segments up to 2.7 times smaller at loose bounds and on smooth data. A planned improvement will store each sealed block with whichever of the two is smaller.

When a compressed tag's block would be smaller stored exactly, as when `dev` is close to the sensor's resolution, VajraDB stores that block's readings exactly instead, so compression never costs more space than lossless storage. Reading such a block gives back the readings themselves, which are within any `dev`.

How much space this saves depends on the data. On eight public datasets, at 1% of each series' range, VajraDB stores 0.003 to 0.94 bytes per reading, against 0.19 to 3.5 bytes for the same data stored losslessly. The [compression](../compression.md) chapter has the full numbers.

## Setting a tag's codec

A tag must be in the catalog before readings for it are accepted. The catalog is a text file, `catalog.tsv`, with one tag per line: its name, codec (`swinging_door`, `pla`, `deadband` or `lossless`), `dev` and `step`, separated by tabs:

```text
# tag	codec	dev	step
plant/area1/TI-101	swinging_door	0.2	0.01
plant/area1/FV-101	deadband	0.5	0.1
plant/area1/FQ-200	lossless	0	0
```

`dev` must be at least 0 and `step` from 0 to twice `dev`; both are ignored for lossless tags. Tag names can be up to 65,535 bytes and contain anything but control characters. Tags are added or changed through the server (`PUT /tags`, see [Running the server](server.md)), with `vajradb-cli import --codec` (see [The command-line tool](cli.md)), or by editing the file while the server is stopped. A change of settings takes effect at the tag's next sealed block.
