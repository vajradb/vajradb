//! Points kept and bytes per point at each deviation, for each codec. Panics if any codec
//! misses an input by more than the deviation, or if lossless storage changes a value.
//!
//! ```sh
//! cargo run --release --example ratio              # synthetic noisy sine
//! cargo run --release --example ratio -- data.csv  # a CSV series, see file::points_from_csv
//! ```
//!
//! For the synthetic signal the deviations are absolute. For a CSV file they are fractions of
//! the series' value range (0.1% to 5%), as in the literature, so different datasets compare.
//! Bytes per point is the file size over the number of input points, so it is directly
//! comparable with lossless figures such as Gorilla's ~1.37 bytes per point.
use vajradb::codec::{
    Point, deadband, default_step, hold, interpolate, pla, swinging_door, synthetic,
};
use vajradb::file::{
    from_batch, points_from_csv, read_vortex, to_batch, write_parquet, write_vortex,
};

fn main() {
    let (data, devs) = match std::env::args().nth(1) {
        None => (
            synthetic(100_000, 0.2),
            vec![0.01, 0.05, 0.1, 0.2, 0.5, 1.0],
        ),
        Some(path) => {
            let text = std::fs::read_to_string(&path).unwrap_or_else(|e| fail(&path, e));
            let data = points_from_csv(&text).unwrap_or_else(|e| fail(&path, e));
            if data.is_empty() {
                fail(&path, "no points");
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
    let n = data.len() as f64;
    // Bytes per input point for `kept` in Vortex, after checking every input is within `dev`.
    let bpp = |kept: &[Point], dev: f64, step: f64, read: fn(&[Point], i64) -> f64| {
        for &(t, v) in &data {
            let err = (read(kept, t) - v).abs();
            assert!(err <= dev * (1.0 + 1e-9), "error {err} > {dev} at t={t}");
        }
        write_vortex(&to_batch(kept, step))
            .expect("vortex write")
            .len() as f64
            / n
    };

    println!(
        "{:>10}  {:>8}  {:>8}  {:>6}  {:>8}  {:>6}  {:>8}  {:>6}  {:>7}",
        "dev", "step", "door", "B/pt", "pla", "B/pt", "deadband", "B/pt", "parquet"
    );
    // Lossless: step 0 must give back every value bit for bit.
    let lossless = write_vortex(&to_batch(&data, 0.0)).expect("vortex write");
    let back = from_batch(&read_vortex(lossless.clone()).expect("vortex read"), 0.0).unwrap();
    assert!(
        back.iter()
            .zip(&data)
            .all(|(b, d)| b.0 == d.0 && b.1.to_bits() == d.1.to_bits()),
        "lossless round trip changed a value"
    );
    let parquet = |kept: &[Point], step| {
        write_parquet(&to_batch(kept, step))
            .expect("parquet write")
            .len() as f64
            / n
    };
    println!(
        "{:>10}  {:>8}  {:>8}  {:>6.3}  {:>8}  {:>6}  {:>8}  {:>6}  {:>7.3}",
        "lossless",
        "-",
        data.len(),
        lossless.len() as f64 / n,
        "",
        "",
        "",
        "",
        parquet(&data, 0.0)
    );
    for dev in devs {
        let step = default_step(dev);
        let door = swinging_door(&data, dev, step);
        let line = pla(&data, dev, step);
        let band = deadband(&data, dev, step);
        println!(
            "{:>10}  {step:>8}  {:>8}  {:>6.3}  {:>8}  {:>6.3}  {:>8}  {:>6.3}  {:>7.3}",
            format!("{dev:.4}"),
            door.len(),
            bpp(&door, dev, step, interpolate),
            line.len(),
            bpp(&line, dev, step, interpolate),
            band.len(),
            bpp(&band, dev, step, hold),
            parquet(&door, step),
        );
    }
    println!(
        "\nB/pt: Vortex bytes per input point; parquet: Parquet bytes per input point for door"
    );
}

fn fail(path: &str, e: impl std::fmt::Display) -> ! {
    eprintln!("{path}: {e}");
    std::process::exit(1)
}
