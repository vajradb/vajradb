//! MCP (Model Context Protocol) for AI agents: the historian queries and SQL as read-only
//! tools, and tools to write readings and define and delete tags for tokens whose role allows them, served over Streamable HTTP at `/mcp` on the HTTP API's listener, behind its tokens
//! and TLS, through the official SDK (`rmcp`). Stateless: every request stands alone, and
//! answers are single JSON bodies, not event streams. Described in the user guide
//! (docs/user/mcp.md); the decisions are in docs/design.md.

use std::sync::Arc;

use datafusion::arrow::array::RecordBatch;
use datafusion::arrow::json::WriterBuilder;
use datafusion::arrow::json::writer::JsonArray;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde::Deserialize;
use serde_json::{Value, json};
use vajradb::catalog::{Codec, Metadata, Unit};
use vajradb::codec::{Point, default_step, noise, suggest_dev};
use vajradb::snapshot::{Quality, is_bad};

use crate::Db;
use crate::api;
use crate::auth::{Role, Tags};
use crate::sql::{Round, Sql};

/// Rows a tool answers with when the call gives no `limit`: a page an agent's context holds.
const DEFAULT_LIMIT: usize = 1000;
/// Most rows one call may ask for.
pub(crate) const MAX_LIMIT: usize = 10_000;
/// Most readings `suggest_bound` reads from a tag, as `vajradb-cli suggest` reads by default.
const SUGGEST_POINTS: usize = 100_000;
/// Tags or paths `find_tags` and `browse` answer with when the call gives no `limit`: each is
/// a line of metadata, so fewer than points.
pub(crate) const TAG_LIMIT: usize = 100;

/// The MCP service, to mount at `/mcp`. `local`: the server listens on a loopback address,
/// so a request must name a loopback host (against DNS rebinding); otherwise the tokens and
/// TLS guard it and any host name is accepted. A request from a browser (one carrying an
/// `Origin` header) is refused either way: MCP clients are not browsers.
pub(crate) fn service(
    db: Arc<Db>,
    local: bool,
) -> StreamableHttpService<Historian, NeverSessionManager> {
    let mut config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None)
        .enforce_origin_validation();
    if !local {
        config = config.disable_allowed_hosts();
    }
    StreamableHttpService::new(
        move || Ok(Historian { db: db.clone() }),
        Arc::new(NeverSessionManager::default()),
        config,
    )
}

/// The MCP server: the tools over the historian.
#[derive(Clone)]
pub(crate) struct Historian {
    db: Arc<Db>,
}

fn unit_words(unit: Unit) -> &'static str {
    match unit {
        Unit::Seconds => "seconds",
        Unit::Milliseconds => "milliseconds",
        Unit::Microseconds => "microseconds",
        Unit::Nanoseconds => "nanoseconds",
    }
}

impl Historian {
    fn unit(&self) -> Unit {
        self.db.catalog.read().unwrap().unit()
    }

    /// The tools `role` may call, their descriptions naming the data directory's time unit
    /// and the tags the token may write.
    fn tools(&self, role: Role, tags: &Tags) -> Vec<Tool> {
        self.all_tools(tags)
            .into_iter()
            .filter(|(need, _)| *need <= role)
            .map(|(_, t)| t)
            .collect()
    }

    /// Every tool and the role it needs; the writes' descriptions name `tags`' limit.
    fn all_tools(&self, tags: &Tags) -> Vec<(Role, Tool)> {
        let unit = self.unit();
        let limit_note = match tags.prefix() {
            None => String::new(),
            Some(p) => format!(
                " This token may only write, define and delete tags whose names start with \
                 {p:?}: a call naming another tag is refused, and nothing is written."
            ),
        };
        let times = format!(
            "Times in answers are whole numbers of {} since the Unix epoch (UTC), the data \
             directory's unit ({}). Times in arguments are those numbers, or RFC 3339 \
             timestamps such as \"2026-01-31T08:00:00Z\".",
            unit_words(unit),
            unit.name()
        );
        let values = "Each value is within the tag's `dev` (its error bound, from `tags`) of \
             what was recorded. `q` is the quality, an OPC UA status code: 0 is Good, \
             0x40000000 and up Uncertain, 0x80000000 (2147483648) and up Bad; a Bad value is \
             null.";
        let limit = format!(
            "`limit`: most points to answer with (default {DEFAULT_LIMIT}, at most \
             {MAX_LIMIT}). If `next` is not null, more points follow: call again with `start` \
             set to `next`."
        );
        let long = "For a long range, prefer `plot` (shape, with every spike), `stats` \
             (averages, extremes and more, over the range or per interval) or `time_weighted` \
             over paging through every point.";
        let tag = json!({"type": "string", "description": "The tag's name, as `tags` lists it."});
        let time = |what: &str| {
            json!({
                "type": ["integer", "string"],
                "description": format!("{what}: a whole number in the data directory's unit, or an RFC 3339 timestamp."),
            })
        };
        let limit_arg = json!({"type": "integer", "minimum": 1, "maximum": MAX_LIMIT});
        let schema = |properties: Value, required: &[&str]| -> JsonObject {
            let v = json!({
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false,
            });
            serde_json::from_value(v).expect("a schema is an object")
        };
        let range = |extra: Option<(&str, Value)>, paged: bool| {
            let mut p = json!({"tag": tag, "start": time("Start, inclusive"), "end": time("End, inclusive")});
            let mut required = vec!["tag", "start", "end"];
            if let Some((name, s)) = extra {
                p[name] = s;
                required.push(name);
            }
            if paged {
                p["limit"] = limit_arg.clone();
            }
            schema(p, &required)
        };
        let read_only = ToolAnnotations::new().read_only(true);
        let tool = |name: &'static str, description: String, input: JsonObject| {
            (
                Role::Read,
                Tool::new(name, description, input).with_annotations(read_only.clone()),
            )
        };
        // Writes: not read-only, and destructive, since a reading at a time already recorded
        // replaces it and a tag's new settings apply to its next sealed block; repeating one
        // changes nothing more.
        let writes = ToolAnnotations::new()
            .read_only(false)
            .destructive(true)
            .idempotent(true)
            .open_world(false);
        let codecs = ["swinging_door", "pla", "deadband", "lossless"];
        // Deleting cannot be undone through the server, and deleting a name again after it is
        // defined again deletes the new history: destructive, and not idempotent.
        let delete = ToolAnnotations::new()
            .read_only(false)
            .destructive(true)
            .idempotent(false)
            .open_world(false);
        // Purging cannot be undone either, but purging again changes nothing more.
        let purge = ToolAnnotations::new()
            .read_only(false)
            .destructive(true)
            .idempotent(true)
            .open_world(false);
        vec![
            (
                Role::Admin,
                Tool::new(
                    "purge",
                    "Removes deleted tags' history from disk for good, as `POST /purge` does, \
                     to free the space: the archive files holding it are rewritten without it, \
                     a group at a time, while queries and writes go on. Deleted tags are \
                     already gone from every query, so no answer changes. This cannot be \
                     undone: confirm with the user first. Answers `tags` (the deleted tags \
                     purged), `files` (archive files removed) and `bytes` (bytes freed); with \
                     nothing deleted, changes nothing. Refused for a token limited to tags."
                        .to_string(),
                    schema(json!({}), &[]),
                )
                .with_annotations(purge),
            ),
            (
                Role::Admin,
                Tool::new(
                    "delete_tag",
                    format!(
                        "Deletes a tag, as `DELETE /tags` does: it leaves the catalog, and its \
                         history, current value and unsealed readings are gone from every \
                         query and table at once (kept in the archive files, unreachable). \
                         Readings for it are then refused. Defined again, the tag starts \
                         empty. This cannot be undone: confirm with the user first. Answers \
                         `deleted`, the tag.{limit_note}"
                    ),
                    schema(
                        json!({"tag": {"type": "string", "description": "The tag's name, as `tags` lists it."}}),
                        &["tag"],
                    ),
                )
                .with_annotations(delete),
            ),
            (
                Role::Admin,
                Tool::new(
                    "define_tag",
                    format!(
                        "Adds a tag to the catalog, or changes its settings (from its next sealed \
                     block on) or its metadata, as `PUT /tags` does; readings are only accepted \
                     for tags in the catalog. Without `codec`, the tag must exist and its \
                     settings stay: only the metadata given changes. Metadata, all optional, \
                     each left as it is when not given: `description`, `unit` (the engineering \
                     unit, such as \"degC\") and `labels` (an object of key-value strings, \
                     replacing the tag's labels; {{}} removes them) and `stale_after` (the \
                     longest the tag should go without a new reading, in the data directory's \
                     unit, so `find_tags` with `stale` finds it when it stops; 0 removes it). \
                     Name tags as paths, \
                     `site/area/unit/measurement`. `codec`: `swinging_door` or `pla` for a continuous signal, \
                     `deadband` for a step signal (a setpoint, a state), `lossless` to keep \
                     every value exactly. `dev`: the error bound, every value read back is \
                     within it of what was written (0 is exact). `step`: the grid values are \
                     rounded to, from 0 to 2 × `dev` (0: values kept as written). `max_gap`: \
                     most time between stored points, in the data directory's unit (0: none). \
                     `dev`, `step` and `max_gap` default to 0 and are ignored for `lossless`. \
                     Answers `defined`, the tag.{limit_note}"
                    ),
                    schema(
                        json!({
                            "tag": {"type": "string", "description": "The tag's name."},
                            "codec": {"type": "string", "enum": codecs},
                            "dev": {"type": "number", "minimum": 0},
                            "step": {"type": "number", "minimum": 0},
                            "max_gap": {"type": "integer", "minimum": 0},
                            "description": {"type": "string"},
                            "unit": {"type": "string"},
                            "labels": {"type": "object", "additionalProperties": {"type": "string"}},
                            "stale_after": {"type": "integer", "minimum": 0},
                        }),
                        &["tag"],
                    ),
                )
                .with_annotations(writes.clone()),
            ),
            (
                Role::Write,
                Tool::new(
                    "write_readings",
                    format!(
                        "Writes readings, as `POST /points` does: each a `tag` (in the \
                         catalog, see `tags`), time `t`, value `v` and quality `q` (an OPC UA \
                         status code, 0 = Good, the default). Answers once they are on disk, \
                         with `written`, how many. If any reading is refused (an unknown tag, \
                         a value that is not finite), none is written. A reading at a time \
                         the tag already has replaces it; writing the same readings again \
                         changes nothing. `t`: a whole number of {} since the Unix epoch, or \
                         an RFC 3339 timestamp no finer than that unit.{limit_note}",
                        unit_words(unit)
                    ),
                    schema(
                        json!({"readings": {"type": "array", "minItems": 1, "items": {
                            "type": "object",
                            "properties": {
                                "tag": {"type": "string"},
                                "t": time("Time"),
                                "v": {"type": "number"},
                                "q": {"type": "integer", "minimum": 0, "maximum": u32::MAX},
                            },
                            "required": ["tag", "t", "v"],
                            "additionalProperties": false,
                        }}}),
                        &["readings"],
                    ),
                )
                .with_annotations(writes),
            ),
            tool(
                "tags",
                format!(
                    "Lists every tag with its settings: `codec`, `dev` (the error bound: every \
                     value read back is within `dev` of what was recorded; 0 is exact), `step` \
                     and `max_gap`, its metadata where set (`description`, `unit`, the \
                     engineering unit, and `labels`), and the data directory's time `unit`. \
                     With many tags, prefer `browse` or `find_tags`. {times}"
                ),
                schema(json!({}), &[]),
            ),
            tool(
                "browse",
                format!(
                    "What is directly beneath a path: tag names are paths separated by `/` \
                     (`plant/area1/pump3/flow`). Answers `paths` one level down, each with how \
                     many `tags` it holds, then the `tags` directly in it (as `tags` lists \
                     them), and `truncated`, true if more than `limit` (default {TAG_LIMIT}, at \
                     most {MAX_LIMIT}) paths and tags together were left out. Without `path`, \
                     the root. Walk down from the root to see how the tags are organized. {times}"
                ),
                schema(
                    json!({"path": {"type": "string", "description": "Such as \"plant/area1\"; empty or left out for the root."}, "limit": limit_arg}),
                    &[],
                ),
            ),
            tool(
                "find_tags",
                format!(
                    "Finds tags whose name, description, unit or labels (keys or values) \
                     contain `text`, ignoring case, optionally only under `path`. Answers \
                     `tags` (as `tags` lists them) and `truncated`, true if more than `limit` \
                     (default {TAG_LIMIT}, at most {MAX_LIMIT}) matched: narrow the text or \
                     the path. With `stale`, only tags that stopped updating, each with \
                     `last`, the time of its current value (null if it never had one): \
                     those not updated within their `stale_after`, or with a `stale_after` \
                     argument, every tag not updated within it. {times}"
                ),
                schema(
                    json!({
                        "text": {"type": "string", "description": "Such as \"pump\" or \"flow\"; empty matches every tag."},
                        "path": {"type": "string", "description": "Only tags under this path, such as \"plant/area1\"."},
                        "limit": limit_arg,
                        "stale": {"type": "boolean", "description": "Only tags that stopped updating."},
                        "stale_after": {"type": "integer", "minimum": 0, "description": "With `stale`: the age, in the data directory's unit, that makes any tag stale."},
                    }),
                    &["text"],
                ),
            ),
            tool(
                "describe_tag",
                format!(
                    "Everything about one tag: its settings (`codec`, `dev`, `step`, \
                     `max_gap`), its metadata where set (`description`, `unit`, `labels`, \
                     `stale_after`), its `current` value (`t`, `v`, `q`; null if it has none) \
                     and whether it is `stale` (not updated within `stale_after`; null without \
                     one). {times} {values}"
                ),
                schema(json!({"tag": tag}), &["tag"]),
            ),
            tool(
                "suggest_bound",
                format!(
                    "Suggests an error bound for a lossless tag from its recorded readings, \
                     for onboarding a tag: its noise floor (`noise`, the standard deviation \
                     of the noise, from second differences), a `dev` three times it rounded \
                     up to 1, 2 or 5, the `step` grid for it and the `codec` (`swinging_door`, \
                     or `lossless` when no noise is found, a step or coarsely quantised \
                     signal), from at most {SUGGEST_POINTS} Good readings from `start` \
                     (default the first) to `end` (default the last), and how many were \
                     `readings`. A lossy tag is refused: its readings are already compressed, \
                     their noise gone. To apply a suggestion, `define_tag` with it. {times}"
                ),
                schema(
                    json!({"tag": tag, "start": time("Start, inclusive"), "end": time("End, inclusive")}),
                    &["tag"],
                ),
            ),
            tool(
                "server",
                format!(
                    "How the server runs, as `GET /server` answers it: `version`, the data \
                     directory's time `unit`, `seal_every` (seconds between seals: readings \
                     reach archive files at a seal, and are answered from the write-ahead log \
                     until then), `last_seal` (when the last seal since the server started \
                     ended; null before the first), the `format` of new archive files, \
                     `max_ahead` (seconds a reading may be ahead of the server's clock before \
                     its batch is refused; 0 with the check off), `flight` (the Flight SQL address, null when off), whether `tls` is on \
                     and `tokens` are required, and the data directory's size in `bytes` \
                     and its `data_files`, `late_files` and `summary_files`. Read-only: the \
                     settings change only on the server's command line. {times}"
                ),
                schema(json!({}), &[]),
            ),
            tool(
                "snapshot",
                format!(
                    "The current value of each of the given tags: its time `t`, value `v` and \
                     quality `q`. Tags without a value are listed in `missing`. {times} {values}"
                ),
                schema(
                    json!({"tags": {"type": "array", "items": {"type": "string"}, "minItems": 1}}),
                    &["tags"],
                ),
            ),
            tool(
                "recorded",
                format!(
                    "The points stored for a tag from `start` to `end`, as `points` of time \
                     `t`, value `v` and quality `q`, and `next`. {limit} {long} {times} {values}"
                ),
                range(None, true),
            ),
            tool(
                "interpolated",
                format!(
                    "A tag's value at `start`, `start + interval`, ... up to `end`, \
                     interpolated (or held, for a step tag) between stored points; `v` and `q` \
                     are null where there is no value (before the first point, or after a \
                     gap). `interval` is a whole number in the data directory's unit. {limit} \
                     {long} {times} {values}"
                ),
                range(
                    Some((
                        "interval",
                        json!({"type": "integer", "minimum": 1, "description": "Spacing, in the data directory's unit."}),
                    )),
                    true,
                ),
            ),
            tool(
                "plot",
                format!(
                    "A tag's shape from `start` to `end` in few points: the range cut into \
                     `intervals` equal parts, or into the fewest parts no wider than \
                     `interval` (give one of the two), and in each the first, last, smallest \
                     and largest point (at most 4 points a part, so at most {} parts). The way \
                     to look at a long range. {times} {values}",
                    MAX_LIMIT / 4
                ),
                {
                    let mut s = range(None, false);
                    let p = s["properties"].as_object_mut().expect("properties");
                    p.insert(
                        "intervals".into(),
                        json!({"type": "integer", "minimum": 1, "maximum": MAX_LIMIT / 4, "description": "How many equal parts."}),
                    );
                    p.insert(
                        "interval".into(),
                        json!({"type": "integer", "minimum": 1, "description": "Most width of a part, in the data directory's unit."}),
                    );
                    s
                },
            ),
            tool(
                "time_weighted",
                format!(
                    "A tag's time-weighted `average` from `start` to `end`, its `integral` \
                     (value × time unit) and the `duration` it covers (Bad and missing \
                     stretches excluded; `average` is null if nothing is covered). Run it per \
                     hour or day for a summary of a long range. {times}"
                ),
                range(None, false),
            ),
            tool(
                "stats",
                format!(
                    "A tag's range from `start` to `end` in a few numbers: without `interval` \
                     one row for the whole range, with it one per interval that wide from \
                     `start` (the last ending at `end`; at most {MAX_LIMIT} rows). Each row: \
                     the interval `t` to `t_end`; over its stored points that are not Bad, \
                     each counted once (for a compressed tag, the points the codec kept): \
                     `count`, `event_average`, `min` and `max` with their times `min_t` and \
                     `max_t`, `range` (max - min) and `std_dev` (population); over the line \
                     read between stored points: `time_average` (Bad and missing stretches \
                     excluded) and `percent_good` (the share of the interval with Good \
                     quality). Null where there is nothing to cover. {times}"
                ),
                {
                    let mut s = range(None, false);
                    let p = s["properties"].as_object_mut().expect("properties");
                    p.insert(
                        "interval".into(),
                        json!({"type": "integer", "minimum": 1, "description": "Width of each interval, in the data directory's unit; leave out for the whole range."}),
                    );
                    s
                },
            ),
            tool(
                "wide",
                format!(
                    "Several tags on one time grid, one row per time, for analysis: at \
                     `start`, `start + interval`, ... up to `end`, each tag interpolated (or \
                     held, for a step tag) as `interpolated` reads it. Each row has `t`, then \
                     per tag its value under the tag's name and its quality under the name \
                     with `.q` (both null outside its stored points). At most `limit` rows \
                     (default {DEFAULT_LIMIT}), and at most {MAX_LIMIT} values (rows × tags) \
                     whatever the limit: if `next` is not null, more rows follow: call again \
                     with `start` set to `next`. {times} {values}"
                ),
                schema(
                    json!({
                        "tags": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": api::MAX_TAGS},
                        "start": time("Start, inclusive"),
                        "end": time("End, inclusive"),
                        "interval": {"type": "integer", "minimum": 1, "description": "Spacing, in the data directory's unit."},
                        "limit": limit_arg,
                    }),
                    &["tags", "start", "end", "interval"],
                ),
            ),
            tool(
                "sql",
                format!(
                    "Runs one read-only SQL query (DataFusion's dialect). Tables: `tags` (tag, \
                     codec, dev, step, max_gap, description, unit, labels: a JSON object, \
                     null where unset) and `snapshot` (tag, t, value, quality); \
                     table functions `recorded(tag, start, end)`, `interpolated(tag, start, \
                     end, interval)`, `plot(tag, start, end, intervals)` (or an interval, a width, last), \
                     `time_weighted(tag, start, end)`, `stats(tag, start, end[, interval])` and `wide(start, \
                     end, interval, tag, ...)` (columns `t`, then `\"<tag>\"` and `\"<tag>.q\"`), whose `t` columns are UTC timestamps \
                     and which take whole numbers in the unit or timestamps (TIMESTAMP \
                     '2026-01-31T08:00:00Z'). Answers `rows` (objects) and `truncated`, true \
                     if there were more than `limit` rows (default {DEFAULT_LIMIT}, at most \
                     {MAX_LIMIT}): aggregate, or page with ORDER BY and a WHERE on `t`. \
                     {times} {values}"
                ),
                schema(
                    json!({"query": {"type": "string"}, "limit": limit_arg}),
                    &["query"],
                ),
            ),
        ]
    }

    async fn call(&self, name: &str, args: Value, tags: Tags) -> Result<Value, String> {
        let unit = self.unit();
        let db = self.db.clone();
        match name {
            "tags" => {
                parse::<Empty>(args)?;
                let catalog = db.catalog.read().unwrap();
                let tags: Vec<_> = api::tags_under(&catalog, "").collect();
                Ok(json!({"unit": catalog.unit().name(), "tags": tags}))
            }
            "browse" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    #[serde(default)]
                    path: String,
                    limit: Option<usize>,
                }
                let a: Args = parse(args)?;
                let limit = tag_limit(a.limit)?;
                let b = api::browse_of(&db.catalog.read().unwrap(), &a.path, Some(limit));
                serde_json::to_value(b).map_err(|e| e.to_string())
            }
            "find_tags" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    text: String,
                    #[serde(default)]
                    path: String,
                    limit: Option<usize>,
                    stale: Option<bool>,
                    stale_after: Option<i64>,
                }
                let a: Args = parse(args)?;
                let limit = tag_limit(a.limit)?;
                let stale = api::stale_filter(a.stale, a.stale_after)?;
                // The store's lock may wait on a seal: off the async threads' work.
                let stale =
                    stale.map(|age| tokio::task::block_in_place(|| api::stale_tags(&db, age)));
                let catalog = db.catalog.read().unwrap();
                let found = api::find_tags(&catalog, &a.text, &a.path, limit, stale.as_ref());
                serde_json::to_value(found).map_err(|e| e.to_string())
            }
            "describe_tag" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    tag: String,
                }
                let a: Args = parse(args)?;
                let t = {
                    let catalog = db.catalog.read().unwrap();
                    let s = catalog.get(&a.tag).ok_or(format!("no tag {:?}", a.tag))?;
                    api::TagSettings::of(&a.tag, s, &catalog.metadata(&a.tag).unwrap())
                };
                // The lock may wait on a seal: off the async threads' work.
                let current = tokio::task::block_in_place(|| {
                    db.store.lock().unwrap().snapshot.current(&a.tag)
                });
                let now = api::since_epoch(std::time::SystemTime::now(), unit);
                let stale =
                    (t.stale_after).map(|age| Metadata::is_stale(current.map(|c| c.0.0), now, age));
                let mut v = serde_json::to_value(t).map_err(|e| e.to_string())?;
                v["current"] = current.map(point).unwrap_or(Value::Null);
                v["stale"] = stale.into();
                Ok(v)
            }
            "suggest_bound" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    tag: String,
                    start: Option<Value>,
                    end: Option<Value>,
                }
                let a: Args = parse(args)?;
                let codec = db.catalog.read().unwrap().get(&a.tag).map(|s| s.codec);
                match codec {
                    None => return Err(format!("no tag {:?}", a.tag)),
                    Some(Codec::Lossless) => {}
                    Some(c) => {
                        return Err(format!(
                            "{} is {}: suggest_bound reads lossless tags",
                            a.tag,
                            c.name()
                        ));
                    }
                }
                let start = a
                    .start
                    .map_or(Ok(i64::MIN), |t| time(&t, unit, Round::Up))?;
                let end = a
                    .end
                    .map_or(Ok(i64::MAX), |t| time(&t, unit, Round::Down))?;
                let (points, _) = tokio::task::spawn_blocking(move || {
                    api::page(&db, &a.tag, start, end, SUGGEST_POINTS).map_err(|e| e.1)
                })
                .await
                .map_err(|e| e.to_string())??;
                let good: Vec<Point> = (points.into_iter())
                    .filter(|p| !is_bad(p.1))
                    .map(|p| p.0)
                    .collect();
                let floor = noise(&good);
                let dev = suggest_dev(floor);
                let codec = if dev > 0.0 {
                    Codec::SwingingDoor
                } else {
                    Codec::Lossless
                };
                Ok(json!({
                    "readings": good.len(),
                    "noise": floor,
                    "codec": codec.name(),
                    "dev": dev,
                    "step": default_step(dev),
                }))
            }
            "server" => {
                parse::<Empty>(args)?;
                let s = tokio::task::spawn_blocking(move || api::server_of(&db))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.1)?;
                serde_json::to_value(s).map_err(|e| e.to_string())
            }
            "snapshot" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    tags: Vec<String>,
                }
                let a: Args = parse(args)?;
                // The lock may wait on a seal: off the async threads' work.
                let store = tokio::task::block_in_place(|| db.store.lock().unwrap());
                let (mut values, mut missing) = (vec![], vec![]);
                for tag in a.tags {
                    match store.snapshot.current(&tag) {
                        Some(p) => {
                            let mut v = point(p);
                            v["tag"] = tag.into();
                            values.push(v);
                        }
                        None => missing.push(tag),
                    }
                }
                Ok(json!({"values": values, "missing": missing}))
            }
            "recorded" | "interpolated" | "plot" | "time_weighted" | "stats" => {
                let a: RangeArgs = parse(args)?;
                let start = time(&a.start, unit, Round::Up)?;
                let end = time(&a.end, unit, Round::Down)?;
                let limit = match a.limit {
                    None => DEFAULT_LIMIT,
                    Some(n @ 1..=MAX_LIMIT) => n,
                    Some(_) => return Err(format!("limit must be from 1 to {MAX_LIMIT}")),
                };
                let name = name.to_string();
                tokio::task::spawn_blocking(move || {
                    range(&db, &name, &a, start, end, limit).map_err(|e| e.1)
                })
                .await
                .map_err(|e| e.to_string())?
            }
            "wide" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    tags: Vec<String>,
                    start: Value,
                    end: Value,
                    interval: i64,
                    limit: Option<usize>,
                }
                let a: Args = parse(args)?;
                let start = time(&a.start, unit, Round::Up)?;
                let end = time(&a.end, unit, Round::Down)?;
                let limit = match a.limit {
                    None => DEFAULT_LIMIT,
                    Some(n @ 1..=MAX_LIMIT) => n,
                    Some(_) => return Err(format!("limit must be from 1 to {MAX_LIMIT}")),
                };
                if a.interval <= 0 || end < start || a.tags.is_empty() {
                    return Err("need a positive interval, start <= end and a tag".into());
                }
                // A page of rows, values bounded whatever the limit; its last time, and the
                // next page's first if the range goes on.
                let rows = limit.min(MAX_LIMIT / a.tags.len().max(1)).max(1);
                let (s, i) = (start as i128, a.interval as i128);
                let steps = ((end as i128 - s) / i).min(rows as i128 - 1);
                let last = (s + steps * i) as i64;
                let next = last.checked_add(a.interval).filter(|&n| n <= end);
                tokio::task::spawn_blocking(move || {
                    let most = MAX_LIMIT as i64;
                    let wide = api::wide_of(&db, &a.tags, start, last, a.interval, most);
                    wide.map(|w| json!({"rows": w.rows(), "next": next}))
                        .map_err(|e| e.1)
                })
                .await
                .map_err(|e| e.to_string())?
            }
            "define_tag" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    tag: String,
                    codec: Option<String>,
                    dev: Option<f64>,
                    step: Option<f64>,
                    max_gap: Option<i64>,
                    description: Option<String>,
                    unit: Option<String>,
                    labels: Option<std::collections::BTreeMap<String, String>>,
                    stale_after: Option<i64>,
                }
                let a: Args = parse(args)?;
                let t = api::TagSettings {
                    tag: a.tag,
                    codec: a.codec,
                    dev: a.dev,
                    step: a.step,
                    max_gap: a.max_gap,
                    description: a.description,
                    unit: a.unit,
                    labels: a.labels,
                    stale_after: a.stale_after,
                    last: None,
                };
                tokio::task::spawn_blocking(move || {
                    api::define(&db, &tags, std::slice::from_ref(&t))
                        .map(|()| t.tag)
                        .map_err(|(_, e)| e)
                })
                .await
                .map_err(|e| e.to_string())?
                .map(|tag| json!({"defined": tag}))
                .map_err(|e| e.1)
            }
            "purge" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {}
                let _: Args = parse(args)?;
                tokio::task::spawn_blocking(move || api::purge_all(&db, &tags))
                    .await
                    .map_err(|e| e.to_string())?
                    .map(|p| json!(p))
                    .map_err(|e| e.1)
            }
            "delete_tag" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    tag: String,
                }
                let a: Args = parse(args)?;
                tokio::task::spawn_blocking(move || api::delete(&db, &tags, &a.tag).map(|()| a.tag))
                    .await
                    .map_err(|e| e.to_string())?
                    .map(|tag| json!({"deleted": tag}))
                    .map_err(|e| e.1)
            }
            "write_readings" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Reading {
                    tag: String,
                    t: Value,
                    v: f64,
                    #[serde(default)]
                    q: Quality,
                }
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    readings: Vec<Reading>,
                }
                let a: Args = parse(args)?;
                let mut points = Vec::with_capacity(a.readings.len());
                for (i, r) in a.readings.iter().enumerate() {
                    // A time finer than the unit is refused, not rounded: a write keeps its time.
                    let t = time(&r.t, unit, Round::Up)
                        .and_then(|t| {
                            (time(&r.t, unit, Round::Down)? == t)
                                .then_some(t)
                                .ok_or_else(|| {
                                    format!("{} is finer than the data directory's unit", r.t)
                                })
                        })
                        .map_err(|e| format!("reading {i}: {e}; nothing was written"))?;
                    points.push((r.tag.clone(), (t, r.v), r.q));
                }
                let n = points.len();
                tokio::task::spawn_blocking(move || {
                    let points: Vec<_> = points
                        .iter()
                        .map(|(tag, p, q)| (tag.as_str(), *p, *q))
                        .collect();
                    api::write_points(&db, &tags, &points)
                })
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| format!("{}; nothing was written", e.1))?;
                Ok(json!({"written": n}))
            }
            "sql" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Args {
                    query: String,
                    limit: Option<usize>,
                }
                let a: Args = parse(args)?;
                let limit = match a.limit {
                    None => DEFAULT_LIMIT,
                    Some(n @ 1..=MAX_LIMIT) => n,
                    Some(_) => return Err(format!("limit must be from 1 to {MAX_LIMIT}")),
                };
                let frame = Sql { db }.plan(&a.query).await.map_err(|e| e.to_string())?;
                // One row more than asked tells whether there were more.
                let frame = frame.limit(0, Some(limit + 1)).map_err(|e| e.to_string())?;
                let batches = frame.collect().await.map_err(|e| e.to_string())?;
                let mut rows = rows(&batches)?;
                let truncated = rows.len() > limit;
                rows.truncate(limit);
                Ok(json!({"rows": rows, "truncated": truncated}))
            }
            _ => unreachable!("call is only given the tools' names"),
        }
    }
}

/// No arguments.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RangeArgs {
    tag: String,
    start: Value,
    end: Value,
    interval: Option<i64>,
    intervals: Option<i64>,
    limit: Option<usize>,
}

/// A `limit` argument of a tool answering with tags.
/// `limit` of a tag search or browse: [`TAG_LIMIT`] when not given, refused outside
/// 1..=[`MAX_LIMIT`].
pub(crate) fn tag_limit(limit: Option<usize>) -> Result<usize, String> {
    match limit {
        None => Ok(TAG_LIMIT),
        Some(n @ 1..=MAX_LIMIT) => Ok(n),
        Some(_) => Err(format!("limit must be from 1 to {MAX_LIMIT}")),
    }
}

fn parse<T: serde::de::DeserializeOwned>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|e| format!("arguments: {e}"))
}

/// A time argument as a whole number in `unit`: an integer as it is, or a string as
/// [`api::time`] takes it.
fn time(v: &Value, unit: Unit, round: Round) -> Result<i64, String> {
    if let Some(t) = v.as_i64() {
        return Ok(t);
    }
    let text = v.as_str().ok_or_else(|| {
        format!("{v} is not a time: give a whole number or an RFC 3339 timestamp")
    })?;
    api::time(text, unit, round)
}

/// A stored point as an answer: `v` null when Bad.
fn point(((t, v), q): (Point, Quality)) -> Value {
    json!({"t": t, "v": (!is_bad(q)).then_some(v), "q": q})
}

/// Runs a historian query over `start..=end`.
fn range(
    db: &Db,
    name: &str,
    a: &RangeArgs,
    start: i64,
    end: i64,
    limit: usize,
) -> api::Answer<Value> {
    let bad = api::bad_request;
    if end < start {
        return Err(bad("need start <= end".into()));
    }
    match name {
        "recorded" => {
            let (points, next) = api::page(db, &a.tag, start, end, limit)?;
            let points: Vec<Value> = points.into_iter().map(point).collect();
            Ok(json!({"points": points, "next": next}))
        }
        "interpolated" => {
            let interval = a
                .interval
                .filter(|&i| i > 0)
                .ok_or_else(|| bad("interval must be a positive whole number".into()))?;
            // The page's last time, and the next page's first if the range goes on.
            let (s, i) = (start as i128, interval as i128);
            let steps = ((end as i128 - s) / i).min(limit as i128 - 1);
            let last = (s + steps * i) as i64;
            let next = last.checked_add(interval).filter(|&n| n <= end);
            let values = api::series(db, &a.tag, start, last)?.interpolated(start, last, interval);
            let points: Vec<Value> = values
                .into_iter()
                .map(|(t, at)| json!({"t": t, "v": at.and_then(|a| a.0), "q": at.map(|a| a.1)}))
                .collect();
            Ok(json!({"points": points, "next": next}))
        }
        "plot" => {
            // As HTTP's /plot, then held to what an answer may hold.
            let intervals =
                api::plot_intervals(start, end, a.intervals, a.interval).map_err(bad)?;
            if intervals > MAX_LIMIT / 4 {
                return Err(bad(format!(
                    "at most {} intervals: give fewer, or a wider interval",
                    MAX_LIMIT / 4
                )));
            }
            let points = api::plot_of(db, &a.tag, start, end, intervals)?;
            let points: Vec<Value> = points.into_iter().map(point).collect();
            Ok(json!({"points": points}))
        }
        "stats" => {
            let n = api::stats_intervals(start, end, a.interval, 1).map_err(bad)?;
            if n > MAX_LIMIT as i64 {
                return Err(bad(format!(
                    "at most {MAX_LIMIT} intervals: give a wider interval"
                )));
            }
            let rows = api::stats_of(db, &a.tag, start, end, a.interval)?;
            Ok(json!({"rows": rows}))
        }
        _ => {
            let (integral, duration) = api::time_weighted_of(db, &a.tag, start, end)?;
            let average = (duration > 0).then(|| integral / duration as f64);
            Ok(json!({"average": average, "integral": integral, "duration": duration}))
        }
    }
}

/// Query answers as JSON objects, one per row, nulls kept.
fn rows(batches: &[RecordBatch]) -> Result<Vec<Value>, String> {
    let mut writer = WriterBuilder::new()
        .with_explicit_nulls(true)
        .build::<_, JsonArray>(Vec::new());
    for b in batches {
        writer.write(b).map_err(|e| e.to_string())?;
    }
    writer.finish().map_err(|e| e.to_string())?;
    let bytes = writer.into_inner();
    if bytes.is_empty() {
        return Ok(vec![]);
    }
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

impl ServerHandler for Historian {
    fn get_info(&self) -> ServerConfig {
        let unit = self.unit();
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("vajradb", env!("CARGO_PKG_VERSION")))
            .with_instructions(format!(
                "VajraDB is a time-series historian of industrial tags. Tag names are paths \
                 (`plant/area1/pump3/flow`): start with `browse` from the root, or `find_tags` \
                 to search names, descriptions, units and labels; `describe_tag` gives one \
                 tag's settings and current value. \
                 Times are whole numbers of {} since the Unix epoch, or RFC 3339 timestamps. \
                 Values are within each tag's `dev` of what was recorded. Quality 0 is Good; \
                 a Bad value is null. Answers are limited in rows: for long ranges use `plot`, \
                 `stats` or `time_weighted`. The tools offered are the ones the token's role allows: \
                 queries for `read`, `write_readings` for `write`, `define_tag`, `delete_tag` \
                 and `purge` for `admin`.",
                unit_words(unit)
            ))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let (role, tags) = access(&context);
        Ok(ListToolsResult::with_all_items(self.tools(role, &tags)))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.all_tools(&Tags::default())
            .into_iter()
            .map(|(_, t)| t)
            .find(|t| t.name == name)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.as_ref();
        let tools = self.all_tools(&Tags::default());
        let Some((need, _)) = tools.into_iter().find(|(_, t)| t.name == name) else {
            return Err(ErrorData::invalid_params(format!("no tool {name:?}"), None));
        };
        // Refused as a protocol error, as an unknown tool is: `tools/list` does not offer it.
        let (role, tags) = access(&context);
        if role < need {
            return Err(ErrorData::invalid_params(
                format!("the tool {name:?} needs the {need} role; the token's role is {role}"),
                None,
            ));
        }
        let args = Value::Object(request.arguments.unwrap_or_default());
        // A query's mistake goes back to the agent as a tool error, which it can read and fix.
        let started = std::time::Instant::now();
        let result = self.call(name, args, tags).await;
        (self.db.metrics).mcp(name, result.is_ok(), started.elapsed());
        Ok(match result {
            Ok(v) => CallToolResult::structured(v),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(e)]),
        }
        .into())
    }
}

/// The caller's role and the tags it may write: its token's, which the token middleware put
/// in the HTTP request's extensions; without tokens there are none, and every tool and tag is
/// allowed, as over HTTP.
fn access(context: &RequestContext<RoleServer>) -> (Role, Tags) {
    let parts = context.extensions.get::<axum::http::request::Parts>();
    let role = parts.and_then(|p| p.extensions.get::<Role>().copied());
    let tags = parts.and_then(|p| p.extensions.get::<Tags>().cloned());
    (role.unwrap_or(Role::Admin), tags.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_numbers_or_rfc_3339() {
        let ms = Unit::Milliseconds;
        assert_eq!(time(&json!(5), ms, Round::Up), Ok(5));
        assert_eq!(time(&json!("-7"), ms, Round::Up), Ok(-7));
        assert_eq!(
            time(&json!("1970-01-01T00:00:01Z"), ms, Round::Up),
            Ok(1000)
        );
        assert_eq!(
            time(
                &json!("1970-01-01T01:00:01+01:00"),
                Unit::Seconds,
                Round::Up
            ),
            Ok(1)
        );
        // Finer than the unit: a start rounds up, an end down.
        let t = json!("1970-01-01T00:00:00.0015Z");
        assert_eq!(time(&t, ms, Round::Up), Ok(2));
        assert_eq!(time(&t, ms, Round::Down), Ok(1));
        assert!(time(&json!("yesterday"), ms, Round::Up).is_err());
        assert!(time(&json!(1.5), ms, Round::Up).is_err());
    }
}
