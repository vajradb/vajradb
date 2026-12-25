<p align="center"><img src="assets/logo.svg" width="128" alt="VajraDB logo: a lightning bolt drawn as three straight segments between four points, inside a diamond"></p>

# VajraDB

**AI-ready industrial data infrastructure on an open-format historian foundation.**\
Free to run up to 10,000 tags.

A time-series historian for industrial data: sensors, PLCs and plant systems.

![VajraDB's web page: a tag chosen in the tag tree, with its description, current value, unit, labels and its trend over six hours](docs/images/web-trend.png)

## What it does

- **Small on disk, with a guaranteed error.** Each tag sets how far a stored value may stray from what the sensor reported; tags that need every reading are stored losslessly.
- **Queries plant engineers expect.** Recorded and interpolated values, plot values, time-weighted averages and totals, statistics per interval, and current values, over HTTP, SQL (Arrow Flight SQL) and MCP for AI agents.
- **Events beside the readings.** Alarms, batches, trips and remarks, linked to the tags they concern, over HTTP, SQL and MCP.
- **Connectors.** MQTT (Unified Namespace topics and Sparkplug B), OPC UA and Modbus (TCP and RTU), with store-and-forward buffering at the edge.
- **Your data in open formats.** Stored in Parquet or Vortex files other tools can read, and exported to CSV or Parquet at any time.
- **A web page** for browsing tags and their trends, Prometheus metrics, and tokens with roles over HTTPS.

## This repository

Releases (binaries and container images), the user guide and the issue tracker for VajraDB. The source is developed privately.

- **Releases:** [download the latest](https://github.com/vajradb/vajradb/releases/latest), for Linux x86_64 and aarch64, or run the images: `ghcr.io/vajradb/vajradb`, `vajradb-mqtt`, `vajradb-opcua` and `vajradb-modbus`. What changed in each release is in the [changelog](CHANGELOG.md).
- **User guide:** <https://vajradb.github.io/docs/>
- **Python client:** [vajradb/vajradb-python](https://github.com/vajradb/vajradb-python), `pip install vajradb`.

## License

VajraDB is free to use under the [PolyForm Strict License 1.0.0](LICENSE.md), with [additional permissions](PERMISSIONS.md): run it in your own operations, production included, within its license file's limits (the free one allows 10,000 tags), for personal use, learning or evaluation, or as a contractor for someone who does. Selling it, redistributing it, changing it or offering it to others as a service is not allowed. See also the [notices](NOTICE.md). The name and logo are trademarks; see [TRADEMARKS.md](TRADEMARKS.md).

## Issues

Report a bug or ask for a feature in [Issues](https://github.com/vajradb/vajradb/issues). Report security issues privately, as [SECURITY.md](SECURITY.md) explains.
