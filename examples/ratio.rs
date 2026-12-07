//! How many points each codec keeps at each deviation: `cargo run --example ratio`.
use vajradb::codec::{deadband, default_step, swinging_door, synthetic};

fn main() {
    let data = synthetic(100_000, 0.2);
    let n = data.len() as f64;
    println!(
        "{:>6}  {:>6}  {:>8}  {:>7}  {:>8}  {:>7}",
        "dev", "step", "door", "ratio", "deadband", "ratio"
    );
    for dev in [0.01, 0.05, 0.1, 0.2, 0.5, 1.0] {
        let step = default_step(dev);
        let door = swinging_door(&data, dev, step).len();
        let band = deadband(&data, dev, step).len();
        println!(
            "{dev:>6}  {step:>6}  {door:>8}  {:>6.1}x  {band:>8}  {:>6.1}x",
            n / door as f64,
            n / band as f64
        );
    }
}
