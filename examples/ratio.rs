//! Points kept and bytes per point at each deviation.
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
use vajradb::codec::{Point, deadband, default_step, swinging_door, synthetic};
use vajradb::file::{points_from_csv, to_batch, write_parquet, write_vortex};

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
    // Bytes per input point for `kept`, in Vortex and in Parquet.
    let bpp = |kept: &[Point], step: f64| {
        let batch = to_batch(kept, step);
        let vortex = write_vortex(&batch).expect("vortex write").len();
        let parquet = write_parquet(&batch).expect("parquet write").len();
        (vortex as f64 / n, parquet as f64 / n)
    };

    println!(
        "{:>10}  {:>8}  {:>8}  {:>7}  {:>7}  {:>7}  {:>8}  {:>7}",
        "dev", "step", "door", "ratio", "vortex", "parquet", "deadband", "ratio"
    );
    let (v, p) = bpp(&data, 0.0);
    println!(
        "{:>10}  {:>8}  {:>8}  {:>6.1}x  {v:>7.3}  {p:>7.3}",
        "lossless",
        "-",
        data.len(),
        1.0
    );
    for dev in devs {
        let step = default_step(dev);
        let door = swinging_door(&data, dev, step);
        let band = deadband(&data, dev, step).len();
        let (v, p) = bpp(&door, step);
        println!(
            "{:>10}  {step:>8}  {:>8}  {:>6.1}x  {v:>7.3}  {p:>7.3}  {band:>8}  {:>6.1}x",
            format!("{dev:.4}"),
            door.len(),
            n / door.len() as f64,
            n / band as f64
        );
    }
    println!("\nvortex, parquet: bytes per input point for the swinging door output");
}

fn fail(path: &str, e: impl std::fmt::Display) -> ! {
    eprintln!("{path}: {e}");
    std::process::exit(1)
}
