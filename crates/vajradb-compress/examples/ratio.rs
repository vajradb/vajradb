//! How many points swinging door keeps at each deviation: `cargo run --example ratio`.
use vajradb_compress::{swinging_door, synthetic};

fn main() {
    let data = synthetic(100_000, 0.2);
    println!("{:>6}  {:>8}  {:>6}", "dev", "kept", "ratio");
    for dev in [0.01, 0.05, 0.1, 0.2, 0.5, 1.0] {
        let kept = swinging_door(&data, dev).len();
        println!(
            "{dev:>6}  {kept:>8}  {:>5.1}x",
            data.len() as f64 / kept as f64
        );
    }
}
