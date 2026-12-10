//! SQL over Arrow Flight SQL, through DataFusion. The historian queries are table functions
//! over [`vajradb::query::Series`], with the same arguments and meaning as the HTTP API, and
//! the catalog and current values are the tables `tags` and `snapshot`. Only queries run:
//! DDL, DML and statements such as `SET` are refused. Described in the user guide
//! (docs/user/sql.md).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use arrow_flight::encode::FlightDataEncoderBuilder;
use arrow_flight::error::FlightError;
use arrow_flight::flight_service_server::{FlightService, FlightServiceServer};
use arrow_flight::sql::metadata::{SqlInfoData, SqlInfoDataBuilder};
use arrow_flight::sql::server::FlightSqlService;
use arrow_flight::sql::{
    ActionClosePreparedStatementRequest, ActionCreatePreparedStatementRequest,
    ActionCreatePreparedStatementResult, Any, CommandGetCatalogs, CommandGetDbSchemas,
    CommandGetSqlInfo, CommandGetTableTypes, CommandGetTables, CommandPreparedStatementQuery,
    CommandStatementQuery, ProstMessageExt, SqlInfo, TicketStatementQuery,
};
use arrow_flight::{
    Action, FlightDescriptor, FlightEndpoint, FlightInfo, HandshakeRequest, HandshakeResponse,
    IpcMessage, SchemaAsIpc, Ticket,
};
use datafusion::arrow::array::{
    ArrayRef, BooleanArray, Float64Array, Int64Array, RecordBatch, StringArray, StringBuilder,
};
use datafusion::arrow::compute::cast;
use datafusion::arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use datafusion::arrow::ipc::writer::IpcWriteOptions;
use datafusion::catalog::{MemTable, TableFunctionArgs, TableFunctionImpl, TableProvider};
use datafusion::common::{DataFusionError, ScalarValue, plan_datafusion_err, plan_err};
use datafusion::execution::context::SQLOptions;
use datafusion::logical_expr::Expr;
use datafusion::prelude::{SessionConfig, SessionContext};
use futures::{Stream, TryStreamExt, stream};
use prost::Message;
use tonic::transport::{Identity, Server, ServerTlsConfig};
use tonic::{Request, Response, Status, Streaming};
use vajradb::catalog::{Metadata, Unit};
use vajradb::codec::Point;
use vajradb::snapshot::{Quality, is_bad};

use crate::Db;
use crate::api::{self, MAX_VALUES};
use crate::auth::Tokens;

type Result<T> = datafusion::common::Result<T>;

/// The catalog and schema the tables are in.
const CATALOG: &str = "vajradb";
const SCHEMA: &str = "public";

/// Binds `addr` and returns the Flight SQL server to run on it, serving `db`; with `tokens`,
/// every call needs a bearer token (any role may query); with `tls` (certificate chain and
/// key, PEM), it serves TLS only.
pub async fn listen(
    addr: &str,
    db: Arc<Db>,
    tokens: Option<Arc<Tokens>>,
    tls: Option<&(PathBuf, PathBuf)>,
) -> std::result::Result<
    (
        SocketAddr,
        impl Future<Output = std::result::Result<(), tonic::transport::Error>> + use<>,
    ),
    Box<dyn std::error::Error + Send + Sync>,
> {
    let mut server = Server::builder();
    if let Some((cert, key)) = tls {
        let read = |p: &PathBuf| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
        let identity = Identity::from_pem(read(cert)?, read(key)?);
        server = server.tls_config(ServerTlsConfig::new().identity(identity))?;
    }
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let local = listener.local_addr()?;
    let metrics = axum::middleware::from_fn_with_state(db.clone(), crate::metrics::flight);
    let service = FlightServiceServer::with_interceptor(Sql { db }, move |r: Request<()>| {
        check(tokens.as_deref(), r)
    });
    // Timed outside the token check, as over HTTP.
    let routes = tonic::service::Routes::new(service).into_axum_router();
    let serve = server
        .add_routes(routes.layer(metrics).into())
        .serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener));
    Ok((local, serve))
}

/// Without tokens every call passes; with them, a call needs a known token, as
/// `authorization: Bearer TOKEN`, or as the password of `authorization: Basic` (what a
/// handshake with a user name and password sends). Every role may query, and nothing here
/// writes.
#[allow(clippy::result_large_err)] // tonic's interceptor signature
fn check(
    tokens: Option<&Tokens>,
    request: Request<()>,
) -> std::result::Result<Request<()>, Status> {
    let Some(tokens) = tokens else {
        return Ok(request);
    };
    match token(&request).and_then(|t| tokens.role(&t)) {
        Some(_) => Ok(request),
        None => Err(Status::unauthenticated(
            "a valid token is needed (authorization: Bearer TOKEN)",
        )),
    }
}

/// The token a request carries, if any.
fn token<T>(request: &Request<T>) -> Option<String> {
    let value = request.metadata().get("authorization")?.to_str().ok()?;
    if let Some(t) = value.strip_prefix("Bearer ") {
        return Some(t.trim().to_string());
    }
    let basic = base64(value.strip_prefix("Basic ")?.trim())?;
    let basic = String::from_utf8(basic).ok()?;
    Some(basic.split_once(':')?.1.to_string())
}

/// Decodes standard base64 (padding optional); `None` if it is not base64.
fn base64(s: &str) -> Option<Vec<u8>> {
    let digit = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let s = s.trim_end_matches('=').as_bytes();
    if s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for chunk in s.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= u32::from(digit(c)?) << (18 - 6 * i);
        }
        out.extend(&n.to_be_bytes()[1..chunk.len()]);
    }
    Some(out)
}

/// The Flight SQL service. It keeps no state between calls: a statement handle and a ticket
/// are the query's text, so any call can come on any connection.
// ponytail: a query is planned twice (for its schema, then to run it), reading its data
// twice; keep planned results by handle if that shows.
#[derive(Clone)]
pub(crate) struct Sql {
    pub(crate) db: Arc<Db>,
}

impl Sql {
    /// A session with the table functions and the `tags` and `snapshot` tables as of now.
    // ponytail: builds both tables for every query, from memory; make them lazy table
    // providers if catalogs grow to where that shows.
    fn session(&self) -> Result<SessionContext> {
        let config = SessionConfig::new()
            .with_default_catalog_and_schema(CATALOG, SCHEMA)
            .with_information_schema(true);
        let ctx = SessionContext::new_with_config(config);
        let unit = self.db.catalog.read().unwrap().unit();
        for f in [
            Kind::Recorded,
            Kind::Interpolated,
            Kind::Plot,
            Kind::TimeWeighted,
            Kind::Stats,
            Kind::Wide,
        ] {
            let fun = Function {
                db: self.db.clone(),
                kind: f,
                unit,
            };
            ctx.register_udtf(f.name(), Arc::new(fun));
        }
        let db = self.db.clone();
        let (tags, snapshot) = tokio::task::block_in_place(move || tables(&db, unit))?;
        ctx.register_table("tags", Arc::new(tags))?;
        ctx.register_table("snapshot", Arc::new(snapshot))?;
        Ok(ctx)
    }

    /// Plans `query`, refusing anything but a query.
    pub(crate) async fn plan(&self, query: &str) -> Result<datafusion::dataframe::DataFrame> {
        let only_queries = SQLOptions::new()
            .with_allow_ddl(false)
            .with_allow_dml(false)
            .with_allow_statements(false);
        self.session()?.sql_with_options(query, only_queries).await
    }

    async fn schema(&self, query: &str) -> std::result::Result<SchemaRef, Status> {
        let frame = self.plan(query).await.map_err(status)?;
        Ok(Arc::new(frame.schema().as_arrow().clone()))
    }

    /// The flight info for a query: its schema, and a ticket that runs it.
    async fn info(
        &self,
        query: &str,
        descriptor: FlightDescriptor,
    ) -> std::result::Result<Response<FlightInfo>, Status> {
        let schema = self.schema(query).await?;
        let ticket = TicketStatementQuery {
            statement_handle: query.as_bytes().to_vec().into(),
        };
        let ticket = Ticket::new(ticket.as_any().encode_to_vec());
        let info = FlightInfo::new()
            .try_with_schema(&schema)
            .map_err(|e| Status::internal(e.to_string()))?
            .with_endpoint(FlightEndpoint::new().with_ticket(ticket))
            .with_descriptor(descriptor);
        Ok(Response::new(info))
    }

    /// Runs a query, streaming its answer.
    async fn run(&self, handle: &[u8]) -> std::result::Result<Response<DoGetStream>, Status> {
        let query = std::str::from_utf8(handle)
            .map_err(|_| Status::invalid_argument("the statement handle is not UTF-8"))?;
        let frame = self.plan(query).await.map_err(status)?;
        let schema = Arc::new(frame.schema().as_arrow().clone());
        let batches = frame.execute_stream().await.map_err(status)?;
        let batches = batches.map_err(|e| FlightError::ExternalError(Box::new(e)));
        Ok(Response::new(Box::pin(
            FlightDataEncoderBuilder::new()
                .with_schema(schema)
                .build(batches)
                .map_err(Status::from),
        )))
    }
}

type DoGetStream = <Sql as FlightService>::DoGetStream;

/// A DataFusion error as a gRPC status: the client's mistake, unless the disk failed.
fn status(e: DataFusionError) -> Status {
    match e.find_root() {
        DataFusionError::IoError(_) | DataFusionError::External(_) => {
            Status::internal(e.to_string())
        }
        _ => Status::invalid_argument(e.to_string()),
    }
}

/// A metadata answer: one batch of `schema`.
fn answer(
    schema: SchemaRef,
    batch: std::result::Result<RecordBatch, FlightError>,
) -> Response<DoGetStream> {
    let batches = stream::once(async { batch });
    Response::new(Box::pin(
        FlightDataEncoderBuilder::new()
            .with_schema(schema)
            .build(batches)
            .map_err(Status::from),
    ))
}

/// Flight info for a metadata command: answered by `do_get` with the command as the ticket.
fn metadata_info(
    command: impl ProstMessageExt,
    schema: &Schema,
    descriptor: FlightDescriptor,
) -> std::result::Result<Response<FlightInfo>, Status> {
    let ticket = Ticket::new(command.as_any().encode_to_vec());
    let info = FlightInfo::new()
        .try_with_schema(schema)
        .map_err(|e| Status::internal(e.to_string()))?
        .with_endpoint(FlightEndpoint::new().with_ticket(ticket))
        .with_descriptor(descriptor);
    Ok(Response::new(info))
}

fn sql_info() -> &'static SqlInfoData {
    static INFO: std::sync::OnceLock<SqlInfoData> = std::sync::OnceLock::new();
    INFO.get_or_init(|| {
        let mut b = SqlInfoDataBuilder::new();
        b.append(SqlInfo::FlightSqlServerName, "VajraDB");
        b.append(SqlInfo::FlightSqlServerVersion, env!("CARGO_PKG_VERSION"));
        b.append(SqlInfo::FlightSqlServerArrowVersion, "1.3");
        b.append(SqlInfo::FlightSqlServerReadOnly, true);
        b.build().expect("valid SQL info")
    })
}

#[tonic::async_trait]
impl FlightSqlService for Sql {
    type FlightService = Sql;

    /// The interceptor has checked the token already; a handshake confirms it, and answers
    /// with it as a bearer token, which clients then send instead of a user and password.
    async fn do_handshake(
        &self,
        request: Request<Streaming<HandshakeRequest>>,
    ) -> std::result::Result<
        Response<
            Pin<Box<dyn Stream<Item = std::result::Result<HandshakeResponse, Status>> + Send>>,
        >,
        Status,
    > {
        let ok = HandshakeResponse {
            protocol_version: 0,
            payload: Default::default(),
        };
        let mut response: Response<Pin<Box<dyn Stream<Item = _> + Send>>> =
            Response::new(Box::pin(stream::iter([Ok(ok)])));
        if let Some(bearer) = token(&request).and_then(|t| format!("Bearer {t}").parse().ok()) {
            response.metadata_mut().insert("authorization", bearer);
        }
        Ok(response)
    }

    async fn get_flight_info_statement(
        &self,
        query: CommandStatementQuery,
        request: Request<FlightDescriptor>,
    ) -> std::result::Result<Response<FlightInfo>, Status> {
        self.info(&query.query, request.into_inner()).await
    }

    async fn do_get_statement(
        &self,
        ticket: TicketStatementQuery,
        _request: Request<Ticket>,
    ) -> std::result::Result<Response<DoGetStream>, Status> {
        self.run(&ticket.statement_handle).await
    }

    /// A prepared statement is its query's text; parameters are not supported.
    async fn do_action_create_prepared_statement(
        &self,
        query: ActionCreatePreparedStatementRequest,
        _request: Request<Action>,
    ) -> std::result::Result<ActionCreatePreparedStatementResult, Status> {
        let schema = self.schema(&query.query).await?;
        let IpcMessage(schema) = SchemaAsIpc::new(&schema, &IpcWriteOptions::default())
            .try_into()
            .map_err(|e: datafusion::arrow::error::ArrowError| Status::internal(e.to_string()))?;
        Ok(ActionCreatePreparedStatementResult {
            prepared_statement_handle: query.query.into_bytes().into(),
            dataset_schema: schema,
            parameter_schema: Default::default(),
        })
    }

    async fn do_action_close_prepared_statement(
        &self,
        _query: ActionClosePreparedStatementRequest,
        _request: Request<Action>,
    ) -> std::result::Result<(), Status> {
        Ok(())
    }

    async fn get_flight_info_prepared_statement(
        &self,
        query: CommandPreparedStatementQuery,
        request: Request<FlightDescriptor>,
    ) -> std::result::Result<Response<FlightInfo>, Status> {
        let text = std::str::from_utf8(&query.prepared_statement_handle)
            .map_err(|_| Status::invalid_argument("the statement handle is not UTF-8"))?;
        self.info(text, request.into_inner()).await
    }

    async fn do_get_prepared_statement(
        &self,
        query: CommandPreparedStatementQuery,
        _request: Request<Ticket>,
    ) -> std::result::Result<Response<DoGetStream>, Status> {
        self.run(&query.prepared_statement_handle).await
    }

    async fn get_flight_info_catalogs(
        &self,
        query: CommandGetCatalogs,
        request: Request<FlightDescriptor>,
    ) -> std::result::Result<Response<FlightInfo>, Status> {
        let schema = query.into_builder().schema();
        metadata_info(query, &schema, request.into_inner())
    }

    async fn do_get_catalogs(
        &self,
        query: CommandGetCatalogs,
        _request: Request<Ticket>,
    ) -> std::result::Result<Response<DoGetStream>, Status> {
        let mut b = query.into_builder();
        b.append(CATALOG);
        Ok(answer(b.schema(), b.build()))
    }

    async fn get_flight_info_schemas(
        &self,
        query: CommandGetDbSchemas,
        request: Request<FlightDescriptor>,
    ) -> std::result::Result<Response<FlightInfo>, Status> {
        let schema = query.clone().into_builder().schema();
        metadata_info(query, &schema, request.into_inner())
    }

    async fn do_get_schemas(
        &self,
        query: CommandGetDbSchemas,
        _request: Request<Ticket>,
    ) -> std::result::Result<Response<DoGetStream>, Status> {
        let mut b = query.into_builder();
        b.append(CATALOG, SCHEMA);
        Ok(answer(b.schema(), b.build()))
    }

    async fn get_flight_info_tables(
        &self,
        query: CommandGetTables,
        request: Request<FlightDescriptor>,
    ) -> std::result::Result<Response<FlightInfo>, Status> {
        let schema = query.clone().into_builder().schema();
        metadata_info(query, &schema, request.into_inner())
    }

    async fn do_get_tables(
        &self,
        query: CommandGetTables,
        _request: Request<Ticket>,
    ) -> std::result::Result<Response<DoGetStream>, Status> {
        let mut b = query.into_builder();
        let unit = self.db.catalog.read().unwrap().unit();
        for (name, schema) in [
            ("tags", tags_schema(unit)),
            ("snapshot", snapshot_schema(unit)),
        ] {
            b.append(CATALOG, SCHEMA, name, "TABLE", &schema)
                .map_err(|e| Status::internal(e.to_string()))?;
        }
        Ok(answer(b.schema(), b.build()))
    }

    async fn get_flight_info_table_types(
        &self,
        query: CommandGetTableTypes,
        request: Request<FlightDescriptor>,
    ) -> std::result::Result<Response<FlightInfo>, Status> {
        metadata_info(query, &table_types_schema(), request.into_inner())
    }

    async fn do_get_table_types(
        &self,
        _query: CommandGetTableTypes,
        _request: Request<Ticket>,
    ) -> std::result::Result<Response<DoGetStream>, Status> {
        let schema = Arc::new(table_types_schema());
        let types: ArrayRef = Arc::new(StringArray::from(vec!["TABLE"]));
        Ok(answer(
            schema.clone(),
            RecordBatch::try_new(schema, vec![types]).map_err(FlightError::from),
        ))
    }

    async fn get_flight_info_sql_info(
        &self,
        query: CommandGetSqlInfo,
        request: Request<FlightDescriptor>,
    ) -> std::result::Result<Response<FlightInfo>, Status> {
        let schema = query.clone().into_builder(sql_info()).schema();
        metadata_info(query, &schema, request.into_inner())
    }

    async fn do_get_sql_info(
        &self,
        query: CommandGetSqlInfo,
        _request: Request<Ticket>,
    ) -> std::result::Result<Response<DoGetStream>, Status> {
        let b = query.into_builder(sql_info());
        Ok(answer(b.schema(), b.build()))
    }

    async fn do_get_fallback(
        &self,
        _request: Request<Ticket>,
        message: Any,
    ) -> std::result::Result<Response<DoGetStream>, Status> {
        Err(Status::unimplemented(format!(
            "{} is not supported",
            message.type_url
        )))
    }

    async fn register_sql_info(&self, _id: i32, _result: &SqlInfo) {}
}

fn table_types_schema() -> Schema {
    Schema::new(vec![Field::new("table_type", DataType::Utf8, false)])
}

fn tags_schema(unit: Unit) -> Schema {
    Schema::new(vec![
        Field::new("tag", DataType::Utf8, false),
        Field::new("codec", DataType::Utf8, false),
        Field::new("dev", DataType::Float64, false),
        Field::new("step", DataType::Float64, false),
        Field::new("max_gap", DataType::Int64, false),
        Field::new("description", DataType::Utf8, true),
        Field::new("unit", DataType::Utf8, true),
        // A JSON object, keys sorted: no map type, which needs DataFusion's nested functions
        // to query; `labels LIKE '%"area":"1"%'` finds a label.
        Field::new("labels", DataType::Utf8, true),
        // Null when unset; `stale` is null without it.
        Field::new("stale_after", DataType::Int64, true),
        Field::new("last", time_type(unit), true),
        Field::new("stale", DataType::Boolean, true),
    ])
}

fn snapshot_schema(unit: Unit) -> Schema {
    Schema::new(vec![
        Field::new("tag", DataType::Utf8, false),
        Field::new("t", time_type(unit), false),
        Field::new("value", DataType::Float64, true),
        Field::new("quality", DataType::Int64, false),
    ])
}

/// The schema of `recorded`, `interpolated` and `plot`. `quality` is null only where
/// `interpolated` falls outside the stored points.
fn points_schema(unit: Unit) -> Schema {
    Schema::new(vec![
        Field::new("t", time_type(unit), false),
        Field::new("value", DataType::Float64, true),
        Field::new("quality", DataType::Int64, true),
    ])
}

fn time_weighted_schema() -> Schema {
    Schema::new(vec![
        Field::new("average", DataType::Float64, true),
        Field::new("integral", DataType::Float64, false),
        Field::new("duration", DataType::Int64, false),
    ])
}

/// The schema of `stats`: the HTTP API's fields, times as timestamps.
fn stats_schema(unit: Unit) -> Schema {
    let float = |name| Field::new(name, DataType::Float64, true);
    let time = |name, null| Field::new(name, time_type(unit), null);
    Schema::new(vec![
        time("t", false),
        time("t_end", false),
        Field::new("count", DataType::Int64, false),
        float("event_average"),
        float("time_average"),
        float("min"),
        time("min_t", true),
        float("max"),
        time("max_t", true),
        float("range"),
        float("std_dev"),
        float("percent_good"),
    ])
}

/// The type of the `t` columns: timestamps in the data directory's unit, in UTC (stored times
/// count from the Unix epoch), so they compare with `now()` and timestamp literals.
fn time_type(unit: Unit) -> DataType {
    let unit = match unit {
        Unit::Seconds => TimeUnit::Second,
        Unit::Milliseconds => TimeUnit::Millisecond,
        Unit::Microseconds => TimeUnit::Microsecond,
        Unit::Nanoseconds => TimeUnit::Nanosecond,
    };
    DataType::Timestamp(unit, Some("UTC".into()))
}

/// Times in `unit` as a `t` column.
fn times(unit: Unit, t: impl IntoIterator<Item = i64>) -> ArrayRef {
    let t = Int64Array::from_iter_values(t);
    cast(&t, &time_type(unit)).expect("Int64 casts to any timestamp")
}

/// Nanoseconds in one `unit`.
fn nanos(unit: Unit) -> i128 {
    match unit {
        Unit::Seconds => 1_000_000_000,
        Unit::Milliseconds => 1_000_000,
        Unit::Microseconds => 1_000,
        Unit::Nanoseconds => 1,
    }
}

/// A time or duration argument as a whole number in `unit`: an integer as it is, a timestamp
/// (since the Unix epoch, a time without a zone as UTC) or an interval (without months, which
/// vary) converted exactly. An error if a timestamp or interval is not a whole number of
/// `unit` or does not fit in 64 bits; `None` if `v` is none of these.
/// How a time finer than the unit is taken: a range's start is rounded up and its end down,
/// which keeps exactly the stored points the range holds (they are whole units); an interval
/// must be exact.
#[derive(Clone, Copy)]
pub(crate) enum Round {
    Up,
    Down,
    Exact,
}

pub(crate) fn whole(v: &ScalarValue, unit: Unit, round: Round) -> Result<Option<i64>> {
    let ns = match v {
        ScalarValue::TimestampSecond(Some(x), _) => i128::from(*x) * 1_000_000_000,
        ScalarValue::TimestampMillisecond(Some(x), _) => i128::from(*x) * 1_000_000,
        ScalarValue::TimestampMicrosecond(Some(x), _) => i128::from(*x) * 1_000,
        ScalarValue::TimestampNanosecond(Some(x), _) => i128::from(*x),
        ScalarValue::IntervalMonthDayNano(Some(i)) if i.months == 0 => {
            i128::from(i.days) * 86_400_000_000_000 + i128::from(i.nanoseconds)
        }
        ScalarValue::IntervalDayTime(Some(i)) => {
            i128::from(i.days) * 86_400_000_000_000 + i128::from(i.milliseconds) * 1_000_000
        }
        v if v.data_type().is_integer() => {
            return match v.cast_to(&DataType::Int64)? {
                ScalarValue::Int64(x) => Ok(x),
                _ => Ok(None),
            };
        }
        _ => return Ok(None),
    };
    let (per, name) = (nanos(unit), unit.name());
    let t = match round {
        Round::Down => ns.div_euclid(per),
        Round::Up => -(-ns).div_euclid(per),
        Round::Exact if ns % per == 0 => ns / per,
        Round::Exact => {
            return plan_err!("{v} is not a whole number of {name}, the data directory's unit");
        }
    };
    i64::try_from(t).map(Some).map_err(|_| {
        plan_datafusion_err!("{v} is out of range in {name}, the data directory's unit")
    })
}

fn table(schema: Schema, columns: Vec<ArrayRef>) -> Result<MemTable> {
    let schema = Arc::new(schema);
    let batch = RecordBatch::try_new(schema.clone(), columns)?;
    MemTable::try_new(schema, vec![vec![batch]])
}

/// The `tags` table (the catalog, with each tag's `last` time and whether it is `stale` by the
/// server's clock now) and the `snapshot` table (each tag's current value, value null when
/// Bad).
fn tables(db: &Db, unit: Unit) -> Result<(MemTable, MemTable)> {
    let catalog: Vec<_> = {
        let c = db.catalog.read().unwrap();
        c.tags()
            .map(|(t, s)| (t.to_string(), s, c.metadata(t).unwrap().clone()))
            .collect()
    };
    let current: Vec<_> = {
        let store = db.store.lock().unwrap();
        catalog
            .iter()
            .filter_map(|(tag, _, _)| Some((tag.as_str(), store.snapshot.current(tag)?)))
            .collect()
    };
    let now = api::since_epoch(std::time::SystemTime::now(), unit);
    let last: Vec<Option<i64>> = {
        let at: std::collections::HashMap<&str, i64> =
            current.iter().map(|(tag, c)| (*tag, c.0.0)).collect();
        catalog
            .iter()
            .map(|c| at.get(c.0.as_str()).copied())
            .collect()
    };
    let after = |c: &(String, _, Metadata)| (c.2.stale_after != 0).then_some(c.2.stale_after);
    let tags = table(
        tags_schema(unit),
        vec![
            Arc::new(StringArray::from_iter_values(catalog.iter().map(|c| &c.0))),
            Arc::new(StringArray::from_iter_values(
                catalog.iter().map(|c| c.1.codec.name()),
            )),
            Arc::new(Float64Array::from_iter_values(
                catalog.iter().map(|c| c.1.dev),
            )),
            Arc::new(Float64Array::from_iter_values(
                catalog.iter().map(|c| c.1.step),
            )),
            Arc::new(Int64Array::from_iter_values(
                catalog.iter().map(|c| c.1.max_gap),
            )),
            Arc::new(StringArray::from_iter(catalog.iter().map(|c| {
                Some(c.2.description.as_str()).filter(|d| !d.is_empty())
            }))),
            Arc::new(StringArray::from_iter(
                catalog
                    .iter()
                    .map(|c| Some(c.2.unit.as_str()).filter(|u| !u.is_empty())),
            )),
            Arc::new(StringArray::from_iter(catalog.iter().map(|c| {
                let l = &c.2.labels;
                (!l.is_empty()).then(|| serde_json::to_string(l).expect("strings serialize"))
            }))),
            Arc::new(Int64Array::from_iter(catalog.iter().map(after))),
            cast(&Int64Array::from(last.clone()), &time_type(unit))?,
            Arc::new(BooleanArray::from_iter(catalog.iter().zip(&last).map(
                |(c, &last)| Some(Metadata::is_stale(last, now, after(c)?)),
            ))),
        ],
    )?;
    let mut names = StringBuilder::new();
    for (tag, _) in &current {
        names.append_value(tag);
    }
    let points: Vec<_> = current.iter().map(|c| c.1).collect();
    let [t, value, quality] = stored(unit, &points);
    let snapshot = table(
        snapshot_schema(unit),
        vec![Arc::new(names.finish()), t, value, quality],
    )?;
    Ok((tags, snapshot))
}

/// Stored points as `t`, `value` (null when Bad) and `quality` columns.
fn stored(unit: Unit, points: &[(Point, Quality)]) -> [ArrayRef; 3] {
    [
        times(unit, points.iter().map(|p| p.0.0)),
        Arc::new(Float64Array::from_iter(
            points.iter().map(|&((_, v), q)| (!is_bad(q)).then_some(v)),
        )),
        Arc::new(Int64Array::from_iter_values(
            points.iter().map(|p| i64::from(p.1)),
        )),
    ]
}

/// A historian query as a table function.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Recorded,
    Interpolated,
    Plot,
    TimeWeighted,
    Stats,
    Wide,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Recorded => "recorded",
            Kind::Interpolated => "interpolated",
            Kind::Plot => "plot",
            Kind::TimeWeighted => "time_weighted",
            Kind::Stats => "stats",
            Kind::Wide => "wide",
        }
    }

    /// The arguments after the tag.
    fn arguments(self) -> &'static str {
        match self {
            Kind::Recorded | Kind::TimeWeighted => "start, end",
            Kind::Interpolated => "start, end, interval",
            Kind::Plot => "start, end, intervals or interval",
            Kind::Stats => "start, end[, interval]",
            Kind::Wide => "start, end, interval, tag, ...",
        }
    }
}

struct Function {
    db: Arc<Db>,
    kind: Kind,
    /// The data directory's time unit.
    unit: Unit,
}

impl std::fmt::Debug for Function {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(self.kind.name())
    }
}

impl TableFunctionImpl for Function {
    fn call_with_args(&self, args: TableFunctionArgs) -> Result<Arc<dyn TableProvider>> {
        let kind = self.kind;
        let usage = || format!("{}(tag, {})", kind.name(), kind.arguments());
        let args = args.exprs();
        if let Kind::Wide = kind {
            return self.wide(args);
        }
        let numbers = kind.arguments().split(", ").count();
        // `stats`' interval is optional.
        let optional = matches!(kind, Kind::Stats) && args.len() == numbers;
        if args.len() != 1 + numbers && !optional {
            return plan_err!("expected {}", usage());
        }
        let tag = match &args[0] {
            Expr::Literal(ScalarValue::Utf8(Some(s)) | ScalarValue::LargeUtf8(Some(s)), _)
            | Expr::Literal(ScalarValue::Utf8View(Some(s)), _) => s.clone(),
            _ => return plan_err!("expected {}: the tag must be a string", usage()),
        };
        let unit = self.unit;
        let mut n = [0i64; 3];
        for (i, e) in args[1..].iter().enumerate() {
            let x = match e {
                Expr::Literal(v, _) => whole(v, unit, [Round::Up, Round::Down, Round::Exact][i])?,
                _ => None,
            };
            n[i] = match x {
                Some(x) => x,
                None => return plan_err!("expected {}: whole numbers or timestamps", usage()),
            };
        }
        let [start, end, mut x] = n;
        if optional {
            x = 0; // the whole range
        }
        if let Kind::Plot = kind {
            // A count of intervals, or an interval (a width).
            let width = matches!(
                args[3],
                Expr::Literal(
                    ScalarValue::IntervalMonthDayNano(_) | ScalarValue::IntervalDayTime(_),
                    _
                )
            );
            let (count, w) = if width {
                (None, Some(x))
            } else {
                (Some(x), None)
            };
            x = api::plot_intervals(start, end, count, w).map_err(DataFusionError::Plan)? as i64;
        }
        let db = self.db.clone();
        let table =
            tokio::task::block_in_place(move || query(&db, kind, unit, &tag, start, end, x))?;
        Ok(Arc::new(table))
    }
}

impl Function {
    /// `wide(start, end, interval, tag, ...)`: [`api::wide_of`] as a table, `t`, then each
    /// tag's value (null where Bad) and quality, named `<tag>` and `<tag>.q`.
    fn wide(&self, args: &[Expr]) -> Result<Arc<dyn TableProvider>> {
        let usage = "expected wide(start, end, interval, tag, ...)";
        let (unit, mut n) = (self.unit, [0i64; 3]);
        if args.len() < 4 {
            return plan_err!("{usage}");
        }
        for (i, e) in args[..3].iter().enumerate() {
            let x = match e {
                Expr::Literal(v, _) => whole(v, unit, [Round::Up, Round::Down, Round::Exact][i])?,
                _ => None,
            };
            n[i] = x.ok_or_else(|| plan_datafusion_err!("{usage}: whole numbers or timestamps"))?;
        }
        let mut tags = Vec::new();
        for e in &args[3..] {
            match e {
                Expr::Literal(ScalarValue::Utf8(Some(s)) | ScalarValue::LargeUtf8(Some(s)), _)
                | Expr::Literal(ScalarValue::Utf8View(Some(s)), _) => tags.push(s.clone()),
                _ => return plan_err!("{usage}: the tags must be strings"),
            }
        }
        let [start, end, interval] = n;
        let db = self.db.clone();
        let wide = tokio::task::block_in_place(move || {
            api::wide_of(&db, &tags, start, end, interval, MAX_VALUES)
        })
        .map_err(|e| DataFusionError::Plan(e.1))?;
        let mut fields = vec![Field::new("t", time_type(unit), false)];
        let mut columns = vec![times(unit, wide.times.iter().copied())];
        for (tag, column) in wide.tags.iter().zip(&wide.columns) {
            fields.push(Field::new(tag, DataType::Float64, true));
            fields.push(Field::new(format!("{tag}.q"), DataType::Int64, true));
            columns.push(Arc::new(Float64Array::from_iter(
                column.iter().map(|x| x.and_then(|x| x.0)),
            )));
            columns.push(Arc::new(Int64Array::from_iter(
                column.iter().map(|x| x.map(|x| i64::from(x.1))),
            )));
        }
        Ok(Arc::new(table(Schema::new(fields), columns)?))
    }
}

/// Runs a historian query, with the HTTP API's checks and answers (except that a Bad stored
/// point's value is null here, where the HTTP API gives it as stored). `x` is `plot`'s count
/// of intervals (checked), `interpolated`'s interval, or `stats`' (0 for the whole range).
fn query(
    db: &Db,
    kind: Kind,
    unit: Unit,
    tag: &str,
    start: i64,
    end: i64,
    x: i64,
) -> Result<MemTable> {
    let fail = |message: String| DataFusionError::Plan(message);
    let series = |db| api::series(db, tag, start, end).map_err(|e| fail(e.1));
    match kind {
        Kind::Recorded => table(
            points_schema(unit),
            stored(unit, &series(db)?.recorded(start, end)).into(),
        ),
        Kind::Plot => table(
            points_schema(unit),
            stored(
                unit,
                &api::plot_of(db, tag, start, end, x as usize).map_err(|e| fail(e.1))?,
            )
            .into(),
        ),
        Kind::Interpolated => {
            if x <= 0 {
                return Err(fail("interval must be a positive number".into()));
            }
            if end < start || (end as i128 - start as i128) / x as i128 >= MAX_VALUES as i128 {
                return Err(fail(format!(
                    "need start <= end and at most {MAX_VALUES} values"
                )));
            }
            let values = series(db)?.interpolated(start, end, x);
            table(
                points_schema(unit),
                vec![
                    times(unit, values.iter().map(|v| v.0)),
                    Arc::new(Float64Array::from_iter(
                        values.iter().map(|v| v.1.and_then(|a| a.0)),
                    )),
                    Arc::new(Int64Array::from_iter(
                        values.iter().map(|v| v.1.map(|a| i64::from(a.1))),
                    )),
                ],
            )
        }
        Kind::Stats => {
            let interval = (x != 0).then_some(x);
            let stats = api::stats_of(db, tag, start, end, interval).map_err(|e| fail(e.1))?;
            let floats = |f: fn(&api::Stats) -> Option<f64>| -> ArrayRef {
                Arc::new(Float64Array::from_iter(stats.iter().map(f)))
            };
            let at = |f: fn(&api::Stats) -> Option<i64>| -> Result<ArrayRef> {
                let t = Int64Array::from_iter(stats.iter().map(f));
                Ok(cast(&t, &time_type(unit))?)
            };
            table(
                stats_schema(unit),
                vec![
                    times(unit, stats.iter().map(|s| s.t)),
                    times(unit, stats.iter().map(|s| s.t_end)),
                    Arc::new(Int64Array::from_iter_values(
                        stats.iter().map(|s| s.count as i64),
                    )),
                    floats(|s| s.event_average),
                    floats(|s| s.time_average),
                    floats(|s| s.min),
                    at(|s| s.min_t)?,
                    floats(|s| s.max),
                    at(|s| s.max_t)?,
                    floats(|s| s.range),
                    floats(|s| s.std_dev),
                    floats(|s| s.percent_good),
                ],
            )
        }
        Kind::Wide => unreachable!("wide is answered by Function::wide"),
        Kind::TimeWeighted => {
            let (integral, duration) =
                api::time_weighted_of(db, tag, start, end).map_err(|e| fail(e.1))?;
            let average = (duration > 0).then(|| integral / duration as f64);
            table(
                time_weighted_schema(),
                vec![
                    Arc::new(Float64Array::from(vec![average])),
                    Arc::new(Float64Array::from(vec![integral])),
                    Arc::new(Int64Array::from(vec![duration])),
                ],
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_comes_as_bearer_or_basic_password() {
        let with = |v: &str| {
            let mut r = Request::new(());
            r.metadata_mut().insert("authorization", v.parse().unwrap());
            token(&r)
        };
        assert_eq!(with("Bearer abc "), Some("abc".into()));
        // "user:pa:ss", "x:t" without padding, ":"
        assert_eq!(with("Basic dXNlcjpwYTpzcw=="), Some("pa:ss".into()));
        assert_eq!(with("Basic eDp0"), Some("t".into()));
        assert_eq!(with("Basic Og=="), Some("".into()));
        assert_eq!(with("Basic !!!!"), None);
        assert_eq!(with("Basic dXNlcg=="), None); // no ':'
        assert_eq!(with("Digest x"), None);
        assert_eq!(token(&Request::new(())), None);
    }
}
