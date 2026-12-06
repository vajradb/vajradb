//! Error-bounded compression for time series.
//!
//! [`swinging_door`] keeps only the points needed so that straight lines between kept
//! points pass within `dev` of every original point.

/// One sample: timestamp (any integer unit, strictly increasing) and value.
pub type Point = (i64, f64);

/// Swinging door trending. Returns the points to store; linear interpolation between
/// them reproduces every input value to within `dev`. The first point is kept as is, and
/// a point is always stored at the last timestamp.
///
/// Unlike classic swinging door, which stores the raw value where the doors close (and can
/// then miss an earlier point by up to 3 × `dev`), each stored point lies on a line inside
/// every error band of its segment, so the bound holds. Stored values other than the first
/// can therefore differ from the raw ones, by at most `dev`.
///
/// Panics if timestamps are not strictly increasing or `dev` is negative or NaN.
pub fn swinging_door(points: &[Point], dev: f64) -> Vec<Point> {
    assert!(dev >= 0.0, "dev must be >= 0");
    let Some(&first) = points.first() else {
        return Vec::new();
    };
    let mut kept = vec![first];
    let mut anchor = first;
    let (mut upper, mut lower) = (f64::INFINITY, f64::NEG_INFINITY);
    let mut prev = first;

    for &p in &points[1..] {
        assert!(p.0 > prev.0, "timestamps must be strictly increasing");
        let (up, lo) = doors(anchor, p, dev);
        if lower.max(lo) > upper.min(up) {
            // p can't join this segment: end it at prev, on a line inside every band so far.
            anchor = on_line(anchor, prev.0, lower, upper);
            kept.push(anchor);
            (upper, lower) = doors(anchor, p, dev);
        } else {
            (upper, lower) = (upper.min(up), lower.max(lo));
        }
        prev = p;
    }
    if prev.0 != anchor.0 {
        kept.push(on_line(anchor, prev.0, lower, upper));
    }
    kept
}

/// The point at time `t` on the line from `a` with the middle slope between the doors.
fn on_line(a: Point, t: i64, lower: f64, upper: f64) -> Point {
    (t, a.1 + (lower + upper) / 2.0 * (t - a.0) as f64)
}

/// Slopes from `a` to the top and bottom of `p`'s error band.
fn doors(a: Point, p: Point, dev: f64) -> (f64, f64) {
    let dt = (p.0 - a.0) as f64;
    ((p.1 + dev - a.1) / dt, (p.1 - dev - a.1) / dt)
}

/// Linear interpolation of `kept` at time `t` (inside its range).
pub fn interpolate(kept: &[Point], t: i64) -> f64 {
    let i = kept.partition_point(|&(kt, _)| kt < t);
    if i < kept.len() && kept[i].0 == t {
        return kept[i].1;
    }
    let (a, b) = (kept[i - 1], kept[i]);
    a.1 + (b.1 - a.1) * (t - a.0) as f64 / (b.0 - a.0) as f64
}

/// A noisy sine sampled once a second: stand-in for a sensor until real data is wired in.
pub fn synthetic(n: usize, noise: f64) -> Vec<Point> {
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15; // ponytail: LCG, swap for real plant data
    (0..n)
        .map(|i| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let r = (seed >> 11) as f64 / (1u64 << 53) as f64 - 0.5;
            (
                i as i64 * 1000,
                50.0 + 10.0 * (i as f64 / 300.0).sin() + noise * r,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_stays_within_dev() {
        let data = synthetic(20_000, 0.2);
        for dev in [0.05, 0.1, 0.5, 1.0] {
            let kept = swinging_door(&data, dev);
            assert!(kept.len() < data.len());
            assert_eq!(kept.first(), data.first());
            assert_eq!(kept.last().unwrap().0, data.last().unwrap().0);
            for &(t, v) in &data {
                let err = (interpolate(&kept, t) - v).abs();
                assert!(err <= dev + 1e-9, "dev {dev}: error {err} at t={t}");
            }
        }
    }

    #[test]
    fn straight_line_keeps_two_points() {
        let line: Vec<Point> = (0..100).map(|i| (i, 2.0 * i as f64)).collect();
        assert_eq!(swinging_door(&line, 0.0), vec![(0, 0.0), (99, 198.0)]);
    }
}
