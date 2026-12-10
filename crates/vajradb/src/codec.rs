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
//!
//! Each codec also takes a maximum time between stored points (`max_gap`, 0 = none): it then
//! stores a point at the last reading before the time since the last stored point would
//! exceed it, even if the value is within the bound. A gap between stored points is longer
//! than `max_gap` only where the input itself has no reading in between.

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

/// Whether a point at `t` would leave too long a gap after the last stored point `anchor`,
/// so the last reading `prev` must be stored first: only if it is not stored already.
fn too_long(max_gap: i64, anchor: i64, prev: i64, t: i64) -> bool {
    max_gap > 0 && prev > anchor && t.saturating_sub(anchor) > max_gap
}

fn check_gap(max_gap: i64) -> i64 {
    assert!(max_gap >= 0, "max_gap must be >= 0");
    max_gap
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
    max_gap: i64,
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
            max_gap: 0,
            state: None,
        }
    }

    /// Also ends a segment at the last reading when `p` would be more than `max_gap` after the
    /// segment's start (0 = no maximum). Panics if `max_gap` is negative.
    pub fn max_gap(self, max_gap: i64) -> Self {
        Self {
            max_gap: check_gap(max_gap),
            ..self
        }
    }

    /// Takes the next point and appends to `out` any point now final: the first point, or
    /// the end of a segment that `p` can't join (or that would grow longer than `max_gap`).
    /// Panics if `p` is not after the last point.
    pub fn push(&mut self, p: Point, out: &mut Vec<Point>) {
        let Some((anchor, upper, lower, prev)) = self.state else {
            let anchor = (p.0, snap(p.1, self.step));
            out.push(anchor);
            self.state = Some((anchor, f64::INFINITY, f64::NEG_INFINITY, p));
            return;
        };
        assert!(p.0 > prev.0, "timestamps must be strictly increasing");
        let (up, lo) = doors(anchor, p, self.dev);
        self.state = Some(
            if lower.max(lo) > upper.min(up) || too_long(self.max_gap, anchor.0, prev.0, p.0) {
                // p can't join this segment: end it at prev, on a line inside every band so far.
                let end = on_line(anchor, prev.0, lower, upper, self.step);
                out.push(end);
                let (up, lo) = doors(end, p, self.dev);
                (end, up, lo, p)
            } else {
                (anchor, upper.min(up), lower.max(lo), p)
            },
        );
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
    max_gap: i64,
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
            max_gap: 0,
            seg: None,
        }
    }

    /// Also ends a segment at the last reading when `p` would be more than `max_gap` after the
    /// segment's start (0 = no maximum). Panics if `max_gap` is negative.
    pub fn max_gap(self, max_gap: i64) -> Self {
        Self {
            max_gap: check_gap(max_gap),
            ..self
        }
    }

    /// Takes the next point and appends to `out` the two ends of the open segment if `p`
    /// can't join it (or it would grow longer than `max_gap`). Panics if `p` is not after the
    /// last point.
    pub fn push(&mut self, p: Point, out: &mut Vec<Point>) {
        let dev = self.dev;
        let Some((first, last, poly)) = &mut self.seg else {
            self.seg = Some((p, p, Vec::new()));
            return;
        };
        assert!(p.0 > last.0, "timestamps must be strictly increasing");
        if too_long(self.max_gap, first.0, last.0, p.0) {
            self.emit(out);
            self.seg = Some((p, p, Vec::new()));
            return;
        }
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
    max_gap: i64,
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
            max_gap: 0,
            state: None,
        }
    }

    /// Also stores the held value again at the last reading when `p` would be more than
    /// `max_gap` after the last stored point (0 = no maximum). Panics if `max_gap` is negative.
    pub fn max_gap(self, max_gap: i64) -> Self {
        Self {
            max_gap: check_gap(max_gap),
            ..self
        }
    }

    /// Takes the next point and appends it to `out`, snapped, if it is the first or has moved
    /// more than `dev` from the last stored value; before it, the held value at the last
    /// reading if `p` would otherwise be more than `max_gap` after the last stored point.
    /// Panics if `p` is not after the last point.
    pub fn push(&mut self, (t, v): Point, out: &mut Vec<Point>) {
        let kept = match self.state {
            None => None,
            Some((kept, prev_t)) => {
                assert!(t > prev_t, "timestamps must be strictly increasing");
                if too_long(self.max_gap, kept.0, prev_t, t) {
                    // Holding the same value: what is read back does not change.
                    out.push((prev_t, kept.1));
                    Some((prev_t, kept.1))
                } else {
                    Some(kept)
                }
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

/// The noise floor of `points`: the standard deviation of their noise, estimated from second
/// differences (`v[i+1] - 2 v[i] + v[i-1]`, which cancel a trend that is near straight over
/// three samples) robustly, by their median absolute value, so steps and spikes barely move it.
/// Scaled so that for Gaussian white noise of standard deviation σ it gives σ (a second
/// difference of white noise has variance 6σ²). Assumes even sampling; 0 for fewer than three
/// finite values, or when most second differences are 0 (a step or coarsely quantised
/// signal). Never panics.
pub fn noise(points: &[Point]) -> f64 {
    let mut d: Vec<f64> = (points.windows(3))
        .map(|w| (w[2].1 - 2.0 * w[1].1 + w[0].1).abs())
        .filter(|d| d.is_finite())
        .collect();
    if d.is_empty() {
        return 0.0;
    }
    let mid = d.len() / 2;
    let median = *d.select_nth_unstable_by(mid, f64::total_cmp).1;
    // 1.4826: the median absolute value of a standard normal is 1 / 1.4826.
    median * 1.4826 / 6f64.sqrt()
}

/// An error bound for a signal with noise of standard deviation `noise` (see [`noise`]): three
/// times it, rounded up to 1, 2 or 5 times a power of ten, so the codec does not store the
/// noise and the bound reads easily. 0 for no noise (`noise` 0 or not finite).
pub fn suggest_dev(noise: f64) -> f64 {
    if !(noise.is_finite() && noise > 0.0) {
        return 0.0;
    }
    let x = 3.0 * noise;
    let p = 10f64.powi(x.log10().floor() as i32);
    // ponytail: 1e-9 slack keeps 3σ that is already round from going up a notch.
    [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .map(|m| m * p)
        .find(|&v| v >= x * (1.0 - 1e-9))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The noise floor of the synthetic signal, whose noise is uniform over `noise` wide
    /// (standard deviation `noise / √12`), comes out within 15%; its sine alone reads as
    /// almost none; the suggested bound is 3σ rounded up to 1, 2 or 5.
    #[test]
    fn noise_floor_of_the_synthetic_signal() {
        for width in [0.05, 0.2, 1.0, 4.0] {
            let sigma = width / 12f64.sqrt();
            let got = noise(&synthetic(100_000, width));
            // The scaling is for Gaussian noise; this uniform noise reads about 11% high.
            assert!(
                (got / sigma - 1.0).abs() < 0.15,
                "{width}: {got} vs {sigma}"
            );
            let dev = suggest_dev(got);
            assert!(dev >= 3.0 * got && dev < 7.5 * got, "{width}: {dev}");
        }
        assert!(noise(&synthetic(100_000, 0.0)) < 1e-4);
        assert_eq!(noise(&[(0, 1.0), (1, 2.0)]), 0.0);
        let steps: Vec<Point> = (0..100).map(|i| (i, (i / 10) as f64)).collect();
        assert_eq!(noise(&steps), 0.0, "a step signal: no noise");
        assert_eq!(suggest_dev(0.0), 0.0);
        assert_eq!(suggest_dev(0.1), 0.5);
        assert_eq!(suggest_dev(1.0 / 3.0), 1.0);
        assert_eq!(suggest_dev(0.05), 0.2);
    }

    /// Every stored value is a whole multiple of `step`.
    fn on_grid(kept: &[Point], step: f64) -> bool {
        step == 0.0
            || kept
                .iter()
                .all(|&(_, v)| ((v / step).round() * step - v).abs() < 1e-9)
    }

    /// The three codecs over a slice, with a maximum gap.
    fn door_gap(points: &[Point], dev: f64, step: f64, max_gap: i64) -> Vec<Point> {
        let c = SwingingDoor::new(dev, step).max_gap(max_gap);
        run(points, c, SwingingDoor::push, SwingingDoor::finish)
    }
    fn pla_gap(points: &[Point], dev: f64, step: f64, max_gap: i64) -> Vec<Point> {
        run(
            points,
            Pla::new(dev, step).max_gap(max_gap),
            Pla::push,
            Pla::finish,
        )
    }
    fn band_gap(points: &[Point], dev: f64, step: f64, max_gap: i64) -> Vec<Point> {
        let c = Deadband::new(dev, step).max_gap(max_gap);
        run(points, c, Deadband::push, Deadband::finish)
    }

    /// Every gap between stored points is at most `max_gap`, or has no reading inside it.
    fn gaps_ok(data: &[Point], kept: &[Point], max_gap: i64) -> bool {
        kept.windows(2).all(|w| {
            w[1].0 - w[0].0 <= max_gap || !data.iter().any(|&(t, _)| w[0].0 < t && t < w[1].0)
        })
    }

    #[test]
    fn error_stays_within_dev() {
        let data = synthetic(20_000, 0.2);
        for dev in [0.05, 0.1, 0.5, 1.0] {
            for step in [0.0, default_step(dev), 2.0 * dev] {
                // A maximum of 0 is none; 30 s is longer than most segments at dev 0.5 and up.
                for max_gap in [0, 30_000] {
                    for (name, kept) in [
                        ("door", door_gap(&data, dev, step, max_gap)),
                        ("pla", pla_gap(&data, dev, step, max_gap)),
                    ] {
                        assert!(max_gap == 0 || gaps_ok(&data, &kept, max_gap), "{name}");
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
                for max_gap in [0, 30_000] {
                    let kept = band_gap(&data, dev, step, max_gap);
                    assert!(max_gap == 0 || gaps_ok(&data, &kept, max_gap));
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
    }

    #[test]
    fn no_gap_longer_than_the_maximum() {
        // A flat tag read every second, then silent for 100 s (an input gap no codec can
        // fill), then drifting slowly within the bound: without a maximum, two or three points.
        let mut data: Vec<Point> = (0..60).map(|i| (i, 5.0)).collect();
        data.extend((160..260).map(|i| (i, 5.0 + 0.001 * (i - 160) as f64)));
        let (dev, step, max_gap) = (0.5, 0.1, 10);
        for (name, kept, hold_back) in [
            ("door", door_gap(&data, dev, step, max_gap), false),
            ("pla", pla_gap(&data, dev, step, max_gap), false),
            ("band", band_gap(&data, dev, step, max_gap), true),
        ] {
            assert!(gaps_ok(&data, &kept, max_gap), "{name}: {kept:?}");
            // The one longer gap is the input's own, between its readings at 59 and 160.
            let long: Vec<_> = kept
                .windows(2)
                .filter(|w| w[1].0 - w[0].0 > max_gap)
                .map(|w| (w[0].0, w[1].0))
                .collect();
            assert_eq!(long, vec![(59, 160)], "{name}");
            for &(t, v) in &data {
                let back = if hold_back {
                    hold(&kept, t)
                } else {
                    interpolate(&kept, t)
                };
                assert!((back - v).abs() <= dev + 1e-9, "{name} at {t}");
            }
        }
        // Without a maximum the flat stretches keep few points.
        assert!(swinging_door(&data, dev, step).len() <= 4);
        assert!(deadband(&data, dev, step).len() <= 3);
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
