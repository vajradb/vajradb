//! Error-bounded compression for time series.
//!
//! [`swinging_door`] is for continuous tags: straight lines between kept points pass
//! within `dev` of every original point. [`deadband`] is for step tags: holding each kept
//! value until the next one stays within `dev`. Both snap stored values to multiples of
//! `step`, so they can later be stored as whole numbers `value / step`.

/// One sample: timestamp (any integer unit, strictly increasing) and value.
pub type Point = (i64, f64);

/// The default grid for a tag: the largest power of ten no bigger than `dev / 4`, or 0
/// (no snapping) when `dev` is 0.
pub fn default_step(dev: f64) -> f64 {
    if dev > 0.0 {
        10f64.powi((dev / 4.0).log10().floor() as i32)
    } else {
        0.0
    }
}

fn snap(v: f64, step: f64) -> f64 {
    if step > 0.0 {
        (v / step).round() * step
    } else {
        v
    }
}

fn check(dev: f64, step: f64) {
    assert!(dev >= 0.0, "dev must be >= 0");
    assert!(
        step >= 0.0 && step <= 2.0 * dev,
        "step must be in [0, 2 * dev]"
    );
}

/// Swinging door trending. Returns the points to store; linear interpolation between
/// them reproduces every input value to within `dev`. Stored values are multiples of
/// `step` (0 = no snapping), and a point is always stored at the first and last timestamp.
///
/// Unlike classic swinging door, which stores the raw value where the doors close (and can
/// then miss an earlier point by up to 3 × `dev`), each stored point lies on a line inside
/// every error band of its segment, so the bound holds. The doors use `dev - step / 2`:
/// each segment starts at an exact stored point and only its end moves when snapped, by at
/// most `step / 2`.
///
/// Panics if timestamps are not strictly increasing, or `dev` or `step` is out of range.
pub fn swinging_door(points: &[Point], dev: f64, step: f64) -> Vec<Point> {
    check(dev, step);
    let Some(&first) = points.first() else {
        return Vec::new();
    };
    let dev = dev - step / 2.0;
    let mut anchor = (first.0, snap(first.1, step));
    let mut kept = vec![anchor];
    let (mut upper, mut lower) = (f64::INFINITY, f64::NEG_INFINITY);
    let mut prev = first;

    for &p in &points[1..] {
        assert!(p.0 > prev.0, "timestamps must be strictly increasing");
        let (up, lo) = doors(anchor, p, dev);
        if lower.max(lo) > upper.min(up) {
            // p can't join this segment: end it at prev, on a line inside every band so far.
            anchor = on_line(anchor, prev.0, lower, upper, step);
            kept.push(anchor);
            (upper, lower) = doors(anchor, p, dev);
        } else {
            (upper, lower) = (upper.min(up), lower.max(lo));
        }
        prev = p;
    }
    if prev.0 != anchor.0 {
        kept.push(on_line(anchor, prev.0, lower, upper, step));
    }
    kept
}

/// The point at time `t` on the line from `a` with the middle slope between the doors,
/// snapped to `step`.
fn on_line(a: Point, t: i64, lower: f64, upper: f64, step: f64) -> Point {
    (
        t,
        snap(a.1 + (lower + upper) / 2.0 * (t - a.0) as f64, step),
    )
}

/// Slopes from `a` to the top and bottom of `p`'s error band.
fn doors(a: Point, p: Point, dev: f64) -> (f64, f64) {
    let dt = (p.0 - a.0) as f64;
    ((p.1 + dev - a.1) / dt, (p.1 - dev - a.1) / dt)
}

/// Deadband for step tags (setpoints, states). Stores a point when the value moves more
/// than `dev` from the last stored value; holding each stored value until the next one
/// ([`hold`]) reproduces every input to within `dev`. Stored values are multiples of `step`
/// (0 = no snapping), and a point is always stored at the first and last timestamp.
///
/// Panics if timestamps are not strictly increasing, or `dev` or `step` is out of range.
pub fn deadband(points: &[Point], dev: f64, step: f64) -> Vec<Point> {
    check(dev, step);
    let Some(&first) = points.first() else {
        return Vec::new();
    };
    let mut kept = vec![(first.0, snap(first.1, step))];
    let mut prev_t = first.0;
    for &(t, v) in &points[1..] {
        assert!(t > prev_t, "timestamps must be strictly increasing");
        if (v - kept.last().unwrap().1).abs() > dev {
            kept.push((t, snap(v, step)));
        }
        prev_t = t;
    }
    let held = kept.last().unwrap().1;
    if kept.last().unwrap().0 != prev_t {
        kept.push((prev_t, held));
    }
    kept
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

/// The value of `kept` held at time `t`: the last stored value at or before `t`.
pub fn hold(kept: &[Point], t: i64) -> f64 {
    kept[kept.partition_point(|&(kt, _)| kt <= t) - 1].1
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

    /// Every stored value is a whole multiple of `step`.
    fn on_grid(kept: &[Point], step: f64) -> bool {
        step == 0.0
            || kept
                .iter()
                .all(|&(_, v)| ((v / step).round() * step - v).abs() < 1e-9)
    }

    #[test]
    fn error_stays_within_dev() {
        let data = synthetic(20_000, 0.2);
        for dev in [0.05, 0.1, 0.5, 1.0] {
            for step in [0.0, default_step(dev), 2.0 * dev] {
                let kept = swinging_door(&data, dev, step);
                // At step = 2 * dev the doors have zero width and noisy data keeps every point.
                assert!(step == 2.0 * dev || kept.len() < data.len());
                assert!(on_grid(&kept, step), "dev {dev} step {step}: off grid");
                assert_eq!(kept.first().unwrap().0, data[0].0);
                assert_eq!(kept.last().unwrap().0, data.last().unwrap().0);
                for &(t, v) in &data {
                    let err = (interpolate(&kept, t) - v).abs();
                    assert!(
                        err <= dev + 1e-9,
                        "dev {dev} step {step}: error {err} at t={t}"
                    );
                }
            }
        }
    }

    #[test]
    fn straight_line_keeps_two_points() {
        let line: Vec<Point> = (0..100).map(|i| (i, 2.0 * i as f64)).collect();
        assert_eq!(swinging_door(&line, 0.0, 0.0), vec![(0, 0.0), (99, 198.0)]);
    }

    #[test]
    fn deadband_error_stays_within_dev() {
        let data = synthetic(20_000, 0.2);
        for dev in [0.05, 0.1, 0.5, 1.0] {
            for step in [0.0, default_step(dev), 2.0 * dev] {
                let kept = deadband(&data, dev, step);
                assert!(on_grid(&kept, step), "dev {dev} step {step}: off grid");
                assert_eq!(kept.last().unwrap().0, data.last().unwrap().0);
                for &(t, v) in &data {
                    let err = (hold(&kept, t) - v).abs();
                    assert!(
                        err <= dev + 1e-9,
                        "dev {dev} step {step}: error {err} at t={t}"
                    );
                }
            }
        }
    }

    #[test]
    fn deadband_keeps_only_changes() {
        let setpoint: Vec<Point> = [(0, 10.0), (1, 10.0), (2, 12.0), (3, 12.0), (4, 12.0)].into();
        assert_eq!(
            deadband(&setpoint, 0.5, 0.0),
            vec![(0, 10.0), (2, 12.0), (4, 12.0)]
        );
    }

    #[test]
    fn default_step_is_a_power_of_ten_within_dev_over_4() {
        assert_eq!(default_step(0.0), 0.0);
        for dev in [0.01, 0.05, 0.4, 0.5, 1.0, 7.0] {
            let step = default_step(dev);
            assert!(
                step <= dev / 4.0 + 1e-12 && step * 10.0 > dev / 4.0,
                "dev {dev}: {step}"
            );
        }
    }
}
