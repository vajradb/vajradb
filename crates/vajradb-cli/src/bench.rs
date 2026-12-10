//! `bench`: points kept and bytes per point at each deviation, for each codec. Fails if any
//! codec misses an input by more than the deviation, or if lossless storage changes a value.
//!
//! For the synthetic signal the deviations are absolute. For a CSV file they are fractions of
//! the series' value range (0.1% to 5%), as in the literature, so different datasets compare.
//! Bytes per point is the file size over the number of input points, so it is directly
//! comparable with lossless figures such as Gorilla's ~1.37 bytes per point.

use vajradb::codec::{
    Point, deadband, default_step, hold, interpolate, pla, swinging_door, synthetic,
};
use vajradb::file::{
    Result, from_batch, points_from_csv, read_vortex, to_batch, write_parquet, write_vortex,
};

/// Runs the benchmark on the synthetic signal, or on the CSV series at `path` (see
/// `file::points_from_csv`), and prints the table.
pub fn run(path: Option<&str>) -> Result<()> {
    let (data, devs) = match path {
        None => (
            synthetic(100_000, 0.2),
            vec![0.01, 0.05, 0.1, 0.2, 0.5, 1.0],
        ),
        Some(path) => {
            let (data, _) = points_from_csv(&std::fs::read_to_string(path)?)?;
            if data.is_empty() {
                return Err("no points".into());
            }
            let (lo, hi) = data.iter().fold((f64::MAX, f64::MIN), |(lo, hi), p| {
                (lo.min(p.1), hi.max(p.1))
            });
            let range = hi - lo;
            println!("{path}: {} points, value range {range}", data.len());
            let devs = [0.001, 0.005, 0.01, 0.02, 0.05].map(|f| f * range);
            (data, devs.to_vec())
        }
    };
    println!("{HEADER}");
    println!("{}", lossless(&data)?);
    for dev in devs {
        println!("{}", row(&data, dev, default_step(dev))?);
    }
    println!("{FOOTER}");
    Ok(())
}

/// The table's header line.
pub const HEADER: &str =
    "       dev      step      door    B/pt       pla    B/pt  deadband    B/pt  parquet";
/// What the table's columns mean, after it.
pub const FOOTER: &str =
    "\nB/pt: Vortex bytes per input point; parquet: Parquet bytes per input point for door";

/// The table's row for `data` stored lossless; an error unless it reads back bit for bit.
pub fn lossless(data: &[Point]) -> Result<String> {
    let n = data.len() as f64;
    let lossless = write_vortex(&to_batch(data, 0.0))?;
    let back = from_batch(&read_vortex(lossless.clone())?, 0.0)?;
    let exact = back.len() == data.len()
        && back
            .iter()
            .zip(data)
            .all(|(b, d)| b.0 == d.0 && b.1.to_bits() == d.1.to_bits());
    if !exact {
        return Err("lossless round trip changed a value".into());
    }
    Ok(format!(
        "{:>10}  {:>8}  {:>8}  {:>6.3}  {:>8}  {:>6}  {:>8}  {:>6}  {:>7.3}",
        "lossless",
        "-",
        data.len(),
        lossless.len() as f64 / n,
        "",
        "",
        "",
        "",
        write_parquet(&to_batch(data, 0.0))?.len() as f64 / n
    ))
}

/// The table's row for `data` at `dev` and `step`: each codec's points kept and bytes per
/// input point; an error if a codec misses an input by more than `dev`.
pub fn row(data: &[Point], dev: f64, step: f64) -> Result<String> {
    let n = data.len() as f64;
    // Bytes per input point for `kept` in Vortex, after checking every input is within `dev`.
    let bpp = |kept: &[Point], read: fn(&[Point], i64) -> f64| {
        for &(t, v) in data {
            let err = (read(kept, t) - v).abs();
            if err > dev * (1.0 + 1e-9) {
                return Err(format!("error {err} > {dev} at t={t}").into());
            }
        }
        Result::Ok(write_vortex(&to_batch(kept, step))?.len() as f64 / n)
    };
    let door = swinging_door(data, dev, step);
    let line = pla(data, dev, step);
    let band = deadband(data, dev, step);
    Ok(format!(
        "{:>10}  {step:>8}  {:>8}  {:>6.3}  {:>8}  {:>6.3}  {:>8}  {:>6.3}  {:>7.3}",
        format!("{dev:.4}"),
        door.len(),
        bpp(&door, interpolate)?,
        line.len(),
        bpp(&line, interpolate)?,
        band.len(),
        bpp(&band, hold)?,
        write_parquet(&to_batch(&door, step))?.len() as f64 / n,
    ))
}
