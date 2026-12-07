# Tags and compression

## Tags

A tag is one measured or computed quantity: a temperature, a flow, a valve position, a setpoint. VajraDB stores one series per tag: each reading's timestamp, value and [quality](quality.md).

Timestamps are whole numbers in whatever unit you choose (seconds, milliseconds). Within a tag they must strictly increase; late and out-of-order readings are rejected for now and will be merged in later.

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

For continuous signals, neither line codec wins everywhere: swinging door is a little smaller at tight bounds, optimal line segments up to 2.7 times smaller at loose bounds and on smooth data. A planned improvement will store each sealed block with whichever is smaller, and fall back to lossless storage when that is smaller still.

How much space this saves depends on the data. On eight public datasets, at 1% of each series' range, VajraDB stores 0.003 to 0.94 bytes per reading, against 0.19 to 3.5 bytes for the same data stored losslessly. The [compression](../compression.md) chapter has the full numbers.

## Setting a tag's codec

Tag settings will be managed by the catalog, which is not built yet. Today they are passed to the library in code, as `snapshot::Settings { codec, dev, step }`.
