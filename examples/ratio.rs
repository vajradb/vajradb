//! Points kept and bytes per point at each deviation: `cargo run --release --example ratio`.
//!
//! Bytes per point is the file size over the number of input points, so it is directly
//! comparable with lossless figures such as Gorilla's ~1.37 bytes per point.
use vajradb::codec::{Point, deadband, default_step, swinging_door, synthetic};
use vajradb::file::{to_batch, write_parquet, write_vortex};

fn main() {
    let data = synthetic(100_000, 0.2);
    let n = data.len() as f64;
    // Bytes per input point for `kept`, in Vortex and in Parquet.
    let bpp = |kept: &[Point], step: f64| {
        let batch = to_batch(kept, step);
        let vortex = write_vortex(&batch).expect("vortex write").len();
        let parquet = write_parquet(&batch).expect("parquet write").len();
        (vortex as f64 / n, parquet as f64 / n)
    };

    println!(
        "{:>8}  {:>6}  {:>8}  {:>7}  {:>7}  {:>7}  {:>8}  {:>7}",
        "dev", "step", "door", "ratio", "vortex", "parquet", "deadband", "ratio"
    );
    let (v, p) = bpp(&data, 0.0);
    println!(
        "{:>8}  {:>6}  {:>8}  {:>6.1}x  {v:>7.3}  {p:>7.3}",
        "lossless",
        "-",
        data.len(),
        1.0
    );
    for dev in [0.01, 0.05, 0.1, 0.2, 0.5, 1.0] {
        let step = default_step(dev);
        let door = swinging_door(&data, dev, step);
        let band = deadband(&data, dev, step).len();
        let (v, p) = bpp(&door, step);
        println!(
            "{dev:>8}  {step:>6}  {:>8}  {:>6.1}x  {v:>7.3}  {p:>7.3}  {band:>8}  {:>6.1}x",
            door.len(),
            n / door.len() as f64,
            n / band as f64
        );
    }
    println!("\nvortex, parquet: bytes per input point for the swinging door output");
}
