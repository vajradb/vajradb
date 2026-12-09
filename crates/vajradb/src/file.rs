//! Kept points as Arrow record batches, written to and read from Vortex and Parquet files.
//!
//! A batch has columns `t` (Int64 timestamps) and `v`. When a tag has a grid step, `v` holds
//! whole numbers of steps (Int64), so the file format packs it as integers. With step 0 (no
//! snapping, as for lossless tags) values are stored exactly: as whole numbers `v * 10^d` with
//! the fewest decimals `d` that give every value back bit for bit, plus a constant `decimals`
//! column holding `d`, or as raw Float64 when no such `d` exists. The file formats do the
//! rest: Vortex with its compact preset (Pco for numbers), Parquet with its own encodings and
//! zstd.
//!
//! The step is not stored in the file: it is a per-tag setting, passed back in on read.

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use arrow_array::{Array, Float64Array, Int64Array, RecordBatch, RecordBatchReader, StructArray};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use parquet::arrow::ArrowWriter;
use parquet::arrow::arrow_reader::{
    ArrowReaderOptions, ParquetRecordBatchReaderBuilder, RowSelection, RowSelector,
};
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::metadata::PageIndexPolicy;
use parquet::file::properties::WriterProperties;
use vortex::VortexSessionDefault;
use vortex::array::VortexSessionExecute;
use vortex::array::iter::ArrayIteratorExt;
use vortex::arrow::{ArrowSessionExt, ExecuteArrowExt};
use vortex::compressor::BtrBlocksCompressorBuilder;
use vortex::file::{OpenOptionsSessionExt, WriteOptionsSessionExt, WriteStrategyBuilder};
use vortex::io::runtime::BlockingRuntime;
use vortex::io::runtime::current::CurrentThreadRuntime;
use vortex::io::session::RuntimeSessionExt;
use vortex::session::VortexSession;

use crate::codec::Point;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// The points as a record batch. With `step > 0`, values must already be multiples of `step`
/// (as the codecs store them); they are stored as `round(v / step)`. With step 0 they are
/// stored exactly, any `f64` included: [`from_batch`] gives back the same bits.
pub fn to_batch(points: &[Point], step: f64) -> RecordBatch {
    let t = Int64Array::from_iter_values(points.iter().map(|p| p.0));
    let mut fields = vec![Field::new("t", DataType::Int64, false)];
    let mut columns: Vec<Arc<dyn Array>> = vec![Arc::new(t)];
    let ints = |k: &mut dyn Iterator<Item = i64>| Arc::new(Int64Array::from_iter_values(k));
    if step > 0.0 {
        fields.push(Field::new("v", DataType::Int64, false));
        columns.push(ints(
            &mut points.iter().map(|p| (p.1 / step).round() as i64),
        ));
    } else if let Some(d) = decimals(points) {
        let scale = 10f64.powi(d);
        fields.push(Field::new("v", DataType::Int64, false));
        columns.push(ints(
            &mut points.iter().map(|p| (p.1 * scale).round() as i64),
        ));
        fields.push(Field::new("decimals", DataType::Int64, false));
        columns.push(ints(&mut points.iter().map(|_| d as i64)));
    } else {
        fields.push(Field::new("v", DataType::Float64, false));
        columns.push(Arc::new(Float64Array::from_iter_values(
            points.iter().map(|p| p.1),
        )));
    }
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("columns match schema")
}

/// The fewest decimals `d` (at most 15) such that every value comes back bit for bit from
/// its whole number `round(v * 10^d)` as [`from_batch`] reads it (so -0.0 never qualifies),
/// with the whole number below 2^53 so it fits an f64 without loss.
// ponytail: up to 16 passes over the points; one pass with per-value digits if it shows up.
pub(crate) fn decimals(points: &[Point]) -> Option<i32> {
    (0..=15).find(|&d| {
        let scale = 10f64.powi(d);
        points.iter().all(|p| {
            let k = (p.1 * scale).round();
            k.abs() < 9_007_199_254_740_992.0
                && ((k as i64) as f64 / scale).to_bits() == p.1.to_bits()
        })
    })
}

/// The points in a batch made by [`to_batch`] with the same `step`.
pub fn from_batch(batch: &RecordBatch, step: f64) -> Result<Vec<Point>> {
    let t = column::<Int64Array>(batch, "t")?;
    let v: Vec<f64> = if step > 0.0 {
        let k = column::<Int64Array>(batch, "v")?;
        k.values().iter().map(|&k| k as f64 * step).collect()
    } else if batch.column_by_name("decimals").is_some() {
        let k = column::<Int64Array>(batch, "v")?;
        let d = column::<Int64Array>(batch, "decimals")?;
        let scale = 10f64.powi(d.values().first().map_or(0, |&d| d as i32));
        k.values().iter().map(|&k| k as f64 / scale).collect()
    } else {
        column::<Float64Array>(batch, "v")?.values().to_vec()
    };
    Ok(t.values().iter().copied().zip(v).collect())
}

/// Points from CSV text and the quality of each, one per line: `timestamp,value` with integer
/// timestamps that strictly increase, optionally followed by `,quality` (an OPC UA status code,
/// in decimal or `0x` hex; Good, 0, when absent), or just `value`, which gets timestamps 0, 1,
/// 2, ... Fields are separated by a comma, semicolon or tab. A first line that doesn't parse
/// is a header and is skipped; blank lines are skipped. Any other bad line is an error naming
/// its line number.
pub fn points_from_csv(text: &str) -> Result<(Vec<Point>, Vec<u32>)> {
    let mut points: Vec<Point> = Vec::new();
    let mut quality = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let Some((p, q)) = point_from_csv(line, points.len() as i64) else {
            if i == 0 {
                continue; // header
            }
            return Err(format!("line {}: {CSV_EXPECTED}", i + 1).into());
        };
        if points.last().is_some_and(|last| p.0 <= last.0) {
            return Err(format!("line {}: timestamps must strictly increase", i + 1).into());
        }
        points.push(p);
        quality.push(q);
    }
    Ok((points, quality))
}

/// What a line of a CSV series must hold, for error messages.
pub const CSV_EXPECTED: &str = "expected `timestamp,value[,quality]` or `value`";

/// One line of a CSV series as [`points_from_csv`] reads it, `index` being the timestamp a
/// line holding just a value gets: its point and quality, or `None` if it does not parse or
/// its value is not finite. Does not check that timestamps increase.
pub fn point_from_csv(line: &str, index: i64) -> Option<(Point, u32)> {
    let fields: Vec<&str> = line.split([',', ';', '\t']).map(str::trim).collect();
    let point = |t: &str, v: &str| t.parse::<i64>().ok().zip(v.parse::<f64>().ok());
    let parsed = match fields[..] {
        [v] => v.parse::<f64>().ok().map(|v| ((index, v), 0)),
        [t, v] => point(t, v).map(|p| (p, 0)),
        [t, v, q] => point(t, v).zip(match q.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => q.parse::<u32>().ok(),
        }),
        _ => None,
    };
    parsed.filter(|(p, _)| p.1.is_finite())
}

pub(crate) fn column<'a, A: 'static>(batch: &'a RecordBatch, name: &str) -> Result<&'a A> {
    batch
        .column_by_name(name)
        .and_then(|c| c.as_any().downcast_ref::<A>())
        .ok_or_else(|| format!("column {name} missing or of the wrong type").into())
}

/// A file format VajraDB can store batches in. The only place a format is chosen or named;
/// everything else passes Arrow record batches (see docs/design.md, Storage).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Vortex with its compact preset: the default.
    Vortex,
    /// Parquet with zstd: the fallback.
    Parquet,
}

impl Format {
    pub const ALL: [Format; 2] = [Format::Vortex, Format::Parquet];

    /// The file name extension, without the dot.
    pub fn extension(self) -> &'static str {
        match self {
            Format::Vortex => "vortex",
            Format::Parquet => "parquet",
        }
    }

    /// The format whose extension `name` ends with, and the name without it.
    pub fn of(name: &str) -> Option<(Format, &str)> {
        Format::ALL.into_iter().find_map(|f| {
            let stem = name.strip_suffix(f.extension())?.strip_suffix('.')?;
            Some((f, stem))
        })
    }

    pub fn write(self, batch: &RecordBatch) -> Result<Vec<u8>> {
        match self {
            Format::Vortex => write_vortex(batch),
            Format::Parquet => write_parquet(batch),
        }
    }

    pub fn read(self, bytes: Vec<u8>) -> Result<RecordBatch> {
        match self {
            Format::Vortex => read_vortex(bytes),
            Format::Parquet => read_parquet(bytes),
        }
    }

    /// Rows `offset..offset + count` of the file at `path`, every column, as `read` would
    /// give them sliced; `count` past the end gives the rows there are. Only the parts of
    /// the file that hold those rows are read and decoded, as far as the format allows:
    /// Vortex's chunks, Parquet's pages (through its page index).
    pub fn read_rows(self, path: &Path, offset: usize, count: usize) -> Result<RecordBatch> {
        match self {
            Format::Vortex => read_vortex_rows(path, offset, count),
            Format::Parquet => read_parquet_rows(path, offset, count),
        }
    }
}

/// The batch as a Parquet file, compressed with zstd.
pub fn write_parquet(batch: &RecordBatch) -> Result<Vec<u8>> {
    let mut writer = ParquetWriter::new(Vec::new(), batch.schema())?;
    writer.write(batch)?;
    writer.finish()
}

/// A Parquet file written as it goes, a batch at a time, compressed with zstd as by
/// [`write_parquet`]. It holds at most one row group (about a million rows, encoded) in memory.
pub struct ParquetWriter<W: Write + Send>(ArrowWriter<W>);

impl<W: Write + Send> ParquetWriter<W> {
    /// Starts a file of batches with `schema` in `out`.
    pub fn new(out: W, schema: SchemaRef) -> Result<Self> {
        let props = WriterProperties::builder()
            .set_compression(Compression::ZSTD(ZstdLevel::default()))
            .build();
        Ok(ParquetWriter(ArrowWriter::try_new(
            out,
            schema,
            Some(props),
        )?))
    }

    /// Adds the batch's rows; an error if its schema is not the file's.
    pub fn write(&mut self, batch: &RecordBatch) -> Result<()> {
        Ok(self.0.write(batch)?)
    }

    /// Writes what is left and the footer, and gives the output back.
    pub fn finish(self) -> Result<W> {
        Ok(self.0.into_inner()?)
    }
}

/// The batch in a Parquet file made by [`write_parquet`].
pub fn read_parquet(bytes: Vec<u8>) -> Result<RecordBatch> {
    let reader = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes))?.build()?;
    let schema = reader.schema();
    let batches = reader.collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(arrow_select::concat::concat_batches(&schema, &batches)?)
}

/// Rows `offset..offset + count` of a Parquet file made by [`write_parquet`].
fn read_parquet_rows(path: &Path, offset: usize, count: usize) -> Result<RecordBatch> {
    let options = ArrowReaderOptions::new().with_page_index_policy(PageIndexPolicy::Optional);
    let builder =
        ParquetRecordBatchReaderBuilder::try_new_with_options(File::open(path)?, options)?;
    let rows = builder.metadata().file_metadata().num_rows() as usize;
    let (offset, count) = (offset.min(rows), count.min(rows - offset.min(rows)));
    let selection = RowSelection::from(vec![RowSelector::skip(offset), RowSelector::select(count)]);
    let reader = builder.with_row_selection(selection).build()?;
    let schema = reader.schema();
    let batches = reader.collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(arrow_select::concat::concat_batches(&schema, &batches)?)
}

/// The rows of any Parquet file, in record batches of at most `rows` rows (at least 1), read
/// as they are needed: memory holds a batch and the pages it comes from, not the file. The
/// reader's schema is the file's, as Arrow reads it (from the embedded Arrow schema when the
/// file has one).
pub fn read_parquet_batches(
    file: std::fs::File,
    rows: usize,
) -> Result<impl RecordBatchReader + Send> {
    Ok(ParquetRecordBatchReaderBuilder::try_new(file)?
        .with_batch_size(rows.max(1))
        .build()?)
}

/// The batch as a Vortex file, with Vortex's compact preset (Pco for numbers, zstd for binary):
/// several times smaller than the default preset on VajraDB's data, at some cost in decode speed.
pub fn write_vortex(batch: &RecordBatch) -> Result<Vec<u8>> {
    let (runtime, session) = vortex();
    let array = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())?;
    let mut bytes = Vec::new();
    let compact = BtrBlocksCompressorBuilder::from_session(session).with_compact();
    session
        .write_options()
        .with_strategy(
            WriteStrategyBuilder::from_session(session)
                .with_btrblocks_builder(compact)
                .build(),
        )
        .blocking(runtime)
        .write(&mut bytes, array.to_array_iterator())?;
    Ok(bytes)
}

/// The batch in a Vortex file made by [`write_vortex`].
pub fn read_vortex(bytes: Vec<u8>) -> Result<RecordBatch> {
    let (runtime, session) = vortex();
    let array = session
        .open_options()
        .open_buffer(bytes)?
        .scan()?
        .into_array_iter(runtime)?
        .read_all()?;
    let arrow = array.execute_arrow(None, &mut session.create_execution_ctx())?;
    let st = arrow
        .as_any()
        .downcast_ref::<StructArray>()
        .ok_or("Vortex file is not a table")?;
    Ok(RecordBatch::from(st.clone()))
}

/// Rows `offset..offset + count` of a Vortex file made by [`write_vortex`].
fn read_vortex_rows(path: &Path, offset: usize, count: usize) -> Result<RecordBatch> {
    let (runtime, session) = vortex();
    let file = runtime.block_on(session.open_options().open_path(path))?;
    let rows = file.row_count();
    let start = (offset as u64).min(rows);
    let end = start.saturating_add(count as u64).min(rows);
    let array = file
        .scan()?
        .with_row_range(start..end)
        .into_array_iter(runtime)?
        .read_all()?;
    let arrow = array.execute_arrow(None, &mut session.create_execution_ctx())?;
    let st = arrow
        .as_any()
        .downcast_ref::<StructArray>()
        .ok_or("Vortex file is not a table")?;
    Ok(RecordBatch::from(st.clone()))
}

/// The process's Vortex runtime and a session whose work runs on it, made on first use. The
/// runtime does work only on threads blocked on it, so no async runtime is needed, and any
/// thread may drive it. Making a session registers every encoding and takes about 0.8 ms,
/// longer than reading a block from a small file, so there is one, not one per read.
fn vortex() -> &'static (CurrentThreadRuntime, VortexSession) {
    static VORTEX: OnceLock<(CurrentThreadRuntime, VortexSession)> = OnceLock::new();
    VORTEX.get_or_init(|| {
        let runtime = CurrentThreadRuntime::new();
        let session = VortexSession::default().with_handle(runtime.handle());
        (runtime, session)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{default_step, swinging_door, synthetic};

    #[test]
    fn round_trips_exactly() {
        let data = synthetic(20_000, 0.2);
        for (points, step) in [
            (
                swinging_door(&data, 0.5, default_step(0.5)),
                default_step(0.5),
            ),
            (swinging_door(&data, 0.5, 0.0), 0.0),
            (data.clone(), 0.0), // lossless: raw values
        ] {
            let batch = to_batch(&points, step);
            for (name, back) in [
                (
                    "parquet",
                    read_parquet(write_parquet(&batch).unwrap()).unwrap(),
                ),
                (
                    "vortex",
                    read_vortex(write_vortex(&batch).unwrap()).unwrap(),
                ),
            ] {
                assert_eq!(
                    from_batch(&back, step).unwrap(),
                    points,
                    "{name}, step {step}"
                );
            }
        }
    }

    #[test]
    fn step_zero_is_bit_exact() {
        let bits = |p: &[Point]| p.iter().map(|p| (p.0, p.1.to_bits())).collect::<Vec<_>>();
        for (values, decimal) in [
            (vec![100.98582, -0.5, 0.0, 12.0, 3.0e-5], true),
            (vec![0.1 + 0.2, 1.0], false), // 0.30000000000000004: no short decimal form
            (vec![-0.0, 1.5], false),      // -0.0 would come back as 0.0
            (vec![f64::NAN, f64::INFINITY, 1e300], false),
        ] {
            let points: Vec<Point> = values
                .into_iter()
                .enumerate()
                .map(|(i, v)| (i as i64, v))
                .collect();
            let batch = to_batch(&points, 0.0);
            assert_eq!(
                batch.column_by_name("decimals").is_some(),
                decimal,
                "{points:?}"
            );
            for back in [
                read_parquet(write_parquet(&batch).unwrap()).unwrap(),
                read_vortex(write_vortex(&batch).unwrap()).unwrap(),
            ] {
                assert_eq!(bits(&from_batch(&back, 0.0).unwrap()), bits(&points));
            }
        }
    }

    #[test]
    fn csv_parses_both_shapes_and_rejects_bad_lines() {
        let two = "time,value\n0,1.5\n\n10;2.5\n20\t-3e2\n";
        assert_eq!(
            points_from_csv(two).unwrap(),
            (vec![(0, 1.5), (10, 2.5), (20, -300.0)], vec![0, 0, 0])
        );
        assert_eq!(
            points_from_csv("4.0\n5.5\n").unwrap(),
            (vec![(0, 4.0), (1, 5.5)], vec![0, 0])
        );
        // With a quality column, decimal or hex.
        let three = "t,value,quality\n0,1.5,0\n1;0.0;2147483648\n2\t2.5\t0x40940000\n";
        assert_eq!(
            points_from_csv(three).unwrap(),
            (
                vec![(0, 1.5), (1, 0.0), (2, 2.5)],
                vec![0, 0x8000_0000, 0x4094_0000]
            )
        );
        for (bad, line) in [
            ("0,1\n0,2\n", "line 2"),     // repeated timestamp
            ("0,1\nx,2\n", "line 2"),     // not a number after the header
            ("0,1\n1,NaN\n", "line 2"),   // not finite
            ("0,1\n1,2,-3\n", "line 2"),  // not a quality code
            ("0,1\n1,2,0x\n", "line 2"),  // not a quality code
            ("0,1\n1,2,3,4\n", "line 2"), // too many fields
        ] {
            let err = points_from_csv(bad).unwrap_err().to_string();
            assert!(err.starts_with(line), "{bad:?}: {err}");
        }
    }

    #[test]
    fn a_parquet_file_written_in_batches_reads_back_whole() {
        let points: Vec<Point> = (0..100).map(|t| (t, t as f64 * 0.1)).collect();
        let first = to_batch(&points[..60], 0.0);
        let mut w = ParquetWriter::new(Vec::new(), first.schema()).unwrap();
        w.write(&first).unwrap();
        w.write(&to_batch(&points[60..], 0.0)).unwrap();
        let back = read_parquet(w.finish().unwrap()).unwrap();
        assert_eq!(from_batch(&back, 0.0).unwrap(), points);
    }

    #[test]
    fn reads_a_row_range_as_the_whole_file_sliced() {
        let dir = std::env::temp_dir().join(format!("vajradb-file-rows-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let points: Vec<Point> = (0..300_000).map(|t| (t, (t % 977) as f64 * 0.5)).collect();
        let batch = to_batch(&points, 0.5);
        for format in Format::ALL {
            let path = dir.join(format!("rows.{}", format.extension()));
            std::fs::write(&path, format.write(&batch).unwrap()).unwrap();
            for (offset, count) in [
                (0, 1),
                (0, 300_000),
                (123_456, 70_000),
                (299_990, 50),
                (300_000, 5),
            ] {
                let rows = format.read_rows(&path, offset, count).unwrap();
                let end = (offset + count).min(300_000);
                assert_eq!(
                    from_batch(&rows, 0.5).unwrap(),
                    points[offset..end],
                    "{format:?} {offset}+{count}"
                );
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reads_and_writes_from_several_threads_at_once() {
        let dir = std::env::temp_dir().join(format!("vajradb-file-threads-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let points: Vec<Point> = (0..20_000).map(|t| (t, (t % 977) as f64 * 0.5)).collect();
        let batch = to_batch(&points, 0.5);
        std::thread::scope(|scope| {
            for k in 0..4 {
                let (dir, points, batch) = (&dir, &points, &batch);
                scope.spawn(move || {
                    for format in Format::ALL {
                        let path = dir.join(format!("{k}.{}", format.extension()));
                        std::fs::write(&path, format.write(batch).unwrap()).unwrap();
                        for (offset, count) in [(0, 20_000), (k * 3_000, 7_000)] {
                            let rows = format.read_rows(&path, offset, count).unwrap();
                            let end = (offset + count).min(20_000);
                            assert_eq!(from_batch(&rows, 0.5).unwrap(), points[offset..end]);
                        }
                    }
                });
            }
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_parquet_file_reads_back_in_batches() {
        let points: Vec<Point> = (0..100).map(|t| (t, t as f64 * 0.1)).collect();
        let path =
            std::env::temp_dir().join(format!("vajradb-batches-{}.parquet", std::process::id()));
        std::fs::write(&path, write_parquet(&to_batch(&points, 0.0)).unwrap()).unwrap();
        let reader = read_parquet_batches(std::fs::File::open(&path).unwrap(), 30).unwrap();
        let batches: Vec<_> = reader.map(|b| b.unwrap()).collect();
        std::fs::remove_file(&path).unwrap();
        let sizes: Vec<_> = batches.iter().map(|b| b.num_rows()).collect();
        assert_eq!(sizes, [30, 30, 30, 10]);
        let back = batches.iter().flat_map(|b| from_batch(b, 0.0).unwrap());
        assert_eq!(back.collect::<Vec<_>>(), points);
    }

    #[test]
    fn a_snappy_parquet_file_reads() {
        // Snappy is what pyarrow, pandas, DuckDB and Spark write by default.
        let batch = to_batch(&[(1, 0.5), (2, 1.5)], 0.0);
        let props = WriterProperties::builder()
            .set_compression(Compression::SNAPPY)
            .build();
        let mut w = ArrowWriter::try_new(Vec::new(), batch.schema(), Some(props)).unwrap();
        w.write(&batch).unwrap();
        let back = read_parquet(w.into_inner().unwrap()).unwrap();
        assert_eq!(from_batch(&back, 0.0).unwrap(), [(1, 0.5), (2, 1.5)]);
    }

    #[test]
    fn empty_round_trips() {
        let batch = to_batch(&[], 0.1);
        assert!(
            from_batch(&read_parquet(write_parquet(&batch).unwrap()).unwrap(), 0.1)
                .unwrap()
                .is_empty()
        );
        assert!(
            from_batch(&read_vortex(write_vortex(&batch).unwrap()).unwrap(), 0.1)
                .unwrap()
                .is_empty()
        );
    }
}
