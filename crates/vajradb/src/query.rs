//! The historian queries over one tag's stored points: recorded values, interpolated values,
//! plot values and time-weighted aggregates.
//!
//! A [`Series`] is a tag's history as stored: the archive's points, then the snapshot's
//! unsealed ones. Between two stored points the value is read linearly, or held from the
//! first for a step tag ([`Series::hold`]). An interval between two points has the worse of
//! their qualities (with `hold`, the first point's); a Bad interval has no value and counts
//! in no aggregate.
//!
//! Late points are merged in as they are read. A late point replaces any stored point at its
//! time, and is read back exactly. For a tag that is not lossless, merging a point into a
//! segment would bend the segment and move the values read around it, possibly beyond the
//! tag's bound, so the old values one time unit either side are stored with it: every other
//! time reads as before (up to floating-point rounding).

use crate::archive::Archive;
use crate::catalog::Codec;
use crate::codec::{self, Point};
use crate::file::Result;
use crate::snapshot::{Quality, Snapshot, is_bad};

/// A value read at some time, `None` where the quality is Bad, and its quality.
pub type Reading = (Option<f64>, Quality);

/// One tag's stored points in time order, the quality of each, and how to read between them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Series {
    pub points: Vec<Point>,
    pub quality: Vec<Quality>,
    /// Hold each value until the next point (step tags) rather than interpolate.
    pub hold: bool,
}

impl Series {
    /// `tag`'s history, stored with `codec`: its sealed points, then its unsealed ones, with
    /// its late points merged in. The newest stretch, from the last point made final to the
    /// current value, is still open, so the error bound holds there only once it is sealed.
    // ponytail: reads the tag's whole history; read only the files overlapping the range
    // (their summaries give first and last) once histories get long.
    pub fn of(archive: &Archive, snapshot: &Snapshot, tag: &str, codec: Codec) -> Result<Series> {
        let (mut points, mut quality) = archive.read(tag)?;
        let sealed = points.last().map(|p| p.0);
        let (p, q) = snapshot.unsealed(tag);
        for (p, q) in p.into_iter().zip(q) {
            // The current value can be the last sealed point as well.
            if sealed.is_none_or(|s| p.0 > s) {
                points.push(p);
                quality.push(q);
            }
        }
        let mut series = Series {
            points,
            quality,
            hold: codec == Codec::Deadband,
        };
        let (p, q) = archive.read_late(tag)?;
        let mut late: Vec<_> = p.into_iter().zip(q).collect();
        late.extend(snapshot.late(tag));
        series.merge(late, codec != Codec::Lossless);
        Ok(series)
    }

    /// Merges in `late` points, in the order written, so that the last at each time wins;
    /// with `bracket`, keeps every other time's value (see the module docs).
    pub fn merge(&mut self, late: Vec<(Point, Quality)>, bracket: bool) {
        if late.is_empty() {
            return;
        }
        // One point per time, the last written: newest first, then a stable sort.
        let mut late: Vec<_> = late.into_iter().rev().collect();
        late.sort_by_key(|(p, _)| p.0);
        late.dedup_by_key(|(p, _)| p.0);
        let is_late = |t: i64| late.binary_search_by_key(&t, |(p, _)| p.0).is_ok();
        let is_stored = |t: i64| self.points.binary_search_by_key(&t, |p| p.0).is_ok();
        let mut merged: Vec<(Point, Quality)> = Vec::new();
        if bracket {
            for &((t, _), _) in &late {
                for s in [t.checked_sub(1), t.checked_add(1)].into_iter().flatten() {
                    if !is_late(s)
                        && !is_stored(s)
                        && let Some((v, q)) = self.at(s)
                    {
                        merged.push(((s, v.unwrap_or(0.0)), q)); // a Bad value is 0, as stored
                    }
                }
            }
        }
        merged.extend(
            self.points
                .iter()
                .zip(&self.quality)
                .filter(|(p, _)| !is_late(p.0))
                .map(|(&p, &q)| (p, q)),
        );
        merged.extend(&late);
        merged.sort_by_key(|(p, _)| p.0);
        merged.dedup_by_key(|(p, _)| p.0); // two late points two apart share a bracket
        (self.points, self.quality) = merged.into_iter().unzip();
    }

    /// The stored points from `start` to `end`, both included, with their qualities.
    pub fn recorded(&self, start: i64, end: i64) -> Vec<(Point, Quality)> {
        let (a, b) = self.range(start, end);
        (a..b).map(|i| (self.points[i], self.quality[i])).collect()
    }

    /// The value at `t` and its quality: `None` outside the stored points, a `None` value in
    /// a Bad interval or at a Bad point.
    pub fn at(&self, t: i64) -> Option<Reading> {
        let n = self.points.len();
        let i = self.points.partition_point(|p| p.0 < t);
        if i < n && self.points[i].0 == t {
            let q = self.quality[i];
            return Some(((!is_bad(q)).then_some(self.points[i].1), q));
        }
        if i == 0 || i == n {
            return None;
        }
        let q = self.between(i - 1);
        let v = if self.hold {
            self.points[i - 1].1
        } else {
            codec::interpolate(&self.points[i - 1..=i], t)
        };
        Some(((!is_bad(q)).then_some(v), q))
    }

    /// The value at `start`, `start + interval`, ... up to `end`.
    ///
    /// # Panics
    /// If `interval` is not positive.
    pub fn interpolated(&self, start: i64, end: i64, interval: i64) -> Vec<(i64, Option<Reading>)> {
        assert!(interval > 0, "interval must be positive");
        (start..=end)
            .step_by(interval as usize)
            .map(|t| (t, self.at(t)))
            .collect()
    }

    /// Plot values: `start..=end` cut into `intervals` equal parts, and of the stored points
    /// in each, the first, the last, and those with the smallest and largest value that are
    /// not Bad, in time order. Enough to draw the tag at one interval per pixel without
    /// losing a spike.
    ///
    /// # Panics
    /// If `intervals` is 0.
    pub fn plot(&self, start: i64, end: i64, intervals: usize) -> Vec<(Point, Quality)> {
        assert!(intervals > 0, "intervals must be positive");
        let (a, b) = self.range(start, end);
        let width = end as i128 - start as i128 + 1;
        let part =
            |i: usize| (self.points[i].0 as i128 - start as i128) * intervals as i128 / width;
        let mut keep = Vec::new();
        let mut i = a;
        while i < b {
            let mut j = i;
            while j < b && part(j) == part(i) {
                j += 1;
            }
            let good = (i..j).filter(|&k| !is_bad(self.quality[k]));
            let v = |&k: &usize| self.points[k].1;
            let min = good.clone().min_by(|x, y| v(x).total_cmp(&v(y)));
            let max = good.max_by(|x, y| v(x).total_cmp(&v(y)));
            keep.extend([Some(i), min, max, Some(j - 1)].into_iter().flatten());
            i = j;
        }
        keep.sort_unstable();
        keep.dedup();
        keep.into_iter()
            .map(|k| (self.points[k], self.quality[k]))
            .collect()
    }

    /// The time-weighted integral of the value from `start` to `end`, over the time that is
    /// covered by stored points and not Bad, and that time. Their quotient is the
    /// time-weighted average.
    pub fn time_weighted(&self, start: i64, end: i64) -> (f64, i64) {
        let (mut integral, mut duration) = (0.0, 0);
        let first = self
            .points
            .partition_point(|p| p.0 <= start)
            .saturating_sub(1);
        for i in first..self.points.len().saturating_sub(1) {
            let (a, z) = (self.points[i], self.points[i + 1]);
            if a.0 >= end {
                break;
            }
            let (lo, hi) = (a.0.max(start), z.0.min(end));
            if lo >= hi || is_bad(self.between(i)) {
                continue;
            }
            let pair = [a, z];
            let dt = hi - lo;
            integral += dt as f64
                * if self.hold {
                    a.1
                } else {
                    (codec::interpolate(&pair, lo) + codec::interpolate(&pair, hi)) / 2.0
                };
            duration += dt;
        }
        (integral, duration)
    }

    /// Indices of the points from `start` to `end`.
    fn range(&self, start: i64, end: i64) -> (usize, usize) {
        let a = self.points.partition_point(|p| p.0 < start);
        let b = self.points.partition_point(|p| p.0 <= end);
        (a, b.max(a))
    }

    /// The quality of the interval from point `i` to the next.
    fn between(&self, i: usize) -> Quality {
        if self.hold {
            self.quality[i]
        } else {
            self.quality[i].max(self.quality[i + 1]) // the higher severity bits are the worse
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::GOOD;

    const BAD: Quality = 0x8000_0000;
    const UNCERTAIN: Quality = 0x4000_0000;

    /// 0 → 10 over t 0..10, Bad from 20 to 30, then 5 at 30 and 40.
    fn series(hold: bool) -> Series {
        Series {
            points: vec![(0, 0.0), (10, 10.0), (20, 0.0), (30, 5.0), (40, 5.0)],
            quality: vec![GOOD, UNCERTAIN, BAD, GOOD, GOOD],
            hold,
        }
    }

    #[test]
    fn reads_between_points_by_quality() {
        let s = series(false);
        assert_eq!(s.at(-1), None);
        assert_eq!(s.at(41), None);
        assert_eq!(s.at(5), Some((Some(5.0), UNCERTAIN))); // the worse of the two
        assert_eq!(s.at(10), Some((Some(10.0), UNCERTAIN)));
        assert_eq!(s.at(15), Some((None, BAD)));
        assert_eq!(s.at(20), Some((None, BAD)));
        assert_eq!(s.at(25), Some((None, BAD)));
        assert_eq!(s.at(35), Some((Some(5.0), GOOD)));
        let h = series(true);
        assert_eq!(h.at(5), Some((Some(0.0), GOOD)));
        assert_eq!(h.at(15), Some((Some(10.0), UNCERTAIN))); // held from the Uncertain point
        assert_eq!(h.at(25), Some((None, BAD)));
        let at: Vec<_> = s.interpolated(0, 40, 15).into_iter().map(|x| x.0).collect();
        assert_eq!(at, [0, 15, 30]);
    }

    #[test]
    fn recorded_and_plot() {
        let s = series(false);
        assert_eq!(s.recorded(10, 30).len(), 3);
        assert_eq!(s.recorded(11, 19), []);
        assert_eq!(s.recorded(50, 40), []);
        // One interval: first, last, min and max; the Bad 0 is neither min nor max.
        let p: Vec<i64> = s.plot(0, 40, 1).iter().map(|x| x.0.0).collect();
        assert_eq!(p, [0, 10, 40]);
        // Plenty of intervals: every point.
        assert_eq!(s.plot(0, 40, 1000).len(), 5);
        // A spike inside an interval survives.
        let spike = Series {
            points: (0..100)
                .map(|t| (t, if t == 57 { 9.0 } else { 1.0 }))
                .collect(),
            quality: vec![GOOD; 100],
            hold: false,
        };
        let p: Vec<i64> = spike.plot(0, 99, 2).iter().map(|x| x.0.0).collect();
        assert_eq!(p, [0, 49, 50, 57, 99]);
    }

    fn settings(tag: &str) -> Option<crate::catalog::Settings> {
        let codec = match tag {
            "door" => Codec::SwingingDoor,
            "pla" => Codec::Pla,
            "band" => Codec::Deadband,
            _ => Codec::Lossless,
        };
        Some(crate::catalog::Settings {
            codec,
            dev: DEV,
            step: 0.1,
            max_gap: 0,
        })
    }

    const DEV: f64 = 0.5;

    fn reading(t: i64) -> f64 {
        50.0 + 10.0 * (t as f64 / 40.0).sin() + 0.2 * ((t * 7919) % 11) as f64 / 11.0
    }

    /// Times that arrive late: every seventh, and an outage from 1500 to 1600.
    fn is_late(t: i64) -> bool {
        t % 7 == 3 || (1500..1600).contains(&t)
    }

    /// A late point that is Bad.
    const BAD_AT: i64 = 2403;

    #[test]
    fn late_points_merge_in_order_within_the_bound() {
        use crate::file::Format;
        let dir = std::env::temp_dir().join(format!("vajradb-query-late-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let open = || {
            let a = Archive::open(&dir.join("archive"), Format::Vortex).unwrap();
            let sealed = ["door", "pla", "band", "exact"]
                .into_iter()
                .filter_map(|t| Some((t.to_string(), a.summaries(t).last()?.last)));
            let s = Snapshot::open(&dir.join("snapshot"), settings, sealed).unwrap();
            (s, a)
        };
        let (mut snapshot, mut archive) = open();
        let tags = ["door", "pla", "band", "exact"];
        let write = |s: &mut Snapshot, times: &[i64], wrong: bool| {
            for &t in times {
                let v = reading(t) + if wrong { 100.0 } else { 0.0 };
                let q = if t == BAD_AT && !wrong { BAD } else { GOOD };
                s.write(&tags.map(|tag| (tag, (t, v), q))).unwrap();
            }
        };
        // Late times in a scrambled order.
        let mut late: Vec<i64> = (0..3000).filter(|&t| is_late(t)).collect();
        late.sort_by_key(|t| (t * 7919) % 10007);
        let (old, new): (Vec<i64>, Vec<i64>) = late.iter().partition(|&&t| t < 2000);
        let on_time: Vec<i64> = (0..3000).filter(|&t| !is_late(t)).collect();
        let seal = |s: &mut Snapshot, a: &mut Archive| s.seal(|b| a.write(b)).unwrap();

        write(&mut snapshot, &on_time[..on_time.len() / 2], false);
        seal(&mut snapshot, &mut archive);
        // Older than sealed points, and inside the open stretch: wrong values first.
        write(&mut snapshot, &on_time[on_time.len() / 2..], false);
        write(&mut snapshot, &old, true);
        write(&mut snapshot, &new, true);
        seal(&mut snapshot, &mut archive);
        // Then the right values: a later late file, then the snapshot, win.
        write(&mut snapshot, &old, false);
        seal(&mut snapshot, &mut archive);
        write(&mut snapshot, &new, true);
        write(&mut snapshot, &new, false);
        drop((snapshot, archive));

        let (snapshot, archive) = open(); // a restart
        for tag in tags {
            let s = Series::of(&archive, &snapshot, tag, settings(tag).unwrap().codec).unwrap();
            assert!(
                s.points.windows(2).all(|w| w[0].0 < w[1].0),
                "{tag}: in order"
            );
            for t in 0..3000 {
                let (v, q) = s.at(t).unwrap();
                if t == BAD_AT {
                    assert_eq!((v, q), (None, BAD), "{tag}");
                } else if is_late(t) {
                    assert_eq!(v, Some(reading(t)), "{tag} at {t}: late points are exact");
                } else {
                    let err = (v.unwrap() - reading(t)).abs();
                    assert!(err <= DEV + 1e-9, "{tag} at {t}: off by {err}");
                }
            }
            if tag == "exact" {
                assert_eq!(s.points.len(), 3000, "lossless: no points added");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn time_weighted_skips_bad_and_clips() {
        let s = series(false);
        // 0..10 ramps to 10 (area 50), 10..30 is Bad (it ends at a Bad point), 30..40 at 5.
        assert_eq!(s.time_weighted(0, 40), (100.0, 20));
        assert_eq!(s.time_weighted(-100, 100), (100.0, 20));
        assert_eq!(s.time_weighted(5, 15), (37.5, 5)); // 5 → 10, then Bad
        assert_eq!(s.time_weighted(22, 28), (0.0, 0));
        assert_eq!(s.time_weighted(7, 7), (0.0, 0));
        let h = series(true);
        assert_eq!(
            h.time_weighted(0, 40),
            (0.0 * 10.0 + 10.0 * 10.0 + 5.0 * 10.0, 30)
        );
        assert_eq!(h.time_weighted(15, 35), (10.0 * 5.0 + 5.0 * 5.0, 10));
    }
}
