//! `vajradb-cli`: admin and offline tools. Import CSV series into a server or into a stopped
//! data directory, export tags as plain `(tag, t, value, quality)` files from either, inspect a
//! data or summary file, run the compression benchmark, and make API tokens for the server.
//! The commands are described in the user guide (docs/user/cli.md).

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use arrow_array::{
    Array, BooleanArray, Float64Array, Int64Array, RecordBatch, StringArray, StringViewArray,
    TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
    TimestampSecondArray, UInt32Array,
};
use serde::{Deserialize, Serialize};
use vajradb::archive::Archive;
use vajradb::catalog::{Catalog, Codec, Settings, Unit, check_tag};
use vajradb::codec::{Point, default_step};
use vajradb::file::{Format, ParquetWriter, Result, points_from_csv};
use vajradb::query::Series;
use vajradb::snapshot::{Quality, Snapshot};

mod bench;
mod http;

const USAGE: &str = "usage:
  vajradb-cli import [--server URL | --dir DIR] [--tag TAG] [--codec C] [--dev D] [--step S]
                     [--max-gap G] [--batch N] [--format vortex|parquet] [--unit U] FILE...
                     (FILE: a CSV series, or a file export wrote, CSV or .parquet)
  vajradb-cli export [--server URL | --dir DIR] [--tag TAG] [--page N] OUT
  vajradb-cli inspect FILE
  vajradb-cli bench [FILE]
  vajradb-cli token --role read|write|admin [--name NAME] OUT

  --server  the server's URL, http:// or https:// (default: http://127.0.0.1:8650)
  --ca      PEM file of the CA certificates to trust for https:// (default: the public CAs)
  --token-file  file holding the server's API token (default: the VAJRADB_TOKEN variable)
  --dir     work on this data directory, offline, instead of a server: it must not be in use
            (import creates it if needed)
  --tag     the tag (default for import: each file's name without extension; for export:
            every tag)
  --codec   swinging_door, pla, deadband or lossless: (re)define the tag before importing;
            without it the tag must exist
  --dev     the error bound (default 0)
  --step    the grid step (default: the largest power of ten no bigger than dev / 4)
  --max-gap the maximum time between stored points, in the file's time unit (default 0:
            none)
  --batch   points per write (default 10000)
  --page    export: about how many points to read and write at a time (default 100000)
  --format  file format of the archive files import --dir writes (default: vortex)
  --unit    import: the unit of the file's times, s, ms, us or ns (default: the unit an
            exported file names, else the server's or the directory's); they are converted to
            the server's or directory's unit, and a time that would lose precision or overflow
            is refused; a new directory is created in it
  OUT       export: ends in .csv or .parquet; token: the new file the token goes in
  --role    what the token may do: read, write (readings) or admin (tags too)
  --name    who or what the token is for, kept in the tokens file";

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
                "--ca",
                "--token-file",
            ],
            export,
        ),
        "token" => run(&["--role", "--name"], token),
        "inspect" => run(&[], |a| match &a.files[..] {
            [file] => inspect(file),
            _ => Err(format!("inspect takes one file\n{USAGE}").into()),
        }),
        "bench" => run(&[], |a| match &a.files[..] {
            [] => bench::run(None),
            [file] => bench::run(Some(file)),
            _ => Err(format!("bench takes at most one file\n{USAGE}").into()),
        }),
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

/// A command's options (`--name value`) and its other arguments.
struct Args {
    opts: HashMap<String, String>,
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
                a.opts.insert(arg, value);
            } else {
                return Err(format!("unknown option {arg:?}").into());
            }
        }
        Ok(a)
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.opts.get(name).map(String::as_str)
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

/// A tag's readings to import, from a file: its name, points and their qualities, the line
/// (of a Parquet file, the row) each point is on, and the unit of their times if known.
#[derive(Debug)]
struct Readings {
    tag: String,
    points: Vec<Point>,
    quality: Vec<Quality>,
    lines: Vec<usize>,
    file: String,
    unit: Option<Unit>,
}

impl Readings {
    /// Converts the times to `to`, exactly (see [`Unit::convert`]), if their unit is known,
    /// and gives `settings` with `max_gap`, which is in the same unit, converted too. An error
    /// naming the file and line of the first time that cannot be converted, and none is.
    fn convert(&mut self, to: Unit, settings: Option<Settings>) -> Result<Option<Settings>> {
        let Some(from) = self.unit.filter(|&u| u != to) else {
            return Ok(settings);
        };
        // From a finer unit, a time is refused for a remainder; from a coarser, for overflow.
        let why = match from.convert(1, to) {
            None => format!(
                "is not a whole number of {}; times are never rounded",
                to.name()
            ),
            Some(_) => format!("does not fit in {}", to.name()),
        };
        let settings = match settings {
            Some(s) => Some(Settings {
                max_gap: from
                    .convert(s.max_gap, to)
                    .ok_or_else(|| format!("--max-gap {} {} {why}", s.max_gap, from.name()))?,
                ..s
            }),
            None => None,
        };
        let times = (self.points.iter().enumerate())
            .map(|(k, p)| from.convert(p.0, to).ok_or(k))
            .collect::<std::result::Result<Vec<_>, _>>();
        match times {
            Ok(times) => {
                (self.points.iter_mut().zip(times)).for_each(|(p, t)| p.0 = t);
                self.unit = Some(to);
                Ok(settings)
            }
            Err(k) => {
                let (file, line, t) = (&self.file, self.lines[k], self.points[k].0);
                let at = if file.ends_with(".parquet") {
                    "row"
                } else {
                    "line"
                };
                Err(format!("{file}: {at} {line}: time {t} {} {why}", from.name()).into())
            }
        }
    }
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

/// Tag settings as `PUT /tags` takes them and `GET /tags` gives them.
#[derive(Serialize, Deserialize)]
struct TagSettings {
    tag: String,
    codec: String,
    dev: f64,
    step: f64,
    #[serde(default)]
    max_gap: i64,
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
    let mut series: Vec<Readings> = Vec::new();
    for file in &a.files {
        // An exported file: Parquet, or CSV with an export's header.
        let parquet = file.ends_with(".parquet");
        let text = match parquet {
            true => String::new(),
            false => fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?,
        };
        let exported = if parquet {
            let bytes = fs::read(file).map_err(|e| format!("{file}: {e}"))?;
            Some(tagged_from_parquet(bytes))
        } else {
            let named = text.lines().next().and_then(export_unit);
            named.map(|named| Ok((named, tagged_from_csv(&text)?)))
        };
        if let Some(exported) = exported {
            let (named, tagged) = exported.map_err(|e| format!("{file}: {e}"))?;
            if a.get("--tag").is_some() {
                return Err(format!("{file}: --tag: the file names its tags").into());
            }
            let unit = match (named, unit) {
                (Some(f), Some(u)) if f != u => {
                    return Err(format!(
                        "{file}: its times are in {}, not {} as --unit says",
                        f.name(),
                        u.name()
                    )
                    .into());
                }
                (f, u) => f.or(u),
            };
            for r in tagged {
                check_tag(&r.tag)?;
                series.push(Readings {
                    file: file.clone(),
                    unit,
                    ..r
                });
            }
            continue;
        }
        let tag = match a.get("--tag") {
            Some(tag) => tag.to_string(),
            None => Path::new(file)
                .file_stem()
                .ok_or_else(|| format!("{file}: no file name"))?
                .to_string_lossy()
                .into_owned(),
        };
        check_tag(&tag)?;
        let (points, quality) = points_from_csv(&text).map_err(|e| format!("{file}: {e}"))?;
        // The line of each point: every line that is not blank, but a header.
        let mut lines: Vec<usize> = (text.lines().enumerate())
            .filter(|(_, l)| !l.trim().is_empty())
            .map(|(i, _)| i + 1)
            .collect();
        if lines.len() > points.len() {
            lines.remove(0);
        }
        series.push(Readings {
            tag,
            points,
            quality,
            lines,
            file: file.clone(),
            unit,
        });
    }
    if let Some(dir) = a.offline()? {
        let format = match a.get("--format") {
            None => Format::Vortex,
            Some(f) => Format::ALL
                .into_iter()
                .find(|x| x.extension() == f)
                .ok_or(format!("--format: no format {f:?}"))?,
        };
        // A new directory is in --unit, else in the unit the first file to name one names.
        let unit = unit.or_else(|| series.iter().find_map(|r| r.unit));
        return import_offline(dir, settings, format, unit, series, batch);
    }
    if a.get("--format").is_some() {
        return Err("--format is only for --dir".into());
    }
    let server = a.server()?;
    let mut tag_settings = vec![settings; series.len()];
    if series.iter().any(|r| r.unit.is_some()) {
        let have = server.unit()?;
        let to = Unit::from_name(&have).ok_or(format!("the server's time unit {have:?}"))?;
        for (r, s) in series.iter_mut().zip(&mut tag_settings) {
            *s = r.convert(to, settings)?;
        }
    }
    for (r, s) in series.iter().zip(tag_settings) {
        let tag = &r.tag;
        if let Some(s) = s {
            let body = TagSettings {
                tag: tag.clone(),
                codec: s.codec.name().to_string(),
                dev: s.dev,
                step: s.step,
                max_gap: s.max_gap,
            };
            server.send("PUT", "/tags", &serde_json::to_vec(&body)?)?;
        }
        for (chunk, q) in r.points.chunks(batch).zip(r.quality.chunks(batch)) {
            let body: Vec<In> = chunk
                .iter()
                .zip(q)
                .map(|(&(t, v), &q)| In { tag, t, v, q })
                .collect();
            server.send("POST", "/points", &serde_json::to_vec(&body)?)?;
        }
        println!("{tag}: {} points", r.points.len());
    }
    Ok(())
}

/// Writes `series` into the stopped data directory `dir`, creating it if needed (in `unit`,
/// if given), as the server would store them, and seals it. With `settings`, defines (or
/// redefines) each tag first; without, each tag must be in the catalog. Times (and
/// `max_gap`) are converted to the directory's unit first; if one cannot be, nothing is
/// written.
fn import_offline(
    dir: &Path,
    settings: Option<Settings>,
    format: Format,
    unit: Option<Unit>,
    mut series: Vec<Readings>,
    batch: usize,
) -> Result<()> {
    let mut d = Dir::open(dir, format, unit, |catalog| {
        let mut set = Vec::new();
        for r in &mut series {
            match r.convert(catalog.unit(), settings)? {
                Some(s) => set.push((r.tag.clone(), s)),
                None if catalog.get(&r.tag).is_none() => {
                    let tag = &r.tag;
                    return Err(
                        format!("{tag}: not in the catalog; give --codec to define it").into(),
                    );
                }
                None => {}
            }
        }
        for (tag, s) in set {
            catalog.set(&tag, s)?;
        }
        Ok(())
    })?;
    for r in &series {
        for (chunk, q) in r.points.chunks(batch).zip(r.quality.chunks(batch)) {
            let chunk: Vec<_> = chunk
                .iter()
                .zip(q)
                .map(|(&p, &q)| (r.tag.as_str(), p, q))
                .collect();
            d.snapshot.write(&chunk)?;
        }
        println!("{}: {} points", r.tag, r.points.len());
    }
    let Dir {
        snapshot, archive, ..
    } = &mut d;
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
            Source::Dir(Dir::open(dir, Format::Vortex, None, |_| Ok(()))?)
        }
        None => Source::Server(a.server()?),
    };
    let tags: Vec<String> = match a.get("--tag") {
        Some(tag) => vec![tag.to_string()],
        None => source.tags()?,
    };
    let unit = match &source {
        Source::Server(server) => {
            let have = server.unit()?;
            Unit::from_name(&have).ok_or(format!("the server's time unit {have:?}"))?
        }
        Source::Dir(d) => d.catalog.unit(),
    };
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

/// `tag`'s points as rows of the export's Parquet schema, `t` a UTC timestamp in `unit`.
fn rows(tag: &str, points: &[(Point, Quality)], unit: Unit) -> Result<RecordBatch> {
    let n = points.len();
    let t = points.iter().map(|p| p.0.0);
    let t: Arc<dyn Array> = match unit {
        Unit::Seconds => Arc::new(TimestampSecondArray::from_iter_values(t).with_timezone(UTC)),
        Unit::Milliseconds => {
            Arc::new(TimestampMillisecondArray::from_iter_values(t).with_timezone(UTC))
        }
        Unit::Microseconds => {
            Arc::new(TimestampMicrosecondArray::from_iter_values(t).with_timezone(UTC))
        }
        Unit::Nanoseconds => {
            Arc::new(TimestampNanosecondArray::from_iter_values(t).with_timezone(UTC))
        }
    };
    Ok(RecordBatch::try_from_iter([
        (
            "tag",
            Arc::new(StringArray::from(vec![tag; n])) as Arc<dyn Array>,
        ),
        ("t", t),
        (
            "value",
            Arc::new(Float64Array::from_iter_values(points.iter().map(|p| p.0.1))),
        ),
        (
            "quality",
            Arc::new(UInt32Array::from_iter_values(points.iter().map(|p| p.1))),
        ),
    ])?)
}

/// Readings grouped by tag, one entry per tag in the order they first appear.
#[derive(Default)]
struct Tagged {
    series: Vec<Readings>,
    index: HashMap<String, usize>,
}

impl Tagged {
    /// Adds a reading of `tag` found at line (or row) `at`; an error unless its time is after
    /// the tag's last one.
    fn push(&mut self, tag: &str, (t, v): Point, q: Quality, at: usize) -> Result<()> {
        let k = match self.index.get(tag) {
            Some(&k) => k,
            None => {
                self.series.push(Readings {
                    tag: tag.to_string(),
                    points: Vec::new(),
                    quality: Vec::new(),
                    lines: Vec::new(),
                    file: String::new(),
                    unit: None,
                });
                self.index.insert(tag.to_string(), self.series.len() - 1);
                self.series.len() - 1
            }
        };
        let r = &mut self.series[k];
        if r.points.last().is_some_and(|last| t <= last.0) {
            return Err("a tag's timestamps must strictly increase".into());
        }
        r.points.push((t, v));
        r.quality.push(q);
        r.lines.push(at);
        Ok(())
    }
}

/// The readings in CSV text as `export` writes it: a header line (see [`export_unit`]), then
/// a `tag,t,value,quality` row per reading (the tag quoted if it holds a comma or quote, the
/// quality a decimal status code), each tag's rows in strictly increasing time. One entry per
/// tag, in the order they first appear, with the line of each reading (no file or unit). A
/// bad line is an error naming its line number.
fn tagged_from_csv(text: &str) -> Result<Vec<Readings>> {
    let mut tagged = Tagged::default();
    for (i, line) in text.lines().enumerate().skip(1) {
        if line.trim().is_empty() {
            continue;
        }
        let bad = || format!("line {}: expected `{EXPORT_COLUMNS}`", i + 1);
        let (tag, rest) = csv_tag(line).ok_or_else(bad)?;
        let [t, v, q] = rest.split(',').collect::<Vec<_>>()[..] else {
            return Err(bad().into());
        };
        let t: i64 = t.trim().parse().map_err(|_| bad())?;
        let v: f64 = v.trim().parse().map_err(|_| bad())?;
        let q: Quality = q.trim().parse().map_err(|_| bad())?;
        if !v.is_finite() {
            return Err(bad().into());
        }
        (tagged.push(&tag, (t, v), q, i + 1)).map_err(|e| format!("line {}: {e}", i + 1))?;
    }
    Ok(tagged.series)
}

/// The readings in a Parquet file as `export` writes it, as [`tagged_from_csv`] gives them
/// (with the row of each reading, from 1), and the unit of its times: the unit of `t`'s
/// timestamp type, `None` for a 64-bit integer `t` (an export from before the unit was
/// recorded). A bad row is an error naming it.
fn tagged_from_parquet(bytes: Vec<u8>) -> Result<(Option<Unit>, Vec<Readings>)> {
    let batch = vajradb::file::read_parquet(bytes)?;
    let bad = || format!("expected the columns {EXPORT_COLUMNS} as export writes them");
    let col = |name| batch.column_by_name(name).ok_or_else(bad);
    if batch.columns().iter().any(|c| c.null_count() > 0) {
        return Err(format!("{}: a value is missing", bad()).into());
    }
    let tag = col("tag")?.as_any().downcast_ref::<StringArray>();
    let t = col("t")?.as_any();
    let v = col("value")?.as_any().downcast_ref::<Float64Array>();
    let q = col("quality")?.as_any().downcast_ref::<UInt32Array>();
    let (unit, t) = if let Some(t) = t.downcast_ref::<TimestampSecondArray>() {
        (Some(Unit::Seconds), t.values())
    } else if let Some(t) = t.downcast_ref::<TimestampMillisecondArray>() {
        (Some(Unit::Milliseconds), t.values())
    } else if let Some(t) = t.downcast_ref::<TimestampMicrosecondArray>() {
        (Some(Unit::Microseconds), t.values())
    } else if let Some(t) = t.downcast_ref::<TimestampNanosecondArray>() {
        (Some(Unit::Nanoseconds), t.values())
    } else if let Some(t) = t.downcast_ref::<Int64Array>() {
        (None, t.values())
    } else {
        return Err(bad().into());
    };
    let (Some(tag), Some(v), Some(q)) = (tag, v, q) else {
        return Err(bad().into());
    };
    let mut tagged = Tagged::default();
    for i in 0..batch.num_rows() {
        let at = || format!("row {}", i + 1);
        if !v.value(i).is_finite() {
            return Err(format!("{}: the value is not finite", at()).into());
        }
        let p = (t[i], v.value(i));
        (tagged.push(tag.value(i), p, q.value(i), i + 1)).map_err(|e| format!("{}: {e}", at()))?;
    }
    Ok((unit, tagged.series))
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
    Dir(Dir),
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

    #[test]
    fn exported_csv_reads_back_by_tag() {
        let text =
            "tag,t,value,quality\na,1,0.5,0\n\"b,c\",1,-0.0,2147483648\na,2,1e300,1073741824\n";
        let got: Vec<_> = tagged_from_csv(text)
            .unwrap()
            .into_iter()
            .map(|r| (r.tag, r.points, r.quality, r.lines))
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    "a".into(),
                    vec![(1, 0.5), (2, 1e300)],
                    vec![0, 0x4000_0000],
                    vec![2, 4]
                ),
                ("b,c".into(), vec![(1, -0.0)], vec![0x8000_0000], vec![3]),
            ]
        );
        for (bad, line) in [
            ("tag,t,value,quality\na,1,0.5,0\na,1,0.6,0\n", "line 3"), // time repeated
            ("tag,t,value,quality\na,1,0.5\n", "line 2"),              // no quality
            ("tag,t,value,quality\na,1,NaN,0\n", "line 2"),            // not finite
            ("tag,t,value,quality\n\"a,1,0.5,0\n", "line 2"),          // quote not closed
        ] {
            let err = tagged_from_csv(bad).unwrap_err().to_string();
            assert!(err.starts_with(line), "{bad:?}: {err}");
        }
    }
}
