//! Error-bounded compression for time series.
//!
//! [`swinging_door`] and [`pla`] are for continuous tags: straight lines between kept points pass
//! within `dev` of every original point. [`deadband`] is for step tags: holding each kept
//! value until the next one stays within `dev`. All snap stored values to multiples of
//! `step`, so they can later be stored as whole numbers `value / step`.
//!
//! Each codec is a streaming struct ([`SwingingDoor`], [`Pla`], [`Deadband`]): `push` takes
//! one point and appends any point now final, `finish` appends the rest. The functions of
//! the same names run one over a slice.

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

/// Runs a streaming codec over a slice: every point through `push`, then `finish`.
fn run<C>(
    points: &[Point],
    mut codec: C,
    push: fn(&mut C, Point, &mut Vec<Point>),
    finish: fn(C, &mut Vec<Point>),
) -> Vec<Point> {
    let mut out = Vec::new();
    for &p in points {
        push(&mut codec, p, &mut out);
    }
    finish(codec, &mut out);
    out
}

/// Swinging door trending over a slice: the points to store. See [`SwingingDoor`].
pub fn swinging_door(points: &[Point], dev: f64, step: f64) -> Vec<Point> {
    run(
        points,
        SwingingDoor::new(dev, step),
        SwingingDoor::push,
        SwingingDoor::finish,
    )
}

/// Swinging door trending, one point at a time. Linear interpolation between the stored
/// points reproduces every input value to within `dev`. Stored values are multiples of `step`
/// (0 = no snapping), and a point is always stored at the first and last timestamp.
///
/// Unlike classic swinging door, which stores the raw value where the doors close (and can
/// then miss an earlier point by up to 3 × `dev`), each stored point lies on a line inside
/// every error band of its segment, so the bound holds. The doors use `dev - step / 2`:
/// each segment starts at an exact stored point and only its end moves when snapped, by at
/// most `step / 2`.
#[derive(Clone, Debug)]
pub struct SwingingDoor {
    dev: f64,
    step: f64,
    /// The last stored point, the doors' slopes from it, and the last point seen.
    state: Option<(Point, f64, f64, Point)>,
}

impl SwingingDoor {
    /// Panics if `dev` or `step` is out of range.
    pub fn new(dev: f64, step: f64) -> Self {
        check(dev, step);
        let dev = dev - step / 2.0;
        Self {
            dev,
            step,
            state: None,
        }
    }

    /// Takes the next point and appends to `out` any point now final: the first point, or
    /// the end of a segment that `p` can't join. Panics if `p` is not after the last point.
    pub fn push(&mut self, p: Point, out: &mut Vec<Point>) {
        let Some((anchor, upper, lower, prev)) = self.state else {
            let anchor = (p.0, snap(p.1, self.step));
            out.push(anchor);
            self.state = Some((anchor, f64::INFINITY, f64::NEG_INFINITY, p));
            return;
        };
        assert!(p.0 > prev.0, "timestamps must be strictly increasing");
        let (up, lo) = doors(anchor, p, self.dev);
        self.state = Some(if lower.max(lo) > upper.min(up) {
            // p can't join this segment: end it at prev, on a line inside every band so far.
            let end = on_line(anchor, prev.0, lower, upper, self.step);
            out.push(end);
            let (up, lo) = doors(end, p, self.dev);
            (end, up, lo, p)
        } else {
            (anchor, upper.min(up), lower.max(lo), p)
        });
    }
}

impl SwingingDoor {
    /// Appends the last point to store, ending the series (or a block).
    pub fn finish(self, out: &mut Vec<Point>) {
        if let Some((anchor, upper, lower, prev)) = self.state
            && prev.0 != anchor.0
        {
            out.push(on_line(anchor, prev.0, lower, upper, self.step));
        }
    }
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

/// Segments that need not connect, over a slice: the points to store. See [`Pla`].
pub fn pla(points: &[Point], dev: f64, step: f64) -> Vec<Point> {
    run(points, Pla::new(dev, step), Pla::push, Pla::finish)
}

/// Optimal piecewise linear approximation with segments that need not connect, one point at
/// a time: the fewest segments such that each passes within `dev` of every point it covers
/// (O'Rourke 1981; the optimal streaming PLA of Luo and Yi, ICDE 2015). Each segment is
/// stored as its two end points, so [`interpolate`] reads it back; between segments it joins
/// consecutive samples, where there is nothing to bound. Stored values are multiples of
/// `step` (0 = no snapping), and a point is always stored at the first and last timestamp.
///
/// Segments are fitted with `dev - step / 2` and both ends are then snapped, each moving by at
/// most `step / 2`, so the total error stays within `dev`.
#[derive(Clone, Debug)]
pub struct Pla {
    dev: f64,
    step: f64,
    /// The open segment: its first point, its last point, and the feasible lines
    /// `v = b + a * (t - t0)` as a convex polygon of (a, b), empty while it has one point.
    seg: Option<(Point, Point, Polygon)>,
}

impl Pla {
    /// Panics if `dev` or `step` is out of range.
    pub fn new(dev: f64, step: f64) -> Self {
        check(dev, step);
        let dev = dev - step / 2.0;
        Self {
            dev,
            step,
            seg: None,
        }
    }

    /// Takes the next point and appends to `out` the two ends of the open segment if `p`
    /// can't join it. Panics if `p` is not after the last point.
    pub fn push(&mut self, p: Point, out: &mut Vec<Point>) {
        let dev = self.dev;
        let Some((first, last, poly)) = &mut self.seg else {
            self.seg = Some((p, p, Vec::new()));
            return;
        };
        assert!(p.0 > last.0, "timestamps must be strictly increasing");
        let (t0, v0) = *first;
        let dt = (p.0 - t0) as f64;
        if poly.is_empty() {
            // The first two points' bands give a parallelogram.
            let v1 = p.1;
            *poly = vec![
                ((v1 - v0) / dt, v0 - dev),
                ((v1 + 2.0 * dev - v0) / dt, v0 - dev),
                ((v1 - v0) / dt, v0 + dev),
                ((v1 - 2.0 * dev - v0) / dt, v0 + dev),
            ];
            *last = p;
            return;
        }
        let tol = 1e-12 * p.1.abs().max(1.0);
        let clipped = clip(
            &clip(poly, dt, p.1 + dev + tol, 1.0),
            dt,
            -(p.1 - dev - tol),
            -1.0,
        );
        if clipped.is_empty() {
            self.emit(out);
            self.seg = Some((p, p, Vec::new()));
        } else {
            *poly = clipped;
            *last = p;
        }
    }

    /// Appends the ends of the open segment, ending the series (or a block).
    pub fn finish(mut self, out: &mut Vec<Point>) {
        self.emit(out);
    }

    fn emit(&mut self, out: &mut Vec<Point>) {
        let Some(((t0, v0), (t1, _), poly)) = self.seg.take() else {
            return;
        };
        if poly.is_empty() {
            out.push((t0, snap(v0, self.step)));
            return;
        }
        // The centroid of the vertices lies inside the polygon: a line that fits every point.
        let k = poly.len() as f64;
        let (a, b) = poly
            .iter()
            .fold((0.0, 0.0), |s, p| (s.0 + p.0 / k, s.1 + p.1 / k));
        out.push((t0, snap(b, self.step)));
        out.push((t1, snap(b + a * (t1 - t0) as f64, self.step)));
    }
}

/// A convex polygon of lines `(slope, start value)`, as vertices in order.
type Polygon = Vec<(f64, f64)>;

/// The part of convex polygon `poly` (vertices (a, b), in order) where
/// `sign * (b + a * dt) <= limit` (Sutherland-Hodgman against one half-plane).
// ponytail: O(points x vertices); the hull-based O(n) algorithm of Luo and Yi if it gets hot.
fn clip(poly: &[(f64, f64)], dt: f64, limit: f64, sign: f64) -> Polygon {
    let f = |p: (f64, f64)| sign * (p.1 + p.0 * dt) - limit;
    let mut out = Vec::new();
    for (i, &p) in poly.iter().enumerate() {
        let q = poly[(i + 1) % poly.len()];
        let (fp, fq) = (f(p), f(q));
        if fp <= 0.0 {
            out.push(p);
        }
        if (fp < 0.0 && fq > 0.0) || (fp > 0.0 && fq < 0.0) {
            let r = fp / (fp - fq);
            out.push((p.0 + r * (q.0 - p.0), p.1 + r * (q.1 - p.1)));
        }
    }
    out
}

/// Deadband over a slice: the points to store. See [`Deadband`].
pub fn deadband(points: &[Point], dev: f64, step: f64) -> Vec<Point> {
    run(
        points,
        Deadband::new(dev, step),
        Deadband::push,
        Deadband::finish,
    )
}

/// Deadband for step tags (setpoints, states), one point at a time. Stores a point when the
/// value moves more than `dev` from the last stored value; holding each stored value until
/// the next one ([`hold`]) reproduces every input to within `dev`. Stored values are
/// multiples of `step` (0 = no snapping), and a point is always stored at the first and last
/// timestamp.
#[derive(Clone, Debug)]
pub struct Deadband {
    dev: f64,
    step: f64,
    /// The last stored point and the last timestamp seen.
    state: Option<(Point, i64)>,
}

impl Deadband {
    /// Panics if `dev` or `step` is out of range.
    pub fn new(dev: f64, step: f64) -> Self {
        check(dev, step);
        Self {
            dev,
            step,
            state: None,
        }
    }

    /// Takes the next point and appends it to `out`, snapped, if it is the first or has moved
    /// more than `dev` from the last stored value. Panics if `p` is not after the last point.
    pub fn push(&mut self, (t, v): Point, out: &mut Vec<Point>) {
        let kept = match self.state {
            None => None,
            Some((kept, prev_t)) => {
                assert!(t > prev_t, "timestamps must be strictly increasing");
                Some(kept)
            }
        };
        let kept = match kept {
            Some(kept) if (v - kept.1).abs() <= self.dev => kept,
            _ => {
                let p = (t, snap(v, self.step));
                out.push(p);
                p
            }
        };
        self.state = Some((kept, t));
    }

    /// Appends the held value at the last timestamp, if not already stored, ending the series
    /// (or a block).
    pub fn finish(self, out: &mut Vec<Point>) {
        if let Some((kept, prev_t)) = self.state
            && kept.0 != prev_t
        {
            out.push((prev_t, kept.1));
        }
    }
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
                for (name, kept) in [
                    ("door", swinging_door(&data, dev, step)),
                    ("pla", pla(&data, dev, step)),
                ] {
                    // At step = 2 * dev the band has zero width and noisy data keeps every point.
                    assert!(step == 2.0 * dev || kept.len() < data.len(), "{name}");
                    assert!(
                        on_grid(&kept, step),
                        "{name} dev {dev} step {step}: off grid"
                    );
                    assert_eq!(kept.first().unwrap().0, data[0].0);
                    assert_eq!(kept.last().unwrap().0, data.last().unwrap().0);
                    for &(t, v) in &data {
                        let err = (interpolate(&kept, t) - v).abs();
                        assert!(
                            err <= dev + 1e-9,
                            "{name} dev {dev} step {step}: error {err} at t={t}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn straight_line_keeps_two_points() {
        let line: Vec<Point> = (0..100).map(|i| (i, 2.0 * i as f64)).collect();
        assert_eq!(swinging_door(&line, 0.0, 0.0), vec![(0, 0.0), (99, 198.0)]);
        assert_eq!(pla(&line, 0.0, 0.0), vec![(0, 0.0), (99, 198.0)]);
    }

    #[test]
    fn pla_splits_at_a_jump() {
        let jump: Vec<Point> = (0..10)
            .map(|i| (i, if i < 5 { 0.0 } else { 10.0 }))
            .collect();
        assert_eq!(
            pla(&jump, 0.1, 0.1),
            vec![(0, 0.0), (4, 0.0), (5, 10.0), (9, 10.0)]
        );
        assert_eq!(pla(&jump[..1], 0.1, 0.0), vec![(0, 0.0)]);
        assert!(pla(&[], 0.1, 0.0).is_empty());
    }

    #[test]
    fn push_emits_points_as_soon_as_final() {
        // Flat at 0 until t = 4, then 10: pushing t = 5 makes the first segment final.
        let jump: Vec<Point> = (0..10)
            .map(|i| (i, if i < 5 { 0.0 } else { 10.0 }))
            .collect();
        let (dev, step) = (0.1, 0.1);
        let (mut door, mut line, mut band) = (
            SwingingDoor::new(dev, step),
            Pla::new(dev, step),
            Deadband::new(dev, step),
        );
        let (mut d, mut l, mut b) = (Vec::new(), Vec::new(), Vec::new());
        for &p in &jump[..6] {
            door.push(p, &mut d);
            line.push(p, &mut l);
            band.push(p, &mut b);
        }
        assert_eq!(d, vec![(0, 0.0), (4, 0.0)]);
        assert_eq!(l, vec![(0, 0.0), (4, 0.0)]);
        assert_eq!(b, vec![(0, 0.0), (5, 10.0)]);
        // A block ends with finish; a fresh codec starts the next one.
        door.finish(&mut d);
        assert_eq!(d.last(), Some(&(5, 10.0)));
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
