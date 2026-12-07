# Quality codes

Every reading carries a quality code saying whether its value can be trusted. VajraDB uses **OPC UA status codes**: a 32-bit number whose top two bits give the severity.

| Severity | Code | Meaning |
|---|---|---|
| Good | `0x00000000` | The value is a valid measurement |
| Uncertain | `0x40000000` and up | The value may be inaccurate, for example a sensor outside its calibrated range |
| Bad | `0x80000000` and up | The value is not a measurement, for example a lost connection or a failed sensor |

The remaining bits carry the detailed reason (such as "communication failure") and limit flags. A reading that arrives without a quality code is Good. Qualities from OPC DA and Sparkplug B (where 192 means Good) are mapped onto these codes by the collectors.

## How quality affects storage

- **A change of quality starts a new segment.** VajraDB never draws a line from a Good reading to an Uncertain one, so the error bound holds within each stretch of equal quality.
- **A Bad stretch keeps its status, not its values.** A Bad reading's value is meaningless, often 0 or NaN, so for a compressed tag VajraDB stores only the start of a Bad stretch and each change of Bad code, with value 0. The tag then reads as Bad until the next stored reading. Lossless tags keep every reading and value, Bad ones included.
- **Values are never interpolated into Bad.** A value between two stored readings takes the worse of their two qualities; if either is Bad, you get the Bad status and no value.
- **Summaries skip Bad stretches.** Minimum, maximum and time-weighted averages cover only Good and Uncertain readings.
