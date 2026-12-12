# VajraDB

**Plant data infrastructure on an AI-ready historian foundation.**\
Open source (Apache 2.0), with your data in open formats.

At its core, VajraDB is a time-series historian for industrial data: readings from sensors, PLCs and plant systems, stored one series per tag, small on disk, with a guaranteed error.

Each tag says how far a stored value may stray from what the sensor reported. VajraDB keeps only the points it needs to stay within that bound, stores what is left in open columnar files ([Vortex](https://github.com/vortex-data/vortex)), and keeps each reading's quality code alongside it. Tags that need every reading are stored losslessly, bit for bit.

## Status

VajraDB 0.3 is the current release: a Rust library, the historian server built on it, MQTT, OPC UA and Modbus connectors and a command-line tool.

| Part | State |
|---|---|
| Compression codecs (swinging door, optimal line segments, deadband, lossless) | Built |
| Write-ahead log, crash recovery, quality codes | Built |
| Archive files with per-tag summaries | Built |
| Catalog of tags and their settings | Built |
| Historian server with an HTTP query API | Built |
| MQTT connector (Unified Namespace topics, Sparkplug B) | Built |
| OPC UA connector (subscriptions, encrypted sessions, user login) | Built |
| Modbus connector (TCP and RTU, polling) | Built |
| Store-and-forward buffering in the connectors | Built |
| SQL over Arrow Flight SQL, command-line tool | Built |
| MCP endpoint for AI agents (queries; writes by role) | Built |
| Web page for browsing tags and their trends | Built |
| Monitoring: Prometheus metrics, connector health as tags, stale tags | Built |

VajraDB has not yet run in production: try it alongside your existing historian before relying on it, and expect changes between 0.x releases, each listed in the [changelog](https://github.com/vajradb/vajradb/blob/main/CHANGELOG.md). This guide describes what works now and marks what is planned.

## Where to go next

- [Install](user/install.md): from a release, as systemd services, as a container, or from source.
- [Getting started](user/getting-started.md): a first tag, its first readings and a first query, then compression measured on your own data.
- [Running the server](user/server.md): start the historian, write readings and query them over HTTP.
- [Grafana](user/grafana.md): trends and tables of the historian's data in Grafana, over SQL or the HTTP API.
- [AI agents (MCP)](user/mcp.md): let Claude Code or another MCP client query the historian.
- [MQTT connector](user/mqtt.md): store readings published to an MQTT broker, as plain Unified Namespace topics or Sparkplug B.
- [OPC UA connector](user/opcua.md): store the values of nodes on an OPC UA server, with their status codes.
- [Modbus connector](user/modbus.md): poll the registers of Modbus TCP and RTU devices.
- [Tags and compression](user/tags.md): how the error bound works and which codec to use.
- [Quality codes](user/quality.md): how good, uncertain and bad readings are stored.
- [Data on disk](user/data-on-disk.md): the files VajraDB writes and how to read them with other tools.
- The [design](design.md) and [compression](compression.md) chapters explain the decisions behind all of this, with measurements.
