//! `vajradb-cli`: admin and offline tools. Import CSV series into a server or into a stopped
//! data directory, export tags as plain `(tag, t, value, quality)` files from either, inspect a
//! data or summary file, run the compression benchmark, and make API tokens for the server.
//! The commands are described in the user guide (docs/user/cli.md).

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::{
    Array, BooleanArray, Float64Array, Int64Array, RecordBatch, RecordBatchReader, StringArray,
    StringViewArray, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampNanosecondArray, TimestampSecondArray, UInt32Array,
};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use serde::{Deserialize, Serialize};
use vajradb::archive::Archive;
use vajradb::catalog::{Catalog, Codec, Settings, Unit, check_tag};
use vajradb::codec::{Point, default_step, noise, suggest_dev};
use vajradb::file::{CSV_EXPECTED, Format, ParquetWriter, Result, points_from_csv};
use vajradb::query::{self, Reading, Series};
use vajradb::snapshot::{Quality, Snapshot, is_bad};

mod bench;
mod http;
mod mcp;

const USAGE: &str = "usage:
  vajradb-cli import [--server URL | --dir DIR] [--tag TAG] [--codec C] [--dev D] [--step S]
                     [--max-gap G] [--batch N] [--format vortex|parquet] [--unit U]
                     [--max-ahead SECONDS] FILE...
                     (FILE: a CSV series, or a file export wrote, CSV or .parquet;
                     Parquet with the same columns from other tools too)
  vajradb-cli export [--server URL | --dir DIR] [--tag TAG]... [--page N] OUT
  vajradb-cli export [--server URL | --dir DIR] [--tag TAG]... [--page N]
                     --wide INTERVAL --start T --end T OUT
  vajradb-cli metadata [--server URL | --dir DIR] FILE
                     (FILE: tag metadata, a line per tag: tag<TAB>description<TAB>unit, then
                     optionally a label per column, key=value; vajradb-opcua browse
                     --metadata writes one)
  vajradb-cli settings [--server URL | --dir DIR] FILE
                     (FILE: tag settings, a PUT /tags JSON body per line, as suggest --out
                     writes them; each tag's max_gap is kept unless its line sets it)
  vajradb-cli compact --dir DIR [--format vortex|parquet]
  vajradb-cli delete --dir DIR --tag TAG [--format vortex|parquet]
  vajradb-cli purge --dir DIR [--format vortex|parquet]
  vajradb-cli inspect FILE
  vajradb-cli bench [FILE]
  vajradb-cli suggest [--server URL [--tag TAG] [--start T]] [--points N] [--out FILE] [FILE...]
                     (a dev and step for each tag from its noise: each CSV FILE as bench
                     reads it, else the server's lossless tags; --out writes them as
                     PUT /tags lines)
  vajradb-cli token --role read|write|admin [--name NAME] OUT
  vajradb-cli mcp [--server URL]   (MCP on stdin and stdout, relayed to the server's /mcp)

  --server  the server's URL, http:// or https:// (default: http://127.0.0.1:8650)
  --ca      PEM file of the CA certificates to trust for https:// (default: the public CAs)
  --token-file  file holding the server's API token (default: the VAJRADB_TOKEN variable)
  --dir     work on this data directory, offline, instead of a server: it must not be in use
            (import creates it if needed)
  --tag     the tag (default for import: each file's name without extension; for export:
            every tag; export takes it repeated, for several)
  --codec   swinging_door, pla, deadband or lossless: (re)define the tag before importing;
            without it the tag must exist
  --dev     the error bound (default 0)
  --step    the grid step (default: the largest power of ten no bigger than dev / 4)
  --max-gap the maximum time between stored points, in the file's time unit (default 0:
            none)
  --batch   points per write (default 10000)
  --page    export: about how many points (or values, with --wide) to read and write at a
            time (default 100000)
  --wide    export: one row per time, from --start to --end (whole numbers in the server's or
            directory's unit) every INTERVAL (the same unit), and a value and a quality column
            per tag, interpolated or held as GET /interpolated reads it; at most 100 tags
  --format  file format of the archive files import --dir, compact, delete or purge writes
            (default: vortex)
  --unit    import: the unit of the file's times, s, ms, us or ns (default: the unit an
            exported file names, else the server's or the directory's); they are converted to
            the server's or directory's unit, and a time that would lose precision or overflow
            is refused; a new directory is created in it
  --max-ahead  import: seconds a time may be ahead of this computer's clock; a file with one
            further ahead is refused, as the server refuses it (default 600; 0 turns the check
            off, for a deliberate import of future times: give the server --max-ahead 0 too)
  OUT       export: ends in .csv or .parquet; token: the new file the token goes in
  --role    what the token may do: read, write (readings) or admin (tags too)
  --name    who or what the token is for, kept in the tokens file
  --start   suggest: read the server's readings from this time on, a whole number in its unit
            (default: the first)
  --points  suggest: readings to read per tag from the server (default 100000)
  --out     suggest: the file to write the suggestions to, a PUT /tags JSON body per line";

/// The key of the metadata on an exported Parquet file's `t` column naming the unit of the
/// data directory it was exported from (`s`, `ms`, `us` or `ns`); a new directory an import of
/// it creates is in that unit.
const UNIT_KEY: &str = "vajradb:time_unit";
/// The time zone of an export's timestamps: times are since the Unix epoch, in UTC.
const UTC: &str = "UTC";
const DEFAULT_SERVER: &str = "http://127.0.0.1:8650";
/// The environment variable holding the API token when `--token-file` is not given.
const TOKEN_VAR: &str = "VAJRADB_TOKEN";

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_default();
    let run = |known: &[&str], f: fn(Args) -> Result<()>| {
        let a = Args::parse(args, known).map_err(|e| format!("{e}\n{USAGE}"))?;
        f(a)
    };
    let result = match command.as_str() {
        "import" => run(
            &[
                "--server",
                "--dir",
                "--tag",
                "--codec",
                "--dev",
                "--step",
                "--max-gap",
                "--batch",
                "--format",
                "--unit",
                "--max-ahead",
                "--ca",
                "--token-file",
            ],
            import,
        ),
        "export" => run(
            &[
                "--server",
                "--dir",
                "--tag",
                "--page",
                "--wide",
                "--start",
                "--end",
                "--ca",
                "--token-file",
            ],
            export,
        ),
        "settings" => run(
            &["--server", "--dir", "--ca", "--token-file"],
            |a| match &a.files[..] {
                [file] => settings(&a, file),
                _ => Err(format!("settings takes one file\n{USAGE}").into()),
            },
        ),
        "metadata" => run(
            &["--server", "--dir", "--ca", "--token-file"],
            |a| match &a.files[..] {
                [file] => metadata(&a, file),
                _ => Err(format!("metadata takes one file\n{USAGE}").into()),
            },
        ),
        "compact" => run(&["--dir", "--format"], compact),
        "delete" => run(&["--dir", "--tag", "--format"], delete),
        "purge" => run(&["--dir", "--format"], purge),
        "token" => run(&["--role", "--name"], token),
        "mcp" => run(&["--server", "--ca", "--token-file"], mcp::run),
        "inspect" => run(&[], |a| match &a.files[..] {
            [file] => inspect(file),
            _ => Err(format!("inspect takes one file\n{USAGE}").into()),
        }),
        "bench" => run(&[], |a| match &a.files[..] {
            [] => bench::run(None),
            [file] => bench::run(Some(file)),
            _ => Err(format!("bench takes at most one file\n{USAGE}").into()),
        }),
        "suggest" => run(
            &[
                "--server",
                "--tag",
                "--start",
                "--points",
                "--out",
                "--ca",
                "--token-file",
            ],
            suggest,
        ),
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("vajradb-cli: unknown command {command:?}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vajradb-cli: {e}");
            ExitCode::FAILURE
        }
    }
}

/// A command's options (`--name value`, an option given again adding a value) and its other
/// arguments.
struct Args {
    opts: HashMap<String, Vec<String>>,
    files: Vec<String>,
}

impl Args {
    /// Splits `args` into options, each of which must be in `known`, and the rest.
    fn parse(args: impl Iterator<Item = String>, known: &[&str]) -> Result<Args> {
        let mut a = Args {
            opts: HashMap::new(),
            files: Vec::new(),
        };
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            if !arg.starts_with("--") {
                a.files.push(arg);
            } else if known.contains(&arg.as_str()) {
                let value = args.next().ok_or(format!("{arg} needs a value"))?;
                a.opts.entry(arg).or_default().push(value);
            } else {
                return Err(format!("unknown option {arg:?}").into());
            }
        }
        Ok(a)
    }

    /// The option's last value.
    fn get(&self, name: &str) -> Option<&str> {
        self.opts.get(name)?.last().map(String::as_str)
    }

    /// Every value the option was given, in order.
    fn all(&self, name: &str) -> &[String] {
        self.opts.get(name).map_or(&[], Vec::as_slice)
    }

    /// The option's value parsed, or `default` if it is not given.
    fn num<T: std::str::FromStr>(&self, name: &str, default: T) -> Result<T>
    where
        T::Err: std::fmt::Display,
    {
        self.get(name).map_or(Ok(default), |v| {
            v.parse().map_err(|e| format!("{name}: {e}").into())
        })
    }

    /// The data directory to work on offline, if `--dir` is given (an error with `--server`).
    fn offline(&self) -> Result<Option<&Path>> {
        match (self.get("--dir"), self.get("--server")) {
            (Some(_), Some(_)) => Err("give --server or --dir, not both".into()),
            (dir, _) => Ok(dir.map(Path::new)),
        }
    }

    fn server(&self) -> Result<http::Server> {
        let token = match self.get("--token-file") {
            Some(file) => {
                let t = fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
                let t = t.trim();
                if t.is_empty() {
                    return Err(format!("{file}: empty").into());
                }
                Some(t.to_string())
            }
            None => std::env::var(TOKEN_VAR).ok().filter(|t| !t.is_empty()),
        };
        let url = self.get("--server").unwrap_or(DEFAULT_SERVER);
        http::Server::new(url, self.get("--ca"), token)
    }
}

/// A point as `POST /points` takes it.
#[derive(Serialize)]
struct In<'a> {
    tag: &'a str,
    t: i64,
    v: f64,
    q: Quality,
}

/// A reading from a file: its tag, point and quality, and its line (of a Parquet file, its
/// row, from 1).
type Row = (String, Point, Quality, usize);

/// A file to import, read a batch of rows at a time (see [`Input::read`]), so that memory
/// holds a batch, not the file.
struct Input {
    file: String,
    /// The tag of a plain CSV series; `None` for an exported file, whose rows name their tags.
    tag: Option<String>,
    /// The unit of its times, if known.
    unit: Option<Unit>,
    /// The unit of the data directory it was exported from, if known: `unit`, except for a
    /// Parquet export of a directory in seconds, whose times are milliseconds (see [`rows`]).
    /// A new directory is created in it.
    dir_unit: Option<Unit>,
    parquet: bool,
}

impl Input {
    /// `file` to import, reading no more of it than its header (or Parquet schema): a plain
    /// CSV series of `tag` (default: the file's name without extension) with times in `unit`,
    /// or a file `export` wrote, with times in the unit it names, else in `unit`. An error if
    /// `tag` is given for an exported file, or `unit` disagrees with the unit it names.
    fn open(file: &str, tag: Option<&str>, unit: Option<Unit>) -> Result<Input> {
        let parquet = file.ends_with(".parquet");
        let open = || File::open(file).map_err(|e| format!("{file}: {e}"));
        // An exported file: Parquet, or CSV with an export's header.
        let mut dir_unit = None;
        let named = if parquet {
            let schema = vajradb::file::read_parquet_batches(open()?, 1)?.schema();
            let t = schema.field_with_name("t").ok();
            let unit = t.and_then(|t| time_unit(t.data_type()));
            let dir = t.and_then(|t| t.metadata().get(UNIT_KEY));
            dir_unit = dir.and_then(|u| Unit::from_name(u));
            Some(unit.ok_or_else(|| format!("{file}: {}", export_expected()))?)
        } else {
            let mut first = String::new();
            BufReader::new(open()?).read_line(&mut first)?;
            export_unit(&first)
        };
        let Some(named) = named else {
            let tag = match tag {
                Some(tag) => tag.to_string(),
                None => (Path::new(file).file_stem())
                    .ok_or_else(|| format!("{file}: no file name"))?
                    .to_string_lossy()
                    .into_owned(),
            };
            check_tag(&tag)?;
            let (file, tag) = (file.to_string(), Some(tag));
            return Ok(Input {
                file,
                tag,
                unit,
                dir_unit: unit,
                parquet,
            });
        };
        if tag.is_some() {
            return Err(format!("{file}: --tag: the file names its tags").into());
        }
        let unit = match (named, unit) {
            (Some(f), Some(u)) if f != u => {
                let (f, u) = (f.name(), u.name());
                return Err(format!("{file}: its times are in {f}, not {u} as --unit says").into());
            }
            (f, u) => f.or(u),
        };
        let file = file.to_string();
        Ok(Input {
            file,
            tag: None,
            unit,
            dir_unit: dir_unit.or(unit),
            parquet,
        })
    }

    /// Reads the file from the start, calling `f` with its rows in batches of at most `batch`
    /// rows, in file order. An error, naming the file and the line or row, for a row that does
    /// not parse, a tag's time that is not after its last one, or an error from `f`; `f` has
    /// then been called with the batches before it.
    fn read(&self, batch: usize, mut f: impl FnMut(&[Row]) -> Result<()>) -> Result<()> {
        let mut rows = Rows {
            batch: batch.max(1),
            rows: Vec::new(),
            last: HashMap::new(),
        };
        let read = match self.parquet {
            true => self.read_parquet(&mut rows, &mut f),
            false => self.read_csv(&mut rows, &mut f),
        };
        (read.and_then(|()| rows.flush(&mut f))).map_err(|e| format!("{}: {e}", self.file).into())
    }

    fn read_csv(&self, rows: &mut Rows, f: &mut dyn FnMut(&[Row]) -> Result<()>) -> Result<()> {
        let mut n = 0;
        let lines = BufReader::new(File::open(&self.file)?).lines();
        for (i, line) in lines.enumerate() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let row = match &self.tag {
                Some(tag) => match vajradb::file::point_from_csv(&line, n) {
                    Some((p, q)) => Some((tag.clone(), p, q)),
                    None if i == 0 => continue, // a header
                    None => return Err(format!("line {}: {CSV_EXPECTED}", i + 1).into()),
                },
                None if i == 0 => continue, // the export's header
                None => export_row(&line),
            };
            let (tag, p, q) = row.ok_or(format!("line {}: expected `{EXPORT_COLUMNS}`", i + 1))?;
            rows.push((tag, p, q, i + 1), f)?;
            n += 1;
        }
        Ok(())
    }

    fn read_parquet(&self, rows: &mut Rows, f: &mut dyn FnMut(&[Row]) -> Result<()>) -> Result<()> {
        let mut n = 0;
        let file = File::open(&self.file)?;
        for b in vajradb::file::read_parquet_batches(file, rows.batch)? {
            let b = b?;
            let col = |name| b.column_by_name(name).ok_or_else(export_expected);
            if b.columns().iter().any(|c| c.logical_null_count() > 0) {
                return Err(format!("{}: a value is missing", export_expected()).into());
            }
            let tag = strings(col("tag")?.as_ref());
            let t = times(col("t")?.as_ref());
            let v = col("value")?.as_any().downcast_ref::<Float64Array>();
            let q = col("quality")?.as_any().downcast_ref::<UInt32Array>();
            let (Some(tag), Some(t), Some(v), Some(q)) = (tag, t, v, q) else {
                return Err(export_expected().into());
            };
            for (i, &t) in t.iter().enumerate() {
                n += 1;
                if !v.value(i).is_finite() {
                    return Err(format!("row {n}: the value is not finite").into());
                }
                let p = (t, v.value(i));
                rows.push((tag[i].to_string(), p, q.value(i), n), f)?;
            }
        }
        Ok(())
    }

    /// `t`, a time in the file at `line` (of a Parquet file, the row), in `to`: converted exactly (see
    /// [`Unit::convert`]) if the file's unit and `to` are known, else as it is. An error naming
    /// the line if it cannot be.
    fn time(&self, t: i64, line: usize, to: Option<Unit>) -> Result<i64> {
        let (Some(from), Some(to)) = (self.unit, to) else {
            return Ok(t);
        };
        from.convert(t, to).ok_or_else(|| {
            let at = if self.parquet { "row" } else { "line" };
            format!("{at} {line}: time {t} {} {}", from.name(), why(from, to)).into()
        })
    }

    /// `settings` with `max_gap`, which is in the file's unit, in `to`, as [`Input::time`].
    fn settings(&self, settings: Option<Settings>, to: Option<Unit>) -> Result<Option<Settings>> {
        let (Some(s), Some(from), Some(to)) = (settings, self.unit, to) else {
            return Ok(settings);
        };
        let max_gap = from.convert(s.max_gap, to).ok_or_else(|| {
            let (gap, from_name) = (s.max_gap, from.name());
            format!("--max-gap {gap} {from_name} {}", why(from, to))
        })?;
        Ok(Some(Settings { max_gap, ..s }))
    }
}

/// The latest time an import takes, in `unit`: `--max-ahead` seconds (default 600) after
/// this computer's clock; `None` with `--max-ahead 0`, which takes any time.
fn latest(a: &Args, unit: Unit) -> Result<Option<i64>> {
    let secs: u64 = a.num("--max-ahead", 600)?;
    if secs == 0 {
        return Ok(None);
    }
    let at = std::time::SystemTime::now() + std::time::Duration::from_secs(secs);
    let nanos = at.duration_since(std::time::UNIX_EPOCH)?.as_nanos();
    let per = unit.convert(1, Unit::Nanoseconds).unwrap() as u128;
    Ok(Some((nanos / per) as i64))
}

/// Why a time in `from` cannot be in `to`: from a finer unit, a remainder; from a coarser, an
/// overflow.
fn why(from: Unit, to: Unit) -> String {
    match from.convert(1, to) {
        None => format!(
            "is not a whole number of {}; times are never rounded",
            to.name()
        ),
        Some(_) => format!("does not fit in {}", to.name()),
    }
}

/// Rows read from a file, handed on in batches.
struct Rows {
    batch: usize,
    rows: Vec<Row>,
    /// Each tag's last time.
    last: HashMap<String, i64>,
}

impl Rows {
    /// Adds a row, calling `f` with the batch once it is full; an error unless the row's time
    /// is after its tag's last one.
    fn push(&mut self, row: Row, f: &mut dyn FnMut(&[Row]) -> Result<()>) -> Result<()> {
        let (t, at) = (row.1.0, row.3);
        match self.last.get_mut(&row.0) {
            Some(last) if t <= *last => {
                return Err(format!("line {at}: timestamps must strictly increase").into());
            }
            Some(last) => *last = t,
            None => drop(self.last.insert(row.0.clone(), t)),
        }
        self.rows.push(row);
        if self.rows.len() >= self.batch {
            self.flush(f)?;
        }
        Ok(())
    }

    fn flush(&mut self, f: &mut dyn FnMut(&[Row]) -> Result<()>) -> Result<()> {
        if !self.rows.is_empty() {
            f(&self.rows)?;
            self.rows.clear();
        }
        Ok(())
    }
}

/// A tag to import into: its settings, if `--codec` defines it, and its number of readings.
struct Tag {
    name: String,
    settings: Option<Settings>,
    points: usize,
}

/// Reads every file through once, writing nothing, and gives the tags in the order they first
/// appear, with `settings` (`max_gap` in `to`). An error for the first bad line, tag, or time
/// that cannot be converted to `to` (with `None`, times are not converted) or is after
/// `latest` (in the target's unit), so that an import that fails here has written nothing.
fn check(
    inputs: &[Input],
    to: Option<Unit>,
    settings: Option<Settings>,
    batch: usize,
    latest: Option<i64>,
) -> Result<Vec<Tag>> {
    let mut tags: Vec<Tag> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for input in inputs {
        let settings = input.settings(settings, to)?;
        input.read(batch, |rows| {
            for (tag, (t, _), _, at) in rows {
                let k = match index.get(tag) {
                    Some(&k) => k,
                    None => {
                        check_tag(tag)?;
                        index.insert(tag.clone(), tags.len());
                        tags.push(Tag {
                            name: tag.clone(),
                            settings,
                            points: 0,
                        });
                        tags.len() - 1
                    }
                };
                tags[k].points += 1;
                let t = input.time(*t, *at, to)?;
                if latest.is_some_and(|latest| t > latest) {
                    let what = if input.parquet { "row" } else { "line" };
                    return Err(format!(
                        "{what} {at}: time {t} is more than --max-ahead ahead of the clock \
                         (--max-ahead 0 imports it)"
                    )
                    .into());
                }
            }
            Ok(())
        })?;
    }
    Ok(tags)
}

/// What an exported file must hold, for error messages.
fn export_expected() -> String {
    format!("expected the columns {EXPORT_COLUMNS} as export writes them")
}

/// The unit of an exported Parquet file's `t` column of type `t`: a timestamp's unit, `None`
/// for a 64-bit integer (an export from before the unit was recorded); `None` for any other
/// type.
fn time_unit(t: &DataType) -> Option<Option<Unit>> {
    match t {
        DataType::Timestamp(TimeUnit::Second, _) => Some(Some(Unit::Seconds)),
        DataType::Timestamp(TimeUnit::Millisecond, _) => Some(Some(Unit::Milliseconds)),
        DataType::Timestamp(TimeUnit::Microsecond, _) => Some(Some(Unit::Microseconds)),
        DataType::Timestamp(TimeUnit::Nanosecond, _) => Some(Some(Unit::Nanoseconds)),
        DataType::Int64 => Some(None),
        _ => None,
    }
}

/// The values of a column of text: Utf8, LargeUtf8, Utf8View or a dictionary of these (with
/// keys of any integer type); `None` for any other type. Nulls come back empty.
fn strings(c: &dyn Array) -> Option<Vec<&str>> {
    let empty = Option::unwrap_or_default;
    Some(match c.data_type() {
        DataType::Utf8 => c.as_string::<i32>().iter().map(empty).collect(),
        DataType::LargeUtf8 => c.as_string::<i64>().iter().map(empty).collect(),
        DataType::Utf8View => c.as_string_view().iter().map(empty).collect(),
        DataType::Dictionary(_, _) => {
            let d = c.as_any_dictionary();
            let values = strings(d.values().as_ref())?;
            d.normalized_keys().into_iter().map(|k| values[k]).collect()
        }
        _ => return None,
    })
}

/// The values of a `t` column of a type [`time_unit`] takes.
fn times(t: &dyn Array) -> Option<&[i64]> {
    let t = t.as_any();
    let values = if let Some(t) = t.downcast_ref::<TimestampSecondArray>() {
        t.values()
    } else if let Some(t) = t.downcast_ref::<TimestampMillisecondArray>() {
        t.values()
    } else if let Some(t) = t.downcast_ref::<TimestampMicrosecondArray>() {
        t.values()
    } else if let Some(t) = t.downcast_ref::<TimestampNanosecondArray>() {
        t.values()
    } else {
        t.downcast_ref::<Int64Array>()?.values()
    };
    Some(values)
}

/// A row of an exported CSV file: `tag,t,value,quality` (the tag quoted if it holds a comma
/// or quote, the quality a decimal status code, the value finite); `None` if it is not one.
fn export_row(line: &str) -> Option<(String, Point, Quality)> {
    let (tag, rest) = csv_tag(line)?;
    let [t, v, q] = rest.split(',').collect::<Vec<_>>()[..] else {
        return None;
    };
    let t: i64 = t.trim().parse().ok()?;
    let v: f64 = v.trim().parse().ok().filter(|v: &f64| v.is_finite())?;
    let q: Quality = q.trim().parse().ok()?;
    Some((tag, (t, v), q))
}

/// A page of an export: points and their qualities.
type Page = Vec<(Point, Quality)>;

/// About how many points `export` reads at a time, unless `--page` says otherwise.
const PAGE: usize = 100_000;

/// The columns of an exported file. An exported CSV file's header line names them, with the
/// unit of its times in the time column's name (see [`export_header`]).
const EXPORT_COLUMNS: &str = "tag,t,value,quality";

/// The header line of an exported CSV file with times in `unit`: `tag,t_ms,value,quality`
/// for milliseconds.
fn export_header(unit: Unit) -> String {
    format!("tag,t_{},value,quality", unit.name())
}

/// If `line` is an exported CSV file's header, the unit of its times: `None` for
/// [`EXPORT_COLUMNS`] as is, the header of an export from before the unit was named.
fn export_unit(line: &str) -> Option<Option<Unit>> {
    let rest = line.trim().strip_prefix("tag,")?;
    let t = rest.strip_suffix(",value,quality")?;
    if t == "t" {
        return Some(None);
    }
    Some(Some(Unit::from_name(t.strip_prefix("t_")?)?))
}

/// A tag's metadata as `PUT /tags` takes it: a field left out stays as it is.
#[derive(Debug, PartialEq, Serialize)]
struct TagMetadata {
    tag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    labels: Option<std::collections::BTreeMap<String, String>>,
}

/// A tag metadata file: a line per tag, `tag<TAB>description<TAB>unit`, then a label per
/// column, `key=value`; blank lines and lines starting with `#` skipped. An empty field, and
/// labels when there are none, leave the tag's as they are; labels given replace its labels.
/// An error naming the line on an empty tag, a label without `=`, or a tag listed twice.
fn metadata_file(text: &str) -> Result<Vec<TagMetadata>> {
    let mut out: Vec<TagMetadata> = vec![];
    let mut seen = std::collections::HashSet::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let at = |m: String| format!("line {}: {m}", i + 1);
        let mut fields = line.split('\t');
        let tag = fields.next().unwrap_or_default().trim();
        if tag.is_empty() || !seen.insert(tag.to_string()) {
            return Err(at(format!("empty or repeated tag {tag:?}")).into());
        }
        let set = |f: Option<&str>| f.map(str::trim).filter(|f| !f.is_empty()).map(String::from);
        let (description, unit) = (set(fields.next()), set(fields.next()));
        let labels = fields
            .map(|l| {
                let (k, v) = l
                    .split_once('=')
                    .ok_or(at(format!("{l:?} is not key=value")))?;
                Ok((k.trim().to_string(), v.trim().to_string()))
            })
            .collect::<Result<std::collections::BTreeMap<_, _>>>()?;
        out.push(TagMetadata {
            tag: tag.to_string(),
            description,
            unit,
            labels: (!labels.is_empty()).then_some(labels),
        });
    }
    Ok(out)
}

/// Loads a tag metadata file ([`metadata_file`]) into a server's catalog, or with `--dir` into
/// a stopped data directory's, after checking the whole file; tags not in the catalog are
/// skipped and named.
fn metadata(a: &Args, file: &str) -> Result<()> {
    let text = fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    let lines = metadata_file(&text).map_err(|e| format!("{file}: {e}"))?;
    let (set, skipped) = match a.offline()? {
        Some(dir) => metadata_offline(dir, &lines)?,
        None => {
            let server = a.server()?;
            let known: Vec<TagSettings> =
                serde_json::from_slice(&server.send("GET", "/tags", b"")?)?;
            let known: std::collections::HashSet<String> =
                known.into_iter().map(|t| t.tag).collect();
            let (mut set, mut skipped) = (0, vec![]);
            for m in &lines {
                if !known.contains(&m.tag) {
                    skipped.push(m.tag.as_str());
                } else if m.description.is_some() || m.unit.is_some() || m.labels.is_some() {
                    server.send("PUT", "/tags", &serde_json::to_vec(m)?)?;
                    set += 1;
                }
            }
            (set, skipped)
        }
    };
    println!("{set} tags' metadata set");
    if !skipped.is_empty() {
        println!("not in the catalog, skipped: {}", skipped.join(", "));
    }
    Ok(())
}

/// Sets `lines`' metadata in the stopped data directory `dir`, locked as `import --dir` locks
/// it, as the server's `PUT /tags` would: a field given replaces the tag's, one left out stays.
/// Every tag's new metadata is checked ([`vajradb::catalog::Metadata::check`]) before any is written. Returns how
/// many tags were set, and the tags not in the catalog.
fn metadata_offline<'a>(dir: &Path, lines: &'a [TagMetadata]) -> Result<(usize, Vec<&'a str>)> {
    if !dir.join("catalog.tsv").exists() && !dir.join("time_unit").exists() {
        return Err(format!("{}: no such data directory", dir.display()).into());
    }
    let _lock = vajradb::lock(dir)?;
    let mut catalog = Catalog::open_in(dir, None)?;
    let (mut changes, mut skipped) = (vec![], vec![]);
    for m in lines {
        let Some(old) = catalog.metadata(&m.tag) else {
            skipped.push(m.tag.as_str());
            continue;
        };
        if m.description.is_none() && m.unit.is_none() && m.labels.is_none() {
            continue;
        }
        let mut new = old.clone();
        if let Some(d) = &m.description {
            new.description = d.clone();
        }
        if let Some(u) = &m.unit {
            new.unit = u.clone();
        }
        if let Some(l) = &m.labels {
            new.labels = l.clone();
        }
        new.check().map_err(|e| format!("{}: {e}", m.tag))?;
        changes.push((m.tag.as_str(), new));
    }
    // ponytail: the catalog is rewritten once per tag; one rewrite for all if files of many
    // thousands of tags make this slow.
    let set = changes.len();
    for (tag, new) in changes {
        catalog.define(tag, None, Some(new))?;
    }
    Ok((set, skipped))
}

/// Tag settings as `PUT /tags` takes them and `GET /tags` gives them; `max_gap` left out of
/// a `PUT` body when it is `None`.
#[derive(Serialize, Deserialize)]
struct TagSettings {
    tag: String,
    codec: String,
    dev: f64,
    step: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_gap: Option<i64>,
}

impl TagSettings {
    /// These settings for the catalog, `max_gap` as given or else `keep`, 0 for a new tag; an
    /// error for an unknown codec, a bad tag name or settings the catalog refuses.
    fn settings(&self, keep: Option<i64>) -> Result<Settings> {
        check_tag(&self.tag)?;
        let codec = Codec::from_name(&self.codec).ok_or(format!("no codec {:?}", self.codec))?;
        let s = Settings {
            codec,
            dev: self.dev,
            step: self.step,
            max_gap: self.max_gap.or(keep).unwrap_or(0),
        };
        s.check()?;
        Ok(s)
    }
}

/// A settings file: a `PUT /tags` body per line with `tag`, `codec`, `dev`, `step` and
/// optionally `max_gap` (in the server's or directory's unit), as `suggest --out` writes it;
/// blank lines skipped. An error naming the line on a line that does not parse, settings the
/// catalog refuses, or a tag listed twice.
fn settings_file(text: &str) -> Result<Vec<TagSettings>> {
    let mut out = vec![];
    let mut seen = std::collections::HashSet::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let at = |m: String| format!("line {}: {m}", i + 1);
        let v: serde_json::Value = serde_json::from_str(line).map_err(|e| at(e.to_string()))?;
        let fields = ["tag", "codec", "dev", "step", "max_gap"];
        if let Some(f) = (v.as_object().into_iter().flatten()).find(|f| !fields.contains(&&f.0[..]))
        {
            return Err(at(format!("{:?}: a settings line holds only {fields:?}", f.0)).into());
        }
        let t: TagSettings = serde_json::from_value(v).map_err(|e| at(e.to_string()))?;
        t.settings(None).map_err(|e| at(e.to_string()))?;
        if !seen.insert(t.tag.clone()) {
            return Err(at(format!("repeated tag {:?}", t.tag)).into());
        }
        out.push(t);
    }
    Ok(out)
}

/// Loads a settings file ([`settings_file`]) into a server's catalog, or with `--dir` into a
/// stopped data directory's (locked), after checking the whole file: each tag defined or its
/// settings changed, as `PUT /tags` does, its `max_gap` kept unless the line sets it.
fn settings(a: &Args, file: &str) -> Result<()> {
    let text = fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    let lines = settings_file(&text).map_err(|e| format!("{file}: {e}"))?;
    let new = match a.offline()? {
        Some(dir) => {
            if !dir.join("catalog.tsv").exists() && !dir.join("time_unit").exists() {
                return Err(format!("{}: no such data directory", dir.display()).into());
            }
            let _lock = vajradb::lock(dir)?;
            let mut catalog = Catalog::open_in(dir, None)?;
            let changes = (lines.iter())
                .map(|t| {
                    let old = catalog.get(&t.tag);
                    let s = t.settings(old.map(|o| o.max_gap));
                    s.map(|s| (t.tag.as_str(), s, old.is_none()))
                        .map_err(|e| format!("{}: {e}", t.tag))
                })
                .collect::<std::result::Result<Vec<_>, _>>()?;
            // ponytail: the catalog is rewritten once per tag, as `metadata --dir` does.
            for (tag, s, _) in &changes {
                catalog.define(tag, Some(*s), None)?;
            }
            changes.iter().filter(|c| c.2).count()
        }
        None => {
            let server = a.server()?;
            let known: Vec<TagSettings> =
                serde_json::from_slice(&server.send("GET", "/tags", b"")?)?;
            let gaps: HashMap<String, Option<i64>> =
                known.into_iter().map(|t| (t.tag, t.max_gap)).collect();
            let mut new = 0;
            for t in &lines {
                let body = TagSettings {
                    tag: t.tag.clone(),
                    codec: t.codec.clone(),
                    dev: t.dev,
                    step: t.step,
                    max_gap: t.max_gap.or(gaps.get(&t.tag).copied().flatten()),
                };
                new += usize::from(!gaps.contains_key(&t.tag));
                server.send("PUT", "/tags", &serde_json::to_vec(&body)?)?;
            }
            new
        }
    };
    println!("{} tags' settings set, {new} of them new", lines.len());
    Ok(())
}

/// A point as `GET /recorded` gives it.
#[derive(Deserialize)]
struct Out {
    t: i64,
    v: Option<f64>,
    q: Option<Quality>,
}

fn import(a: Args) -> Result<()> {
    if a.files.is_empty() {
        return Err(format!("import needs a file\n{USAGE}").into());
    }
    if a.get("--tag").is_some() && a.files.len() > 1 {
        return Err("--tag needs exactly one file".into());
    }
    let settings = match a.get("--codec") {
        None => None,
        Some(name) => {
            let codec = Codec::from_name(name).ok_or_else(|| format!("no codec {name:?}"))?;
            let dev = a.num("--dev", 0.0)?;
            let step = match codec {
                Codec::Lossless => 0.0,
                _ => a.num("--step", default_step(dev))?,
            };
            let max_gap = a.num("--max-gap", 0)?;
            let s = Settings {
                codec,
                dev,
                step,
                max_gap,
            };
            s.check()?;
            Some(s)
        }
    };
    let batch = a.num("--batch", 10_000usize)?.max(1);
    let unit = match a.get("--unit") {
        None => None,
        Some(u) => Some(Unit::from_name(u).ok_or(format!("--unit: no unit {u:?}"))?),
    };
    let inputs = (a.files.iter())
        .map(|file| Input::open(file, a.get("--tag"), unit))
        .collect::<Result<Vec<_>>>()?;
    if let Some(dir) = a.offline()? {
        let format = match a.get("--format") {
            None => Format::Vortex,
            Some(f) => Format::ALL
                .into_iter()
                .find(|x| x.extension() == f)
                .ok_or(format!("--format: no format {f:?}"))?,
        };
        // A new directory is in --unit, else in the unit the first file to name one names.
        let unit = unit.or_else(|| inputs.iter().find_map(|i| i.dir_unit));
        return import_offline(dir, settings, format, unit, &inputs, batch, &a);
    }
    if a.get("--format").is_some() {
        return Err("--format is only for --dir".into());
    }
    let server = a.server()?;
    let checked = a.num("--max-ahead", 600u64)? > 0;
    let server_unit = match checked || inputs.iter().any(|i| i.unit.is_some()) {
        true => {
            let have = server.unit()?;
            Some(Unit::from_name(&have).ok_or(format!("the server's time unit {have:?}"))?)
        }
        false => None,
    };
    let to = server_unit.filter(|_| inputs.iter().any(|i| i.unit.is_some()));
    // Times not converted are sent as they are, so they are in the server's unit either way.
    let latest = match server_unit {
        Some(u) => latest(&a, u)?,
        None => None,
    };
    // First every file is checked, then read again and sent, so that a bad line or time
    // anywhere means nothing is sent, with memory for a batch, not a file.
    let tags = check(&inputs, to, settings, batch, latest)?;
    for tag in &tags {
        if let Some(s) = tag.settings {
            let body = TagSettings {
                tag: tag.name.clone(),
                codec: s.codec.name().to_string(),
                dev: s.dev,
                step: s.step,
                max_gap: Some(s.max_gap),
            };
            server.send("PUT", "/tags", &serde_json::to_vec(&body)?)?;
        }
    }
    for input in &inputs {
        input.read(batch, |rows| {
            let body = (rows.iter())
                .map(|(tag, (t, v), q, at)| {
                    let t = input.time(*t, *at, to)?;
                    Ok(In {
                        tag,
                        t,
                        v: *v,
                        q: *q,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            server.send("POST", "/points", &serde_json::to_vec(&body)?)?;
            Ok(())
        })?;
    }
    for tag in &tags {
        println!("{}: {} points", tag.name, tag.points);
    }
    Ok(())
}

/// How many points an offline import writes between seals, so that the snapshot's unsealed
/// points, which it holds in memory, stay bounded.
const SEAL_EVERY: usize = 1_000_000;

/// Writes the files into the stopped data directory `dir`, creating it if needed (in `unit`,
/// if given), as the server would store them, sealing every [`SEAL_EVERY`] points and at the
/// end. With `settings`, defines (or redefines) each tag first; without, each tag must be in
/// the catalog. Times (and `max_gap`) are converted to the directory's unit. Every file is
/// checked first (see [`check`]); if one fails, nothing is written.
fn import_offline(
    dir: &Path,
    settings: Option<Settings>,
    format: Format,
    unit: Option<Unit>,
    inputs: &[Input],
    batch: usize,
    a: &Args,
) -> Result<()> {
    let mut tags = Vec::new();
    let mut to = None;
    let mut d = Dir::open(dir, format, unit, |catalog| {
        to = Some(catalog.unit());
        tags = check(inputs, to, settings, batch, latest(a, catalog.unit())?)?;
        for tag in &tags {
            if tag.settings.is_none() && catalog.get(&tag.name).is_none() {
                let tag = &tag.name;
                return Err(format!("{tag}: not in the catalog; give --codec to define it").into());
            }
        }
        for tag in &tags {
            if let Some(s) = tag.settings {
                catalog.set(&tag.name, s)?;
            }
        }
        Ok(())
    })?;
    let Dir {
        snapshot, archive, ..
    } = &mut d;
    let mut unsealed = 0;
    for input in inputs {
        input.read(batch, |rows| {
            let chunk = (rows.iter())
                .map(|(tag, (t, v), q, at)| Ok((tag.as_str(), (input.time(*t, *at, to)?, *v), *q)))
                .collect::<Result<Vec<_>>>()?;
            snapshot.write(&chunk)?;
            unsealed += chunk.len();
            if unsealed >= SEAL_EVERY {
                snapshot.seal(|blocks| archive.write(blocks))?;
                unsealed = 0;
            }
            Ok(())
        })?;
    }
    for tag in &tags {
        println!("{}: {} points", tag.name, tag.points);
    }
    snapshot.seal(|blocks| archive.write(blocks))
}

/// A stopped data directory, opened as the server opens it and locked while this lives.
struct Dir {
    _lock: File,
    catalog: Catalog,
    archive: Archive,
    snapshot: Snapshot,
}

impl Dir {
    /// Locks and opens `dir`, creating it if needed, in `unit` if given (`unit` is ignored
    /// for an existing directory); new archive files are in `format`. Calls `prepare` with
    /// the catalog before opening the rest, to check or set tags.
    fn open(
        dir: &Path,
        format: Format,
        unit: Option<Unit>,
        prepare: impl FnOnce(&mut Catalog) -> Result<()>,
    ) -> Result<Dir> {
        let lock = vajradb::lock(dir)?;
        // A directory is new until it has a catalog or a unit (see `Catalog::open_in`).
        let new = !dir.join("catalog.tsv").exists() && !dir.join("time_unit").exists();
        let mut catalog = Catalog::open_in(dir, unit.filter(|_| new))?;
        prepare(&mut catalog)?;
        let archive = Archive::open(&dir.join("archive"), format)?;
        let known: HashMap<String, Settings> =
            catalog.tags().map(|(t, s)| (t.to_string(), s)).collect();
        let sealed: Vec<_> = known
            .keys()
            .filter_map(|tag| Some((tag.clone(), archive.summaries(tag).last()?.last)))
            .collect();
        let snapshot = Snapshot::open(
            &dir.join("snapshot"),
            move |t| known.get(t).copied(),
            sealed,
        )?;
        Ok(Dir {
            _lock: lock,
            catalog,
            archive,
            snapshot,
        })
    }
}

/// Compacts a stopped data directory: seals what its snapshot holds, as the server does on
/// stopping, then folds every late file into the archive's data files ([`Archive::compact`]),
/// and says how many it folded in.
fn compact(a: Args) -> Result<()> {
    let mut d = stopped(&a, "compact")?;
    // Sealed first, so the snapshot holds no late points and answers stay bit for bit.
    d.snapshot.seal(|blocks| d.archive.write(blocks))?;
    let late = d.archive.late_files();
    d.archive
        .compact(|tag| d.catalog.get(tag).map(|s| s.codec))?;
    println!("folded {late} late files into the archive");
    Ok(())
}

/// Deletes a tag in a stopped data directory as the server does (`DELETE /tags`): seals, so
/// its unsealed points leave the log, hides its history in the archive, forgets its current
/// value, then removes it from the catalog. An unknown tag is an error, changing nothing.
fn delete(a: Args) -> Result<()> {
    let Some(tag) = a.get("--tag") else {
        return Err(format!("delete needs --tag\n{USAGE}").into());
    };
    let mut d = stopped(&a, "delete")?;
    if d.catalog.get(tag).is_none() {
        return Err(format!("{tag}: no such tag").into());
    }
    d.snapshot.seal(|blocks| d.archive.write(blocks))?;
    d.archive.delete(tag)?;
    d.snapshot.forget(tag)?;
    d.catalog.remove(tag)?;
    println!("deleted {tag}");
    Ok(())
}

/// Purges deleted tags' history from a stopped data directory ([`Archive::purge`]): seals,
/// so answers stay bit for bit, then rewrites the files holding it without it, a group at a
/// time, and prints what it removed. A directory with no deletion record is left as it is,
/// not even sealed.
fn purge(a: Args) -> Result<()> {
    let mut d = stopped(&a, "purge")?;
    let n = d.archive.deletions()?;
    if n == 0 {
        println!("nothing to purge");
        return Ok(());
    }
    d.snapshot.seal(|blocks| d.archive.write(blocks))?;
    let p = d.archive.purge(|tag| d.catalog.get(tag).map(|s| s.codec))?;
    println!(
        "purged {n} deletion{} ({}): {} files removed, {} bytes freed",
        if n == 1 { "" } else { "s" },
        p.tags.join(", "),
        p.files,
        p.bytes
    );
    Ok(())
}

/// The existing data directory `--dir` names, locked and opened, new archive files in the
/// `--format` given; for `command`, which takes no file.
fn stopped(a: &Args, command: &str) -> Result<Dir> {
    let Some(dir) = a.get("--dir").map(Path::new) else {
        return Err(format!("{command} needs --dir\n{USAGE}").into());
    };
    if let Some(f) = a.files.first() {
        return Err(format!("{command} takes no file: {f:?}\n{USAGE}").into());
    }
    if !dir.join("catalog.tsv").exists() && !dir.join("time_unit").exists() {
        return Err(format!("{}: no such data directory", dir.display()).into());
    }
    let format = match a.get("--format") {
        None => Format::Vortex,
        Some(f) => Format::ALL
            .into_iter()
            .find(|x| x.extension() == f)
            .ok_or(format!("--format: no format {f:?}"))?,
    };
    Dir::open(dir, format, None, |_| Ok(()))
}

/// Makes a token: 32 random bytes in hex, written to a new file readable by its owner only;
/// prints its line for the server's tokens file (its SHA-256, role and name).
fn token(a: Args) -> Result<()> {
    let [out] = &a.files[..] else {
        return Err(format!("token takes one output file\n{USAGE}").into());
    };
    let role = a
        .get("--role")
        .ok_or("token needs --role read, write or admin")?;
    if !["read", "write", "admin"].contains(&role) {
        return Err(format!("--role: no role {role:?}; read, write or admin").into());
    }
    let name = a.get("--name").unwrap_or("");
    if name.contains(['\n', '\r']) {
        return Err("--name: one line only".into());
    }
    let mut bytes = [0u8; 32];
    aws_lc_rs::rand::SecureRandom::fill(&aws_lc_rs::rand::SystemRandom::new(), &mut bytes)
        .map_err(|_| "no random numbers from the operating system")?;
    let token = hex(&bytes);
    let hash =
        hex(aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, token.as_bytes()).as_ref());
    let mut file = fs::OpenOptions::new();
    file.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut file, 0o600);
    let mut file = file.open(out).map_err(|e| format!("{out}: {e}"))?;
    std::io::Write::write_all(&mut file, format!("{token}\n").as_bytes())?;
    file.sync_all()?;
    println!("{}", format!("{hash} {role} {name}").trim_end());
    Ok(())
}

/// Suggests a `dev` and `step` for each tag from its noise floor ([`noise`], [`suggest_dev`]),
/// printing `bench`'s table at them; with `--out`, writes them to a file, a `PUT /tags` body
/// per line. The tags: each CSV file given (named after it, as `import` names them), else
/// the server's `--tag`, or every lossless tag in its catalog (a lossy tag's readings are
/// already compressed, their noise gone), read from `--start` on, `--points` of them. Bad
/// readings are left out. A tag with no noise found is suggested lossless.
fn suggest(a: Args) -> Result<()> {
    let mut series: Vec<(String, Vec<Point>)> = Vec::new();
    if a.files.is_empty() {
        let server = a.server()?;
        let all: Vec<TagSettings> = serde_json::from_slice(&server.send("GET", "/tags", b"")?)?;
        let tags: Vec<String> = match a.get("--tag") {
            Some(tag) => match all.iter().find(|s| s.tag == tag) {
                Some(s) if s.codec == Codec::Lossless.name() => vec![tag.to_string()],
                Some(s) => {
                    return Err(format!("{tag} is {}: suggest reads lossless tags", s.codec).into());
                }
                None => return Err(format!("no tag {tag:?}").into()),
            },
            None => (all.into_iter())
                .filter(|s| s.codec == Codec::Lossless.name())
                .map(|s| s.tag)
                .collect(),
        };
        let (start, points) = (a.num("--start", i64::MIN)?, a.num("--points", 100_000)?);
        for tag in tags {
            let (page, _) = Source::server_page(&server, &tag, start, points.max(3))?;
            let page = page.into_iter().filter(|p| !is_bad(p.1)).map(|p| p.0);
            series.push((tag, page.collect()));
        }
    } else {
        if a.get("--server").is_some() || a.get("--tag").is_some() {
            return Err("suggest reads files or a server, not both".into());
        }
        for file in &a.files {
            let text = fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
            let (points, quality) = points_from_csv(&text).map_err(|e| format!("{file}: {e}"))?;
            let tag = Path::new(file).file_stem().unwrap_or_default();
            let good = points.into_iter().zip(quality).filter(|p| !is_bad(p.1));
            series.push((tag.to_string_lossy().into(), good.map(|p| p.0).collect()));
        }
    }
    let mut lines = String::new();
    for (tag, points) in &series {
        let floor = noise(points);
        let dev = suggest_dev(floor);
        let (codec, step) = match dev > 0.0 {
            true => (Codec::SwingingDoor, default_step(dev)),
            false => (Codec::Lossless, 0.0),
        };
        println!(
            "{tag}: {} readings, noise {floor:.4}: {} dev {dev} step {step}",
            points.len(),
            codec.name()
        );
        if points.is_empty() {
            continue;
        }
        println!("{}", bench::HEADER);
        println!("{}", bench::lossless(points)?);
        if dev > 0.0 {
            println!("{}", bench::row(points, dev, step)?);
        }
        println!();
        let body = TagSettings {
            tag: tag.clone(),
            codec: codec.name().to_string(),
            dev,
            step,
            // Left out, so loading the line with `settings` keeps the tag's.
            max_gap: None,
        };
        lines += &(serde_json::to_string(&body)? + "\n");
    }
    if let Some(out) = a.get("--out") {
        fs::write(out, lines).map_err(|e| format!("{out}: {e}"))?;
        println!(
            "{out}: {} tags",
            series.iter().filter(|s| !s.1.is_empty()).count()
        );
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn export(a: Args) -> Result<()> {
    let [out] = &a.files[..] else {
        return Err(format!("export takes one output file\n{USAGE}").into());
    };
    let page = a.num("--page", PAGE)?.max(1);
    let source = match a.offline()? {
        Some(dir) => {
            if !dir.is_dir() {
                return Err(format!("{}: no such data directory", dir.display()).into());
            }
            Source::Dir(Box::new(Dir::open(dir, Format::Vortex, None, |_| Ok(()))?))
        }
        None => Source::Server(a.server()?),
    };
    let tags: Vec<String> = match a.all("--tag") {
        [] => source.tags()?,
        given => given.to_vec(),
    };
    let unit = match &source {
        Source::Server(server) => {
            let have = server.unit()?;
            Unit::from_name(&have).ok_or(format!("the server's time unit {have:?}"))?
        }
        Source::Dir(d) => d.catalog.unit(),
    };
    if let Some(interval) = a.get("--wide") {
        return export_wide(&a, &source, &tags, unit, interval, page, out);
    }
    if a.get("--start").is_some() || a.get("--end").is_some() {
        return Err("--start and --end are only for --wide".into());
    }
    let mut writer = Writer::create(out, unit)?;
    let written = (|| {
        let (mut points, mut pages) = (0, 0);
        for tag in &tags {
            source.pages(tag, page, |rows| {
                points += rows.len();
                pages += 1;
                writer.write(tag, rows)
            })?;
        }
        writer.finish()?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>((points, pages))
    })();
    let (points, pages) = written.inspect_err(|_| {
        let _ = fs::remove_file(out); // never leave a partial export looking whole
    })?;
    println!(
        "{out}: {} tags, {points} points in {pages} pages",
        tags.len()
    );
    Ok(())
}

/// Most tags a wide export takes: the server's bound on tags per query.
const WIDE_TAGS: usize = 100;

/// `export --wide`: `tags` interpolated onto one grid, written to `out` a page of about `page`
/// values at a time.
fn export_wide(
    a: &Args,
    source: &Source,
    tags: &[String],
    unit: Unit,
    interval: &str,
    page: usize,
    out: &str,
) -> Result<()> {
    let number = |name: &str, v: Option<&str>| -> Result<i64> {
        let v = v.ok_or(format!("--wide needs {name}"))?;
        v.trim()
            .parse()
            .map_err(|_| format!("{name}: a whole number in the {} unit", unit.name()).into())
    };
    let interval = number("--wide", Some(interval))?;
    let (start, end) = (
        number("--start", a.get("--start"))?,
        number("--end", a.get("--end"))?,
    );
    if interval <= 0 || end < start {
        return Err("--wide needs a positive interval and --start no later than --end".into());
    }
    if tags.is_empty() || tags.len() > WIDE_TAGS {
        return Err(format!(
            "--wide takes 1 to {WIDE_TAGS} tags, not {}: name them with --tag",
            tags.len()
        )
        .into());
    }
    let mut names = std::collections::HashSet::from(["t".to_string()]);
    for name in tags.iter().flat_map(|t| [t.clone(), format!("{t}.q")]) {
        if !names.insert(name.clone()) {
            return Err(format!("two columns would be named {name:?}").into());
        }
    }
    let mut writer = WideWriter::create(out, unit, tags)?;
    // Rows per page: about `page` values, within what the server answers at once.
    let rows = (page.min(1_000_000) / tags.len()).max(1) as i128;
    let written = (|| {
        let (mut s, mut n) = (start, 0);
        loop {
            let last = (s as i128 + (rows - 1) * interval as i128).min(end as i128) as i64;
            let columns = source.wide(tags, s, last, interval)?;
            let times: Vec<i64> = (s..=last).step_by(interval as usize).collect();
            n += times.len();
            writer.write(&times, &columns)?;
            match last.checked_add(interval).filter(|&t| t <= end) {
                Some(t) => s = t,
                None => break,
            }
        }
        writer.finish()?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(n)
    })();
    let n = written.inspect_err(|_| {
        let _ = fs::remove_file(out); // never leave a partial export looking whole
    })?;
    println!("{out}: {} tags, {n} rows", tags.len());
    Ok(())
}

/// A wide export file: `t`, then per tag its value (empty where Bad or outside its stored
/// points) and quality (empty outside them), as `<tag>` and `<tag>.q`.
enum WideWriter {
    Csv(std::io::BufWriter<File>),
    Parquet(Box<ParquetWriter<File>>, Unit, Arc<Schema>),
}

impl WideWriter {
    fn create(path: &str, unit: Unit, tags: &[String]) -> Result<WideWriter> {
        let file = || File::create(path).map_err(|e| format!("{path}: {e}"));
        if path.ends_with(".csv") {
            let mut w = std::io::BufWriter::new(file()?);
            write!(w, "t_{}", unit.name())?;
            for tag in tags {
                let q = format!("{tag}.q");
                write!(w, ",{},{}", csv_field(tag), csv_field(&q))?;
            }
            writeln!(w)?;
            Ok(WideWriter::Csv(w))
        } else if path.ends_with(".parquet") {
            let t = time_column(&[], unit)?;
            let meta = HashMap::from([(UNIT_KEY.to_string(), unit.name().to_string())]);
            let mut fields =
                vec![Field::new("t", t.data_type().clone(), false).with_metadata(meta)];
            for tag in tags {
                fields.push(Field::new(tag, DataType::Float64, true));
                fields.push(Field::new(format!("{tag}.q"), DataType::UInt32, true));
            }
            let schema = Arc::new(Schema::new(fields));
            let w = ParquetWriter::new(file()?, schema.clone())?;
            Ok(WideWriter::Parquet(Box::new(w), unit, schema))
        } else {
            Err(format!("{path}: the name must end in .csv or .parquet").into())
        }
    }

    fn write(&mut self, times: &[i64], columns: &[Vec<Option<Reading>>]) -> Result<()> {
        match self {
            WideWriter::Csv(w) => {
                for (i, t) in times.iter().enumerate() {
                    write!(w, "{t}")?;
                    for column in columns {
                        match column[i] {
                            // `{:?}` gives the shortest text that parses back to the same f64.
                            Some((Some(v), q)) => write!(w, ",{v:?},{q}")?,
                            Some((None, q)) => write!(w, ",,{q}")?,
                            None => write!(w, ",,")?,
                        }
                    }
                    writeln!(w)?;
                }
                Ok(())
            }
            WideWriter::Parquet(w, unit, schema) => {
                let mut arrays = vec![time_column(times, *unit)?];
                for column in columns {
                    let v = column.iter().map(|x| x.and_then(|x| x.0));
                    let q = column.iter().map(|x| x.map(|x| x.1));
                    arrays.push(Arc::new(Float64Array::from_iter(v)));
                    arrays.push(Arc::new(UInt32Array::from_iter(q)));
                }
                w.write(&RecordBatch::try_new(schema.clone(), arrays)?)
            }
        }
    }

    fn finish(self) -> Result<()> {
        match self {
            WideWriter::Csv(mut w) => w.flush()?,
            WideWriter::Parquet(w, _, _) => drop(w.finish()?),
        }
        Ok(())
    }
}

/// The export file, written as it goes, with times in a unit it names.
enum Writer {
    Csv(std::io::BufWriter<File>),
    Parquet(Box<ParquetWriter<File>>, Unit),
}

impl Writer {
    /// A new file at `path`, in the format its extension names, for times in `unit`.
    fn create(path: &str, unit: Unit) -> Result<Writer> {
        let file = || File::create(path).map_err(|e| format!("{path}: {e}"));
        if path.ends_with(".csv") {
            let mut w = std::io::BufWriter::new(file()?);
            writeln!(w, "{}", export_header(unit))?;
            Ok(Writer::Csv(w))
        } else if path.ends_with(".parquet") {
            let schema = rows("", &[], unit)?.schema();
            Ok(Writer::Parquet(
                Box::new(ParquetWriter::new(file()?, schema)?),
                unit,
            ))
        } else {
            Err(format!("{path}: the name must end in .csv or .parquet").into())
        }
    }

    fn write(&mut self, tag: &str, points: &[(Point, Quality)]) -> Result<()> {
        match self {
            Writer::Csv(w) => {
                let tag = csv_field(tag);
                for ((t, v), q) in points {
                    // `{:?}` gives the shortest text that parses back to the same f64.
                    writeln!(w, "{tag},{t},{v:?},{q}")?;
                }
                Ok(())
            }
            Writer::Parquet(w, unit) => w.write(&rows(tag, points, *unit)?),
        }
    }

    fn finish(self) -> Result<()> {
        match self {
            Writer::Csv(mut w) => w.flush()?,
            Writer::Parquet(w, _) => drop(w.finish()?),
        }
        Ok(())
    }
}

/// `tag`'s points as rows of the export's Parquet schema, times in `unit`: `t` a UTC
/// timestamp in `unit`, but for seconds, which Parquet has no timestamp type for, in
/// milliseconds (exact; an error for a time beyond the year 292 million), and `unit` named in
/// `t`'s metadata (see [`UNIT_KEY`]).
fn rows(tag: &str, points: &[(Point, Quality)], unit: Unit) -> Result<RecordBatch> {
    let n = points.len();
    let times: Vec<i64> = points.iter().map(|p| p.0.0).collect();
    let t = time_column(&times, unit).map_err(|e| format!("{tag}: {e}"))?;
    let unit = HashMap::from([(UNIT_KEY.to_string(), unit.name().to_string())]);
    let schema = Schema::new(vec![
        Field::new("tag", DataType::Utf8, false),
        Field::new("t", t.data_type().clone(), false).with_metadata(unit),
        Field::new("value", DataType::Float64, false),
        Field::new("quality", DataType::UInt32, false),
    ]);
    Ok(RecordBatch::try_new(
        Arc::new(schema),
        vec![
            Arc::new(StringArray::from(vec![tag; n])) as Arc<dyn Array>,
            t,
            Arc::new(Float64Array::from_iter_values(points.iter().map(|p| p.0.1))),
            Arc::new(UInt32Array::from_iter_values(points.iter().map(|p| p.1))),
        ],
    )?)
}

/// Times in `unit` as an export's `t` column (see [`rows`]).
fn time_column(times: &[i64], unit: Unit) -> Result<Arc<dyn Array>> {
    let t = times.iter().copied();
    Ok(match unit {
        Unit::Seconds => {
            let ms = (t.map(|t| t.checked_mul(1000).ok_or(t)))
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|t| format!("time {t} s does not fit a millisecond timestamp"))?;
            Arc::new(TimestampMillisecondArray::from(ms).with_timezone(UTC))
        }
        Unit::Milliseconds => {
            Arc::new(TimestampMillisecondArray::from_iter_values(t).with_timezone(UTC))
        }
        Unit::Microseconds => {
            Arc::new(TimestampMicrosecondArray::from_iter_values(t).with_timezone(UTC))
        }
        Unit::Nanoseconds => {
            Arc::new(TimestampNanosecondArray::from_iter_values(t).with_timezone(UTC))
        }
    })
}

/// A CSV line's first field, unquoted (see [`csv_field`]), and the rest of the line after its
/// comma; `None` if there is no comma after it or a quote is not closed.
fn csv_tag(line: &str) -> Option<(String, &str)> {
    let Some(quoted) = line.strip_prefix('"') else {
        let (tag, rest) = line.split_once(',')?;
        return Some((tag.to_string(), rest));
    };
    let mut tag = String::new();
    let mut chars = quoted.char_indices();
    while let Some((i, c)) = chars.next() {
        if c != '"' {
            tag.push(c);
        } else if quoted[i + 1..].starts_with('"') {
            tag.push('"'); // a doubled quote
            chars.next();
        } else {
            return Some((tag, quoted[i + 1..].strip_prefix(',')?));
        }
    }
    None
}

/// Where an export reads from: a running server, or a stopped data directory.
enum Source {
    Server(http::Server),
    Dir(Box<Dir>),
}

impl Source {
    /// Every tag, by name.
    fn tags(&self) -> Result<Vec<String>> {
        Ok(match self {
            Source::Server(server) => {
                let tags: Vec<TagSettings> =
                    serde_json::from_slice(&server.send("GET", "/tags", b"")?)?;
                tags.into_iter().map(|s| s.tag).collect()
            }
            Source::Dir(d) => d.catalog.tags().map(|(t, _)| t.to_string()).collect(),
        })
    }

    /// Calls `f` with `tag`'s stored points over all time and their qualities, as
    /// `GET /recorded` gives them (sealed and unsealed, late points merged in), in pages of at
    /// most `page` points, in time order, so memory is bounded by a page.
    ///
    /// Each page is what `/recorded` answers with `limit` set to `page` (at most the server's
    /// 1,000,000), starting where the last one said the next page starts: from a server, one
    /// request; from a directory, the same query, read as the server reads it (only as far as
    /// the archive's blocks hold one point more than the page). Points written to a server
    /// meanwhile are in the export if their page is read after.
    fn pages(
        &self,
        tag: &str,
        page: usize,
        mut f: impl FnMut(&[(Point, Quality)]) -> Result<()>,
    ) -> Result<()> {
        let mut start = i64::MIN;
        loop {
            let (points, next) = match self {
                Source::Server(server) => Self::server_page(server, tag, start, page)?,
                Source::Dir(d) => {
                    let codec = d
                        .catalog
                        .get(tag)
                        .ok_or_else(|| format!("no tag {tag:?}"))?
                        .codec;
                    let end = d.archive.end_for(tag, start, page + 1).unwrap_or(i64::MAX);
                    let s = Series::of(&d.archive, &d.snapshot, tag, codec, start, end)?;
                    let mut points = s.recorded(start, end);
                    let next = points.get(page).map(|p| p.0.0);
                    points.truncate(page);
                    (points, next)
                }
            };
            if !points.is_empty() {
                f(&points)?;
            }
            match next {
                Some(t) => start = t,
                None => return Ok(()),
            }
        }
    }

    /// `tags` at `start`, `start + interval`, ... up to `end`, a column per tag, as
    /// `GET /wide` answers: from a server, one request; from a directory, the same query
    /// ([`query::wide`]).
    fn wide(
        &self,
        tags: &[String],
        start: i64,
        end: i64,
        interval: i64,
    ) -> Result<Vec<Vec<Option<Reading>>>> {
        match self {
            Source::Server(server) => {
                let mut path = format!("/wide?start={start}&end={end}&interval={interval}");
                for tag in tags {
                    path.push_str(&format!("&tag={}", http::encode(tag)));
                }
                let rows: Vec<serde_json::Map<String, serde_json::Value>> =
                    serde_json::from_slice(&server.send("GET", &path, b"")?)?;
                let cell = |row: &serde_json::Map<_, serde_json::Value>, tag: &String| {
                    let q = row.get(&format!("{tag}.q"))?.as_u64()? as Quality;
                    Some((row.get(tag).and_then(|v| v.as_f64()), q))
                };
                Ok(tags
                    .iter()
                    .map(|tag| rows.iter().map(|row| cell(row, tag)).collect())
                    .collect())
            }
            Source::Dir(d) => {
                let codecs = tags
                    .iter()
                    .map(|tag| {
                        let s = d
                            .catalog
                            .get(tag)
                            .ok_or_else(|| format!("no tag {tag:?}"))?;
                        Ok((tag.as_str(), s.codec))
                    })
                    .collect::<Result<Vec<_>>>()?;
                query::wide(&d.archive, &d.snapshot, &codecs, start, end, interval)
            }
        }
    }

    /// One `/recorded` page of `tag` from `start` on, and where the next one starts.
    fn server_page(
        server: &http::Server,
        tag: &str,
        start: i64,
        page: usize,
    ) -> Result<(Page, Option<i64>)> {
        #[derive(Deserialize)]
        struct Answer {
            points: Vec<Out>,
            next: Option<i64>,
        }
        let (tag_q, limit, end) = (http::encode(tag), page.min(1_000_000), i64::MAX);
        let path = format!("/recorded?tag={tag_q}&start={start}&end={end}&limit={limit}");
        let answer: Answer = serde_json::from_slice(&server.send("GET", &path, b"")?)?;
        let points = answer
            .points
            .into_iter()
            .map(|p| match (p.v, p.q) {
                (Some(v), Some(q)) => Ok(((p.t, v), q)),
                _ => Err(format!("{tag}: no value at {}", p.t)),
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok((points, answer.next))
    }
}

/// `s` as a CSV field: quoted, with quotes doubled, if it holds a comma, quote or line break.
fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Prints a file's schema and size per row; for an archive data or summary file, also the
/// summaries and the data file's bytes per point.
fn inspect(path: &str) -> Result<()> {
    let (format, stem) = Format::of(path).ok_or(format!(
        "{path}: not a file VajraDB reads (.vortex or .parquet)"
    ))?;
    let ext = format.extension();
    let read = |p: &str| -> Result<(u64, RecordBatch)> {
        let bytes = fs::read(p).map_err(|e| format!("{p}: {e}"))?;
        Ok((bytes.len() as u64, Format::of(p).unwrap().0.read(bytes)?))
    };
    let (size, batch) = read(path)?;
    println!("{path}: {ext}, {} rows, {size} bytes", batch.num_rows());
    for field in batch.schema().fields() {
        println!("  {}: {}", field.name(), field.data_type());
    }
    let (data, summary) = match stem.strip_suffix(".summary") {
        Some(data) => (format!("{data}.{ext}"), path.to_string()),
        None => (path.to_string(), format!("{stem}.summary.{ext}")),
    };
    if !Path::new(&summary).exists() {
        println!(
            "{:.3} bytes per row",
            size as f64 / batch.num_rows().max(1) as f64
        );
        return Ok(());
    }
    let (summary_size, summaries) = read(&summary)?;
    if let Ok((data_size, points)) = read(&data) {
        let n = points.num_rows().max(1) as f64;
        println!(
            "data file {data}: {} points stored, {:.3} bytes per stored point, {:.3} with its summary",
            points.num_rows(),
            data_size as f64 / n,
            (data_size + summary_size) as f64 / n
        );
    }
    println!("summaries ({summary}):");
    let names: Vec<_> = summaries
        .schema()
        .fields()
        .iter()
        .map(|f| f.name().clone())
        .collect();
    println!("{}", names.join("\t"));
    for row in 0..summaries.num_rows() {
        let cells: Vec<_> = summaries
            .columns()
            .iter()
            .map(|c| cell(c.as_ref(), row))
            .collect();
        println!("{}", cells.join("\t"));
    }
    Ok(())
}

/// One value of a column as text, for the column types archive files use.
fn cell(c: &dyn Array, row: usize) -> String {
    let any = c.as_any();
    if c.is_null(row) {
        "null".into()
    } else if let Some(a) = any.downcast_ref::<StringArray>() {
        a.value(row).into()
    } else if let Some(a) = any.downcast_ref::<StringViewArray>() {
        a.value(row).into()
    } else if let Some(a) = any.downcast_ref::<Int64Array>() {
        a.value(row).to_string()
    } else if let Some(a) = any.downcast_ref::<UInt32Array>() {
        a.value(row).to_string()
    } else if let Some(a) = any.downcast_ref::<Float64Array>() {
        format!("{:?}", a.value(row))
    } else if let Some(a) = any.downcast_ref::<BooleanArray>() {
        a.value(row).to_string()
    } else {
        format!("({})", c.data_type())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_metadata_file_reads_with_its_line_numbers() {
        let m = metadata_file(
            "# tag\tdescription\tunit\n\nplant/a\tFlow\tm3/h\tarea=1\tkind = pump\r\n\
             plant/b\t\tdegC\nplant/c\n",
        )
        .unwrap();
        let labels = [("area", "1"), ("kind", "pump")].map(|(k, v)| (k.into(), v.into()));
        assert_eq!(
            m[0],
            TagMetadata {
                tag: "plant/a".into(),
                description: Some("Flow".into()),
                unit: Some("m3/h".into()),
                labels: Some(labels.into()),
            }
        );
        assert_eq!(
            (m[1].description.as_deref(), m[1].unit.as_deref()),
            (None, Some("degC"))
        );
        assert_eq!(m[2].labels, None);
        // A field left empty is not sent: it stays as it is.
        let json = serde_json::to_string(&m[1]).unwrap();
        assert_eq!(json, r#"{"tag":"plant/b","unit":"degC"}"#);
        let e = metadata_file("a\tx\ty\nb\tx\ty\tarea\n").err().unwrap();
        assert!(e.to_string().starts_with("line 2:"), "{e}");
        assert!(metadata_file("a\nb\na\n").is_err());
    }

    #[test]
    fn csv_fields_and_query_values_are_escaped() {
        assert_eq!(csv_field("plant/TI-1"), "plant/TI-1");
        assert_eq!(csv_field("a,b \"c\""), "\"a,b \"\"c\"\"\"");
        assert_eq!(http::encode("a/b c,d~"), "a%2Fb%20c%2Cd~");
        for tag in ["plant/TI-1", "a,b \"c\"", "\"", ","] {
            let line = format!("{},1,2.5,0", csv_field(tag));
            assert_eq!(csv_tag(&line), Some((tag.to_string(), "1,2.5,0")));
        }
        assert_eq!(csv_tag("\"a,b"), None);
        assert_eq!(csv_tag("\"a\"x,1"), None);
    }

    #[test]
    fn an_export_header_names_its_unit() {
        let unit = export_unit;
        assert_eq!(unit("tag,t_s,value,quality"), Some(Some(Unit::Seconds)));
        assert_eq!(
            unit("tag,t_ns,value,quality\r"),
            Some(Some(Unit::Nanoseconds))
        );
        assert_eq!(unit("tag,t,value,quality"), Some(None)); // before units were named
        assert_eq!(unit("tag,t_min,value,quality"), None);
        assert_eq!(unit("time,value"), None);
        for u in [Unit::Seconds, Unit::Microseconds] {
            assert_eq!(unit(&export_header(u)), Some(Some(u)));
        }
    }

    /// The rows of `text`, imported from a file named `name`, in batches of `batch`.
    fn read(name: &str, text: &str, batch: usize) -> Result<Vec<Vec<Row>>> {
        let dir = std::env::temp_dir().join(format!("vajradb-cli-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, text).unwrap();
        let input = Input::open(path.to_str().unwrap(), None, None)?;
        let mut batches = Vec::new();
        let read = input.read(batch, |rows| {
            batches.push(rows.to_vec());
            Ok(())
        });
        fs::remove_file(&path).unwrap();
        read.map(|()| batches)
    }

    #[test]
    fn exported_csv_reads_back_by_tag() {
        let text =
            "tag,t,value,quality\na,1,0.5,0\n\"b,c\",1,-0.0,2147483648\na,2,1e300,1073741824\n";
        assert_eq!(
            read("e.csv", text, 2).unwrap(),
            vec![
                vec![
                    ("a".into(), (1, 0.5), 0, 2),
                    ("b,c".into(), (1, -0.0), 0x8000_0000, 3)
                ],
                vec![("a".into(), (2, 1e300), 0x4000_0000, 4)],
            ]
        );
        for (bad, line) in [
            ("tag,t,value,quality\na,1,0.5,0\na,1,0.6,0\n", "line 3"), // time repeated
            ("tag,t,value,quality\na,1,0.5\n", "line 2"),              // no quality
            ("tag,t,value,quality\na,1,NaN,0\n", "line 2"),            // not finite
            ("tag,t,value,quality\n\"a,1,0.5,0\n", "line 2"),          // quote not closed
        ] {
            let err = read("bad.csv", bad, 10).unwrap_err().to_string();
            assert!(err.contains(&format!("bad.csv: {line}:")), "{bad:?}: {err}");
        }
    }

    #[test]
    fn a_csv_series_reads_in_batches_with_its_line_numbers() {
        let text = "time,value\n0,1.5\n\n10;2.5\n20\t-3e2,2147483648\n";
        let got = read("TI-1.csv", text, 2).unwrap();
        let row = |t, v, q, line| ("TI-1".to_string(), (t, v), q, line);
        assert_eq!(
            got,
            [
                vec![row(0, 1.5, 0, 2), row(10, 2.5, 0, 4)],
                vec![row(20, -300.0, 0x8000_0000, 5)]
            ]
        );
        let err = read("TI-1.csv", "0,1\n1,2\n1,3\n", 1)
            .unwrap_err()
            .to_string();
        assert!(
            err.ends_with("TI-1.csv: line 3: timestamps must strictly increase"),
            "{err}"
        );
        let err = read("TI-1.csv", "0,1\nx,2\n", 1).unwrap_err().to_string();
        assert!(err.ends_with(&format!("line 2: {CSV_EXPECTED}")), "{err}");
    }
}
