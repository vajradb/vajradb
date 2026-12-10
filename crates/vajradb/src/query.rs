//! The historian queries over one tag's stored points: recorded values, interpolated values,
//! plot values, time-weighted aggregates and statistics per interval.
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

use crate::archive::{Archive, Summary};
use crate::catalog::Codec;
use crate::codec::{self, Point};
use crate::file::Result;
use crate::snapshot::{Quality, Unsealed, is_bad};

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
    /// `tag`'s history around `start..=end`, stored with `codec`: its sealed points, then its
    /// unsealed ones, with its late points merged in. The newest stretch, from the last point
    /// made final to the current value, is still open, so the error bound holds there only
    /// once it is sealed.
    ///
    /// The series holds every point from `start` to `end`, the last point before `start` and
    /// the first after `end` (where the whole history has such points), exactly as the whole
    /// history ([`i64::MIN`] to [`i64::MAX`]) holds them, and no point that the whole history
    /// does not hold. So [`Series::recorded`], [`Series::interpolated`], [`Series::plot`],
    /// [`Series::time_weighted`] and [`Series::at`] answer within `start..=end` exactly as on
    /// the whole history. Only the archive files that can hold such points are read: those
    /// whose blocks overlap the range and the nearest either side, and the late files with a
    /// point between those nearest points.
    pub fn of(
        archive: &Archive,
        snapshot: &dyn Unsealed,
        tag: &str,
        codec: Codec,
        start: i64,
        end: i64,
    ) -> Result<Series> {
        Ok(Self::of_with(archive, snapshot, tag, codec, start, end, None)?.0)
    }

    /// [`Series::of`], but with `summarized`, each archive block inside `start..=end` that it
    /// accepts, and that no late point comes within one time unit of, is not read: it stands as the points
    /// [`Archive::read_around_with`] gives for it, and its summary is returned. The series
    /// is then right only outside those blocks, and only at the points standing for them.
    /// The late files are read once either way.
    fn of_with(
        archive: &Archive,
        snapshot: &dyn Unsealed,
        tag: &str,
        codec: Codec,
        start: i64,
        end: i64,
        summarized: Option<&dyn Fn(&Summary) -> bool>,
    ) -> Result<(Series, Vec<Summary>)> {
        let end = end.max(start);
        let hold = codec == Codec::Deadband;
        let snapshot_late = snapshot.late(tag);
        let blocks = archive.summaries(tag);
        let sealed = blocks.last().map(|s| s.last.0.0);
        let (p, q) = snapshot.unsealed(tag);
        // The current value can be the last sealed point as well.
        let unsealed: Vec<_> = p
            .into_iter()
            .zip(q)
            .filter(|(p, _)| sealed.is_none_or(|s| p.0 > s))
            .collect();
        // A late point within a block, or a bracket one unit outside it, changes its points,
        // so with summaries the late points are read first, to tell which blocks they leave
        // alone, and once: over all the merge below needs, from `a - 1` to `b + 1`. `a` and
        // `b` are known only once the stored points are read, so they are bounded from the
        // summaries: the block holding `a` is read (it is not inside the range), and its
        // first point is at or before `a`, or its last is `a` if it ends before the range;
        // likewise for `b`. An unsealed point is known exactly.
        let mut early = None;
        if summarized.is_some() {
            let i = blocks.partition_point(|s| s.first.0.0 < start);
            let a = i.checked_sub(1).map(|i| {
                let s = blocks[i];
                if s.last.0.0 < start { s.last } else { s.first }.0.0
            });
            let a = a.max(
                unsealed
                    .iter()
                    .rev()
                    .find(|(p, _)| p.0 < start)
                    .map(|p| p.0.0),
            );
            let j = blocks.partition_point(|s| s.last.0.0 <= end);
            let b = blocks
                .get(j)
                .map(|s| if s.first.0.0 > end { s.first } else { s.last }.0.0);
            let b = match (b, unsealed.iter().find(|(p, _)| p.0 > end)) {
                (Some(b), Some((p, _))) => Some(b.min(p.0)),
                (b, p) => b.or(p.map(|p| p.0.0)),
            };
            let lo = a.map_or(i64::MIN, |a| a.saturating_sub(1));
            let hi = b.map_or(i64::MAX, |b| b.saturating_add(1));
            early = Some(archive.read_late(tag, lo, hi)?);
        }
        let mut near: Vec<i64> = early
            .iter()
            .flat_map(|(p, _)| p.iter().map(|p| p.0))
            .collect();
        near.extend(snapshot_late.iter().map(|(p, _)| p.0));
        near.sort_unstable();
        let untouched = |s: &Summary| {
            let (lo, hi) = (s.first.0.0.saturating_sub(1), s.last.0.0.saturating_add(1));
            let i = near.partition_point(|&t| t < lo);
            near.get(i).is_none_or(|&t| t > hi)
        };
        // Only blocks inside the range: the points nearest outside it are then all read.
        let (mut points, mut quality, spans) = archive.read_around_with(tag, start, end, &|s| {
            summarized.is_some_and(|f| {
                s.hold == hold && start <= s.first.0.0 && s.last.0.0 <= end && f(s) && untouched(s)
            })
        })?;
        for (p, q) in unsealed {
            points.push(p);
            quality.push(q);
        }
        let mut series = Series {
            points,
            quality,
            hold,
        };
        // The stored points nearest outside the range, `a` before and `b` after, are kept or
        // replaced by a late point at their time, so the merged history has a point at each:
        // only what lies from `a` to `b` is needed, and only late points from `a - 1` to
        // `b + 1` change it (with their brackets). Without `a`, every late point before the
        // range counts, but no bracket can fall there.
        let before = series.points.partition_point(|p| p.0 < start);
        let a = before.checked_sub(1).map(|i| series.points[i].0);
        let b = series
            .points
            .get(series.points.partition_point(|p| p.0 <= end))
            .map(|p| p.0);
        let lo = a.map_or(i64::MIN, |a| a.saturating_sub(1));
        let hi = b.map_or(i64::MAX, |b| b.saturating_add(1));
        let (p, q) = match early {
            Some(late) => late,
            None => archive.read_late(tag, lo, hi)?,
        };
        let mut late: Vec<_> = p.into_iter().zip(q).collect();
        late.extend(snapshot_late);
        late.retain(|(p, _)| (lo..=hi).contains(&p.0));
        series.merge(late, codec != Codec::Lossless);
        // Beyond `a` and `b` the stored points read may be missing some, so the merge may
        // differ from the whole history's there: drop it.
        let (lo, hi) = (a.unwrap_or(i64::MIN), b.unwrap_or(i64::MAX));
        let i = series.points.partition_point(|p| p.0 < lo);
        let j = series.points.partition_point(|p| p.0 <= hi);
        series.points.truncate(j);
        series.quality.truncate(j);
        series.points.drain(..i);
        series.quality.drain(..i);
        Ok((series, spans))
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
        self.time_weighted_with(start, end, &[])
    }

    /// [`Series::time_weighted`], with the blocks `spans` (in time order, each from `start`
    /// to `end`) taken from their summaries rather than from the points standing for them.
    fn time_weighted_with(&self, start: i64, end: i64, spans: &[Summary]) -> (f64, i64) {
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
            let span = spans.partition_point(|s| s.first.0.0 <= a.0).checked_sub(1);
            if let Some(s) = span.map(|k| &spans[k]).filter(|s| z.0 <= s.last.0.0) {
                if a.0 == s.first.0.0 {
                    integral += s.integral;
                    duration += s.duration;
                }
                continue;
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

    /// Statistics of `start..=end` cut into intervals `interval` wide from `start`, the last
    /// one ending at `end` and possibly narrower (one interval, `start` to `end`, if the
    /// range is no wider than `interval`; none if `end < start`). An interval holds the
    /// stored points from its start up to, not including, its end, but the last includes
    /// `end`. See [`Stats`] for what each statistic covers.
    ///
    /// # Panics
    /// If `interval` is not positive.
    pub fn stats(&self, start: i64, end: i64, interval: i64) -> Vec<Stats> {
        assert!(interval > 0, "interval must be positive");
        if end < start {
            return vec![];
        }
        let w = interval as i128;
        let n = ((end as i128 - start as i128 + w - 1) / w).max(1);
        (0..n)
            .map(|k| {
                let lo = (start as i128 + k * w) as i64;
                let last = k == n - 1;
                let hi = if last { end } else { lo + interval };
                let (a, b) = self.range(lo, if last { hi } else { hi - 1 });
                let good: Vec<usize> = (a..b).filter(|&i| !is_bad(self.quality[i])).collect();
                let v = |&i: &usize| self.points[i].1;
                let count = good.len();
                let mean = (count > 0).then(|| good.iter().map(v).sum::<f64>() / count as f64);
                let std_dev = mean.map(|m| {
                    let squares: f64 = good.iter().map(|i| (v(i) - m).powi(2)).sum();
                    (squares / count as f64).sqrt()
                });
                let min = good.iter().min_by(|x, y| v(x).total_cmp(&v(y)));
                let max = good.iter().max_by(|x, y| v(x).total_cmp(&v(y)));
                let (min, max) = (min.map(|&i| self.points[i]), max.map(|&i| self.points[i]));
                let (integral, duration) = self.time_weighted(lo, hi);
                let width = hi as i128 - lo as i128;
                Stats {
                    start: lo,
                    end: hi,
                    count,
                    event_average: mean,
                    time_average: (duration > 0).then(|| integral / duration as f64),
                    min,
                    max,
                    range: min.zip(max).map(|(a, z)| z.1 - a.1),
                    std_dev,
                    percent_good: (width > 0)
                        .then(|| self.good_time(lo, hi) as f64 * 100.0 / width as f64),
                }
            })
            .collect()
    }

    /// The time from `start` to `end` covered by stored points with Good quality (the
    /// severity bits 0: neither Uncertain nor Bad), an interval between two points taking
    /// the worse of their qualities (with `hold`, the first point's).
    fn good_time(&self, start: i64, end: i64) -> i64 {
        let first = self
            .points
            .partition_point(|p| p.0 <= start)
            .saturating_sub(1);
        let mut time = 0;
        for i in first..self.points.len().saturating_sub(1) {
            let (a, z) = (self.points[i].0, self.points[i + 1].0);
            if a >= end {
                break;
            }
            if self.between(i) >> 30 == 0 {
                time += (z.min(end) - a.max(start)).max(0);
            }
        }
        time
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

/// The statistics of one interval of a range, from [`Series::stats`]. The event-weighted
/// ones (`count`, `event_average`, `min`, `max`, `range`, `std_dev`) are over the stored
/// points in the interval that are not Bad, each counted once whatever time it stands for: for
/// a compressed tag those are the points the codec kept, not every reading. The time-weighted
/// ones (`time_average`, `percent_good`) are over the line read between stored points
/// ([`Series::at`]) from `start` to `end`. A statistic is `None` where it has nothing to cover.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stats {
    /// The interval, `start` to `end`.
    pub start: i64,
    pub end: i64,
    /// Stored points in the interval that are not Bad.
    pub count: usize,
    /// Their mean.
    pub event_average: Option<f64>,
    /// [`Series::time_weighted`]'s average over the interval: Bad and missing stretches
    /// excluded.
    pub time_average: Option<f64>,
    /// The point with the smallest value (the first of several) and with the largest (the
    /// last of several), as [`Series::plot`] picks them.
    pub min: Option<Point>,
    pub max: Option<Point>,
    /// The largest value less the smallest.
    pub range: Option<f64>,
    /// The population standard deviation of their values (dividing by `count`).
    pub std_dev: Option<f64>,
    /// The share of the interval, in percent, covered by stored points and Good (not
    /// Uncertain, not Bad); `None` for an interval of no width.
    pub percent_good: Option<f64>,
}

/// [`Series::plot`] of `tag`'s history from `start` to `end` ([`Series::of`]), the same
/// answer, but each archive block (a seal's, or a run of a compacted file's) that lies wholly
/// inside one plot interval and that no late point comes within one time unit of is answered
/// from its summary rather than read: its first and last points and those holding its min
/// and max are all a plot keeps of it. Blocks whose summaries lack the min's and max's times
/// (written by 0.1) are read.
///
/// # Panics
/// If `intervals` is 0.
pub fn plot(
    archive: &Archive,
    snapshot: &dyn Unsealed,
    tag: &str,
    codec: Codec,
    start: i64,
    end: i64,
    intervals: usize,
) -> Result<Vec<(Point, Quality)>> {
    assert!(intervals > 0, "intervals must be positive");
    let width = end as i128 - start as i128 + 1;
    let part = |t: i64| (t as i128 - start as i128) * intervals as i128 / width;
    let inside = |s: &Summary| {
        s.extremes.is_some()
            && start <= s.first.0.0
            && s.last.0.0 <= end
            && part(s.first.0.0) == part(s.last.0.0)
    };
    let (series, _) = Series::of_with(archive, snapshot, tag, codec, start, end, Some(&inside))?;
    Ok(series.plot(start, end, intervals))
}

/// Many tags on one grid: each of `tags`, read with its codec, at `start`, `start + interval`,
/// ... up to `end`, exactly as [`Series::interpolated`] reads it (interpolated, or held for a
/// step tag; `None` outside the tag's stored points). One column per tag, in the order given.
///
/// # Panics
/// If `interval` is not positive.
pub fn wide(
    archive: &Archive,
    snapshot: &dyn Unsealed,
    tags: &[(&str, Codec)],
    start: i64,
    end: i64,
    interval: i64,
) -> Result<Vec<Vec<Option<Reading>>>> {
    assert!(interval > 0, "interval must be positive");
    tags.iter()
        .map(|&(tag, codec)| {
            let s = Series::of(archive, snapshot, tag, codec, start, end)?;
            Ok(s.interpolated(start, end, interval)
                .into_iter()
                .map(|x| x.1)
                .collect())
        })
        .collect()
}

/// [`Series::time_weighted`] of `tag`'s history from `start` to `end` ([`Series::of`]),
/// with each archive block that lies wholly inside the range and that no late point comes
/// within one time unit of taken from its summary's integral rather than read. The duration
/// is the same; the integral is the same sum taken in another order, so it can differ from
/// [`Series::time_weighted`]'s in the last bits (see docs/design.md, Queries).
pub fn time_weighted(
    archive: &Archive,
    snapshot: &dyn Unsealed,
    tag: &str,
    codec: Codec,
    start: i64,
    end: i64,
) -> Result<(f64, i64)> {
    let inside = |s: &Summary| start <= s.first.0.0 && s.last.0.0 <= end;
    let (series, spans) =
        Series::of_with(archive, snapshot, tag, codec, start, end, Some(&inside))?;
    Ok(series.time_weighted_with(start, end, &spans))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{GOOD, Snapshot};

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
            let s = Series::of(
                &archive,
                &snapshot,
                tag,
                settings(tag).unwrap().codec,
                0,
                2999,
            )
            .unwrap();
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

    /// Every query a range reads, as text so that values compare bit for bit.
    fn answers(s: &Series, start: i64, end: i64) -> String {
        let interval = ((end as i128 - start as i128) / 50).clamp(1, i64::MAX as i128) as i64;
        let width = ((end as i128 - start as i128) / 7).clamp(1, i64::MAX as i128) as i64;
        format!(
            "{:?} {:?} {:?} {:?} {:?}",
            s.recorded(start, end),
            s.plot(start, end, 7),
            s.time_weighted(start, end),
            s.stats(start, end, width),
            (start <= end).then(|| (s.interpolated(start, end, interval), s.at(start), s.at(end))),
        )
    }

    const RANGE_TAGS: [&str; 3] = ["door", "band", "exact"];

    /// The archive and snapshot in `dir`, opened as the server opens them.
    fn open_in(dir: &std::path::Path, format: crate::file::Format) -> (Snapshot, Archive) {
        let a = Archive::open(&dir.join("archive"), format).unwrap();
        let sealed = RANGE_TAGS
            .into_iter()
            .filter_map(|t| Some((t.to_string(), a.summaries(t).last()?.last)));
        (
            Snapshot::open(&dir.join("snapshot"), settings, sealed).unwrap(),
            a,
        )
    }

    fn write_all(s: &mut Snapshot, t: i64, q: Quality) {
        s.write(&RANGE_TAGS.map(|tag| (tag, (t, reading(t)), q)))
            .unwrap();
    }

    /// `n` seals (twelve for the ranges below), each of times k * 1000 to k * 1000 + 699, a
    /// gap after each; a Bad
    /// stretch in block 3. After each seal, late points two blocks back: inside the block,
    /// one Bad, and in the gap after it; and one before all data. Then, unsealed, on-time
    /// points and late points in the snapshot.
    fn fill_with_late(
        dir: &std::path::Path,
        format: crate::file::Format,
        n: i64,
    ) -> (Snapshot, Archive) {
        let _ = std::fs::remove_dir_all(dir);
        let (mut snapshot, mut archive) = open_in(dir, format);
        for k in 0..n {
            for t in k * 1000..k * 1000 + 700 {
                let q = if (3300..3400).contains(&t) { BAD } else { GOOD };
                write_all(&mut snapshot, t, q);
            }
            snapshot.seal(|b| archive.write(b)).unwrap();
            if k >= 2 {
                let base = (k - 2) * 1000;
                for t in [base + 123, base + 124, base + 126, base + 850] {
                    write_all(&mut snapshot, t, GOOD);
                }
                write_all(&mut snapshot, base + 400, BAD);
            }
            if k == 1 {
                write_all(&mut snapshot, -50, GOOD);
            }
        }
        for t in n * 1000..n * 1000 + 300 {
            write_all(&mut snapshot, t, GOOD);
        }
        for t in [(n - 2) * 1000 + 123, (n - 1) * 1000 + 850, n * 1000 + 100] {
            write_all(&mut snapshot, t, UNCERTAIN);
        }
        (snapshot, archive)
    }

    /// Ranges: before all data, around the point before it, after all data, between two
    /// files, around late points and the Bad stretch, empty, then random ones.
    fn ranges() -> Vec<(i64, i64)> {
        let mut ranges = vec![
            (-1000, -100),
            (-100, -10),
            (-49, 0),
            (13_000, 14_000),
            (12_299, 12_299),
            (750, 950),
            (760, 840),
            (851, 999),
            (3290, 3410),
            (5120, 5127),
            (6850, 6850),
            (12_050, 12_150),
            (500, 400),
            (i64::MIN, i64::MAX),
        ];
        let mut x: u64 = 1;
        for _ in 0..100 {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let start = (x >> 33) as i64 % 15_000 - 1500;
            let len = (x >> 13) as i64 % 3000;
            ranges.push((start, start + len % (1 + len % 50 * 60)));
        }
        ranges
    }

    /// The first `n` ranges' answers for every tag.
    fn all_answers(archive: &Archive, snapshot: &Snapshot, n: usize) -> Vec<String> {
        let mut all = Vec::new();
        for tag in RANGE_TAGS {
            let codec = settings(tag).unwrap().codec;
            for (start, end) in ranges().into_iter().take(n) {
                let s = Series::of(archive, snapshot, tag, codec, start, end).unwrap();
                all.push(format!(
                    "{tag} {start}..={end}: {}",
                    answers(&s, start, end)
                ));
            }
        }
        all
    }

    #[test]
    fn range_reads_answer_as_the_whole_history() {
        use crate::file::Format;
        let dir = std::env::temp_dir().join(format!("vajradb-query-range-{}", std::process::id()));
        let tags = RANGE_TAGS;
        let adir = dir.join("archive");
        let (snapshot, archive) = fill_with_late(&dir, Format::Vortex, 12);
        let ranges = ranges();
        for (codec, tag) in [Codec::SwingingDoor, Codec::Deadband, Codec::Lossless]
            .into_iter()
            .zip(tags)
        {
            let whole = Series::of(&archive, &snapshot, tag, codec, i64::MIN, i64::MAX).unwrap();
            for &(start, end) in &ranges {
                let s = Series::of(&archive, &snapshot, tag, codec, start, end).unwrap();
                assert_eq!(
                    answers(&s, start, end),
                    answers(&whole, start, end),
                    "{tag} {start}..={end}"
                );
            }
        }

        // Files outside a range are not opened: remove every data file (data and late) whose
        // points all lie outside blocks 4 to 6, and the range in block 5 still answers.
        let expected: Vec<String> = tags
            .iter()
            .map(|&tag| {
                let codec = settings(tag).unwrap().codec;
                let whole = Series::of(&archive, &snapshot, tag, codec, i64::MIN, i64::MAX);
                answers(&whole.unwrap(), 5100, 5200)
            })
            .collect();
        let mut removed = 0;
        for e in std::fs::read_dir(&adir).unwrap() {
            let path = e.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if name.contains(".summary.") {
                continue; // the archive still knows the file
            }
            let batch = Format::Vortex.read(std::fs::read(&path).unwrap()).unwrap();
            let t = crate::file::column::<arrow_array::Int64Array>(&batch, "t").unwrap();
            if t.values().iter().all(|t| !(4000..7000).contains(t)) {
                std::fs::remove_file(&path).unwrap();
                removed += 1;
            }
        }
        assert!(removed >= 15, "{removed} files removed");
        let archive = Archive::open(&adir, Format::Vortex).unwrap();
        for (tag, expected) in tags.iter().zip(expected) {
            let codec = settings(tag).unwrap().codec;
            let s = Series::of(&archive, &snapshot, tag, codec, 5100, 5200).unwrap();
            assert_eq!(answers(&s, 5100, 5200), expected, "{tag}");
        }
        assert!(Series::of(&archive, &snapshot, "door", Codec::SwingingDoor, 0, 99).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn codec_of(tag: &str) -> Option<Codec> {
        settings(tag).map(|s| s.codec)
    }

    fn file_names(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// The late-point history of [`fill_with_late`], sealed (the snapshot's late points into
    /// a late file of their own), then more on-time points unsealed.
    fn fill_for_compaction(dir: &std::path::Path, format: crate::file::Format, n: i64) {
        let (mut snapshot, mut archive) = fill_with_late(dir, format, n);
        snapshot.seal(|b| archive.write(b)).unwrap();
        for t in n * 1000 + 300..n * 1000 + 400 {
            write_all(&mut snapshot, t, GOOD);
        }
    }

    #[test]
    fn compaction_answers_as_before() {
        for format in crate::file::Format::ALL {
            let dir = std::env::temp_dir().join(format!(
                "vajradb-query-compact-{format:?}-{}",
                std::process::id()
            ));
            fill_for_compaction(&dir, format, 12);
            let (snapshot, mut archive) = open_in(&dir, format);
            let before = all_answers(&archive, &snapshot, usize::MAX);
            assert_eq!(archive.late_files(), 11);
            let adir = dir.join("archive");
            let data = file_names(&adir).len();
            archive.compact(codec_of).unwrap();
            assert_eq!(archive.late_files(), 0);
            let names = file_names(&adir);
            assert!(
                names
                    .iter()
                    .all(|n| !n.contains(".late.") && n != "compaction"),
                "{names:?}"
            );
            assert!(names.len() < data, "{} files from {data}", names.len());
            assert_eq!(
                all_answers(&archive, &snapshot, usize::MAX),
                before,
                "{format:?}"
            );
            // The same after a restart, and compacting again changes nothing.
            let (snapshot, mut archive) = open_in(&dir, format);
            assert_eq!(
                all_answers(&archive, &snapshot, usize::MAX),
                before,
                "{format:?}"
            );
            archive.compact(codec_of).unwrap();
            assert_eq!(file_names(&adir), names);
            // The bound still holds at every on-time reading, and late points are exact.
            for tag in ["door", "band"] {
                let codec = codec_of(tag).unwrap();
                let s = Series::of(&archive, &snapshot, tag, codec, 0, 11_699).unwrap();
                for t in (0..11_700).filter(|t| t % 1000 < 700 && !(3300..3400).contains(t)) {
                    let late = t % 1000 == 400 || [123, 124, 126].contains(&(t % 1000));
                    let (v, _) = s.at(t).unwrap();
                    if t % 1000 == 400 && t < 10_000 {
                        assert_eq!(v, None, "{tag} at {t}: a Bad late point");
                    } else if late && t < 10_000 || t == 10_123 {
                        assert_eq!(v, Some(reading(t)), "{tag} at {t}");
                    } else {
                        let err = (v.unwrap() - reading(t)).abs();
                        assert!(err <= DEV + 1e-9, "{tag} at {t}: off by {err}");
                    }
                }
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn a_crash_mid_compaction_answers_as_before() {
        for format in crate::file::Format::ALL {
            let base = std::env::temp_dir().join(format!(
                "vajradb-query-compact-crash-{format:?}-{}",
                std::process::id()
            ));
            let fixture = base.join("fixture");
            fill_for_compaction(&fixture, format, 5); // fewer seals: it compacts once per step
            let (snapshot, archive) = open_in(&fixture, format);
            let before = all_answers(&archive, &snapshot, 40);
            drop(archive);
            // A copy of the fixture, compacted up to `stop` file operations (all if `None`);
            // returns the number made.
            let dir = base.join("copy");
            let run = |stop: Option<usize>| {
                let _ = std::fs::remove_dir_all(&dir);
                for sub in ["archive", "snapshot"] {
                    std::fs::create_dir_all(dir.join(sub)).unwrap();
                    for name in file_names(&fixture.join(sub)) {
                        std::fs::copy(fixture.join(sub).join(&name), dir.join(sub).join(&name))
                            .unwrap();
                    }
                }
                let mut archive = Archive::open(&dir.join("archive"), format).unwrap();
                let mut n = 0;
                let result = archive.compact_with(&codec_of, false, &mut || {
                    n += 1;
                    if Some(n) == stop {
                        return Err("crash".into());
                    }
                    Ok(())
                });
                assert_eq!(result.is_ok(), stop.is_none());
                n
            };
            let steps = run(None);
            assert!(steps > 10, "{steps} steps");
            for stop in 1..=steps {
                run(Some(stop));
                // Reopened, the archive finishes or undoes the compaction, and answers as before.
                let mut archive = Archive::open(&dir.join("archive"), format).unwrap();
                let names = file_names(&dir.join("archive"));
                assert!(!names.contains(&"compaction".to_string()));
                assert!(
                    archive.late_files() == 4 || archive.late_files() == 0,
                    "stopped after {stop}: {} late files",
                    archive.late_files()
                );
                assert_eq!(
                    all_answers(&archive, &snapshot, 40),
                    before,
                    "{format:?} stopped after {stop}"
                );
                archive.compact(codec_of).unwrap();
                assert_eq!(archive.late_files(), 0);
                assert_eq!(
                    all_answers(&archive, &snapshot, 40),
                    before,
                    "{format:?} {stop}"
                );
            }
            std::fs::remove_dir_all(&base).unwrap();
        }
    }

    /// Merging data files, stopped after each file operation as a crash would stop it:
    /// reopened, every query answers as before, bit for bit (late points and all), plot and
    /// time-weighted from summaries too; then compacted, the same.
    #[test]
    fn merging_answers_as_before_through_a_crash() {
        for format in crate::file::Format::ALL {
            let base = std::env::temp_dir().join(format!(
                "vajradb-query-merge-{format:?}-{}",
                std::process::id()
            ));
            let fixture = base.join("fixture");
            fill_for_compaction(&fixture, format, 6);
            let (snapshot, archive) = open_in(&fixture, format);
            let before = all_answers(&archive, &snapshot, usize::MAX);
            let before_15 = all_answers(&archive, &snapshot, 15);
            let rows = |a: &Archive| RANGE_TAGS.map(|t| a.summaries(t).len());
            assert_eq!(rows(&archive), [7; 3]);
            drop(archive);
            let dir = base.join("copy");
            // Merged up to `stop` file operations (all if `None`), up to 1,500 points a
            // block (two of `exact`'s); returns the number made.
            let run = |stop: Option<usize>| {
                let _ = std::fs::remove_dir_all(&dir);
                for sub in ["archive", "snapshot"] {
                    std::fs::create_dir_all(dir.join(sub)).unwrap();
                    for name in file_names(&fixture.join(sub)) {
                        std::fs::copy(fixture.join(sub).join(&name), dir.join(sub).join(&name))
                            .unwrap();
                    }
                }
                let mut archive = Archive::open(&dir.join("archive"), format).unwrap();
                let mut n = 0;
                let result = archive.merge_with(2, 1500, &mut || {
                    n += 1;
                    if Some(n) == stop {
                        return Err("crash".into());
                    }
                    Ok(())
                });
                assert_eq!(result.is_ok(), stop.is_none());
                n
            };
            let steps = run(None);
            let (snapshot, mut archive) = open_in(&dir, format);
            let merged = rows(&archive);
            assert!(merged[0] < 4 && merged[2] == 4, "{merged:?}");
            assert_eq!(all_answers(&archive, &snapshot, usize::MAX), before);
            summaries_answer_as_points(&archive, &snapshot);
            archive.compact(codec_of).unwrap();
            assert_eq!(all_answers(&archive, &snapshot, usize::MAX), before);
            summaries_answer_as_points(&archive, &snapshot);
            for stop in 1..steps {
                run(Some(stop));
                let archive = Archive::open(&dir.join("archive"), format).unwrap();
                let names = file_names(&dir.join("archive"));
                assert!(!names.contains(&"compaction".to_string()));
                let now = rows(&archive);
                assert!(
                    now == [7; 3] || now == merged,
                    "stopped after {stop}: {now:?}"
                );
                assert_eq!(
                    all_answers(&archive, &snapshot, 15),
                    before_15,
                    "{format:?} stopped after {stop}"
                );
            }
            std::fs::remove_dir_all(&base).unwrap();
        }
    }

    /// Reads with many late files, before and after compaction (`cargo test --release
    /// compaction_speeds_up_reads -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn compaction_speeds_up_reads() {
        use crate::file::Format;
        let dir = std::env::temp_dir().join(format!("vajradb-query-speed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (mut snapshot, mut archive) = open_in(&dir, Format::Vortex);
        // 200 seals of 3,600 points; after each, three late points somewhere in the history
        // before it, so most late files span most of it.
        let mut x: u64 = 7;
        for k in 0..200i64 {
            for t in k * 3600..(k + 1) * 3600 {
                write_all(&mut snapshot, t, GOOD);
            }
            snapshot.seal(|b| archive.write(b)).unwrap();
            for _ in 0..3 {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                write_all(&mut snapshot, (x >> 33) as i64 % ((k + 1) * 3600), GOOD);
            }
            snapshot.seal(|b| archive.write(b)).unwrap();
        }
        let time = |archive: &Archive| {
            let started = std::time::Instant::now();
            for i in 0..100 {
                let start = i * 7_000;
                let s = Series::of(
                    archive,
                    &snapshot,
                    "door",
                    Codec::SwingingDoor,
                    start,
                    start + 3600,
                );
                s.unwrap();
            }
            started.elapsed() / 100
        };
        let late = archive.late_files();
        let before = time(&archive);
        let started = std::time::Instant::now();
        archive.compact(codec_of).unwrap();
        let took = started.elapsed();
        let after = time(&archive);
        eprintln!(
            "one-hour read with {late} late files: {before:?}; after compaction ({took:?}): {after:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Checks `plot` and `time_weighted` against the decoding path's answers over many
    /// ranges and interval counts; returns how many blocks they took from summaries.
    fn summaries_answer_as_points(archive: &Archive, snapshot: &Snapshot) -> usize {
        let mut summarized = 0;
        let mut ranges = ranges();
        ranges.extend([(0, 11_999), (-5000, 20_000), (1000, 8999), (2000, 2699)]);
        for tag in RANGE_TAGS {
            let codec = settings(tag).unwrap().codec;
            for (k, &(start, end)) in ranges.iter().enumerate() {
                let s = Series::of(archive, snapshot, tag, codec, start, end).unwrap();
                let at = format!("{tag} {start}..={end}");
                for intervals in [1, 12, 1 + k * 37 % 997] {
                    assert_eq!(
                        format!(
                            "{:?}",
                            plot(archive, snapshot, tag, codec, start, end, intervals)
                        ),
                        format!("{:?}", Ok::<_, ()>(s.plot(start, end, intervals))),
                        "{at} in {intervals}"
                    );
                }
                let (integral, duration) =
                    time_weighted(archive, snapshot, tag, codec, start, end).unwrap();
                let (expected, expected_duration) = s.time_weighted(start, end);
                assert_eq!(duration, expected_duration, "{at}");
                assert!(
                    (integral - expected).abs() <= TOLERANCE * expected.abs().max(1.0),
                    "{at}: {integral} vs {expected}"
                );
                let inside = |b: &Summary| start <= b.first.0.0 && b.last.0.0 <= end;
                let (_, spans) =
                    Series::of_with(archive, snapshot, tag, codec, start, end, Some(&inside))
                        .unwrap();
                summarized += spans.len();
            }
        }
        summarized
    }

    #[test]
    fn late_files_are_read_once() {
        use std::sync::atomic::Ordering::Relaxed;
        let dir = std::env::temp_dir().join(format!("vajradb-query-once-{}", std::process::id()));
        let (snapshot, archive) = fill_with_late(&dir, crate::file::Format::Vortex, 12);
        let reads = |f: &dyn Fn()| {
            let before = archive.late_reads.load(Relaxed);
            f();
            archive.late_reads.load(Relaxed) - before
        };
        for tag in RANGE_TAGS {
            let codec = settings(tag).unwrap().codec;
            for (start, end) in [(0, 11_999), (750, 950), (2000, 8999), (-100, 20_000)] {
                let at = format!("{tag} {start}..={end}");
                let plot = || drop(plot(&archive, &snapshot, tag, codec, start, end, 3).unwrap());
                let tw = || drop(time_weighted(&archive, &snapshot, tag, codec, start, end));
                let of = || drop(Series::of(&archive, &snapshot, tag, codec, start, end));
                assert_eq!(reads(&plot), 1, "{at}");
                assert_eq!(reads(&tw), 1, "{at}");
                assert_eq!(reads(&of), 1, "{at}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// How far a time-weighted integral from summaries may be from the decoding path's,
    /// relative to it: the same terms summed in another order.
    const TOLERANCE: f64 = 1e-12;

    #[test]
    fn summaries_answer_plot_and_time_weighted_as_points() {
        for format in crate::file::Format::ALL {
            let dir = std::env::temp_dir().join(format!(
                "vajradb-query-summaries-{format:?}-{}",
                std::process::id()
            ));
            fill_for_compaction(&dir, format, 12);
            let (snapshot, mut archive) = open_in(&dir, format);
            // Late points near most blocks: only the newest are taken from summaries.
            let before = summaries_answer_as_points(&archive, &snapshot);
            assert!(before > 0, "{format:?}");
            // Compacted, runs and all: no late points left, so every block inside counts.
            archive.compact(codec_of).unwrap();
            let after = summaries_answer_as_points(&archive, &snapshot);
            assert!(after > before * 3, "{format:?}: {before} then {after}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// Plot and time-weighted over a long range, reading every point and from summaries
    /// (`cargo test --release summaries_speed_up_long_ranges -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn summaries_speed_up_long_ranges() {
        use crate::file::Format;
        let dir = std::env::temp_dir().join(format!("vajradb-query-long-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (mut snapshot, mut archive) = open_in(&dir, Format::Vortex);
        // 200 seals of 3,600 points: 200 hours at one point a second.
        for k in 0..200i64 {
            for t in k * 3600..(k + 1) * 3600 {
                write_all(&mut snapshot, t, GOOD);
            }
            snapshot.seal(|b| archive.write(b)).unwrap();
        }
        let end = 200 * 3600 - 1;
        let codec = Codec::SwingingDoor;
        let time = |f: &dyn Fn() -> String| {
            let started = std::time::Instant::now();
            let answer = f();
            for _ in 0..4 {
                f();
            }
            (started.elapsed() / 5, answer)
        };
        let s = || Series::of(&archive, &snapshot, "door", codec, 0, end).unwrap();
        let (points, a) = time(&|| format!("{:?}", s().plot(0, end, 100)));
        let (summaries, b) = time(&|| {
            format!(
                "{:?}",
                plot(&archive, &snapshot, "door", codec, 0, end, 100)
            )
        });
        assert_eq!(format!("Ok({a})"), b);
        eprintln!("plot of 200 hours in 100 intervals: points {points:?}, summaries {summaries:?}");
        let (points, _) = time(&|| format!("{:?}", s().time_weighted(0, end)));
        let (summaries, _) = time(&|| {
            format!(
                "{:?}",
                time_weighted(&archive, &snapshot, "door", codec, 0, end)
            )
        });
        eprintln!("time-weighted over 200 hours: points {points:?}, summaries {summaries:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Plot over intervals narrower than a seal, so that every block spans several: a day of
    /// one-second readings sealed hourly, in 1,000 and 5,000 intervals, against what a
    /// summary-only plot costs (24 intervals, a block each) (`cargo test --release
    /// narrow_plot_intervals -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn narrow_plot_intervals() {
        for format in crate::file::Format::ALL {
            let dir =
                std::env::temp_dir().join(format!("vajradb-query-narrow-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let (mut snapshot, mut archive) = open_in(&dir, format);
            for k in 0..24i64 {
                for t in k * 3600..(k + 1) * 3600 {
                    write_all(&mut snapshot, t, GOOD);
                }
                snapshot.seal(|b| archive.write(b)).unwrap();
            }
            let end = 24 * 3600 - 1;
            let time = |f: &dyn Fn() -> usize| {
                let started = std::time::Instant::now();
                let mut n = 0;
                for _ in 0..10 {
                    n = f();
                }
                (started.elapsed() / 10, n)
            };
            for tag in RANGE_TAGS {
                let codec = settings(tag).unwrap().codec;
                let series = || Series::of(&archive, &snapshot, tag, codec, 0, end).unwrap();
                let (read, points) = time(&|| series().points.len());
                let s = series();
                let (floor, _) = time(&|| {
                    plot(&archive, &snapshot, tag, codec, 0, end, 24)
                        .unwrap()
                        .len()
                });
                eprintln!(
                    "{format:?} {tag}: {points} points, read in {read:?}; 24 intervals from summaries {floor:?}"
                );
                for intervals in [1000, 5000] {
                    let (from_points, kept) = time(&|| s.plot(0, end, intervals).len());
                    let (whole, _) = time(&|| {
                        plot(&archive, &snapshot, tag, codec, 0, end, intervals)
                            .unwrap()
                            .len()
                    });
                    eprintln!(
                        "  {intervals} intervals: {kept} points kept, plot {whole:?}, of which {from_points:?} picking from the points read"
                    );
                }
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn stats_per_interval() {
        let s = series(false);
        let all = s.stats(0, 40, 100);
        assert_eq!(all.len(), 1);
        let a = all[0];
        assert_eq!((a.start, a.end, a.count), (0, 40, 4)); // the Bad point left out
        assert_eq!(a.event_average, Some(5.0));
        assert_eq!(a.time_average, Some(5.0)); // as time_weighted: 100 over 20
        assert_eq!(
            (a.min, a.max, a.range),
            (Some((0, 0.0)), Some((10, 10.0)), Some(10.0))
        );
        assert_eq!(a.std_dev, Some(12.5f64.sqrt()));
        // Good from 30 to 40 only: 0..10 is Uncertain (the worse of its ends), 10..30 Bad.
        assert_eq!(a.percent_good, Some(25.0));
        // Intervals [0, 15), [15, 30), [30, 40]: the last includes `end`, and is narrower.
        let parts = s.stats(0, 40, 15);
        let ends: Vec<_> = parts.iter().map(|p| (p.start, p.end, p.count)).collect();
        assert_eq!(ends, [(0, 15, 2), (15, 30, 0), (30, 40, 2)]);
        assert_eq!(parts[0].time_average, Some(5.0)); // 0..10 then Bad
        assert_eq!(parts[1].time_average, None);
        assert_eq!(parts[1].event_average, None);
        assert_eq!(parts[1].percent_good, Some(0.0));
        assert_eq!(parts[2].std_dev, Some(0.0));
        assert_eq!(parts[2].percent_good, Some(100.0));
        // A range of no width, one beyond the points, and none at all.
        let empty = s.stats(10, 10, 5)[0];
        assert_eq!(
            (empty.count, empty.percent_good, empty.time_average),
            (1, None, None)
        );
        let beyond = s.stats(50, 60, 5);
        assert_eq!(beyond.len(), 2);
        assert_eq!(beyond[0].percent_good, Some(0.0));
        assert_eq!(s.stats(10, 9, 5), []);
        // Held: 0..10 at 0 is Good, 10..20 at 10 Uncertain, 20..30 Bad, 30..40 at 5 Good.
        let h = series(true).stats(0, 40, 40)[0];
        assert_eq!(h.time_average, Some(5.0));
        assert_eq!(h.percent_good, Some(50.0));
    }

    /// [`Series::stats`] against a scan of the whole history one time unit at a time, with late
    /// points, Bad stretches and unsealed points, over intervals whose edges fall on stored
    /// points, between blocks and inside them.
    #[test]
    fn stats_answer_as_a_scan() {
        let dir = std::env::temp_dir().join(format!("vajradb-query-stats-{}", std::process::id()));
        let (snapshot, archive) = fill_with_late(&dir, crate::file::Format::Vortex, 12);
        for tag in RANGE_TAGS {
            let codec = settings(tag).unwrap().codec;
            let whole = Series::of(&archive, &snapshot, tag, codec, i64::MIN, i64::MAX).unwrap();
            for (start, end, interval) in [
                (-100, 12_400, 1000),
                (0, 12_299, 333),
                (3290, 3410, 7),
                (750, 950, 50),
                (1123, 1126, 1),
                (12_000, 12_400, 100),
                (5000, 5000, 10),
            ] {
                let s = Series::of(&archive, &snapshot, tag, codec, start, end).unwrap();
                let stats = s.stats(start, end, interval);
                let at = format!("{tag} {start}..={end} by {interval}");
                assert_eq!(stats.last().unwrap().end, end, "{at}");
                for x in stats {
                    let at = format!("{at}: {}..{}", x.start, x.end);
                    let last = x.end == end;
                    // Event-weighted: the recorded points not Bad.
                    let points: Vec<f64> = whole
                        .recorded(x.start, if last { x.end } else { x.end - 1 })
                        .into_iter()
                        .filter(|p| !is_bad(p.1))
                        .map(|p| p.0.1)
                        .collect();
                    let n = points.len();
                    assert_eq!(x.count, n, "{at}");
                    let mean = points.iter().sum::<f64>() / n as f64;
                    let var = points.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n as f64;
                    let lo = points.iter().copied().reduce(f64::min);
                    let hi = points.iter().copied().reduce(f64::max);
                    assert_eq!(x.event_average, (n > 0).then_some(mean), "{at}");
                    assert_eq!(x.std_dev, (n > 0).then(|| var.sqrt()), "{at}");
                    assert_eq!(x.min.map(|p| p.1), lo, "{at}");
                    assert_eq!(x.max.map(|p| p.1), hi, "{at}");
                    assert_eq!(x.range, lo.zip(hi).map(|(a, z)| z - a), "{at}");
                    for p in x.min.into_iter().chain(x.max) {
                        assert_eq!(
                            whole.at(p.0),
                            Some((
                                Some(p.1),
                                whole.quality[whole.points.partition_point(|q| q.0 < p.0)]
                            )),
                            "{at}"
                        );
                    }
                    // Time-weighted: one time unit at a time (stored times are whole units,
                    // so the line is straight, or held, over each).
                    let (mut integral, mut covered, mut good) = (0.0, 0, 0);
                    for t in x.start..x.end {
                        let i = whole.points.partition_point(|p| p.0 <= t);
                        if i == 0 || i == whole.points.len() {
                            continue;
                        }
                        let q = whole.between(i - 1);
                        if q >> 30 == 0 {
                            good += 1;
                        }
                        if !is_bad(q) {
                            let pair = &whole.points[i - 1..=i];
                            integral += if whole.hold {
                                pair[0].1
                            } else {
                                (codec::interpolate(pair, t) + codec::interpolate(pair, t + 1))
                                    / 2.0
                            };
                            covered += 1;
                        }
                    }
                    match x.time_average {
                        None => assert_eq!(covered, 0, "{at}"),
                        Some(avg) => {
                            let want = integral / covered as f64;
                            assert!(
                                (avg - want).abs() <= 1e-9 * want.abs().max(1.0),
                                "{at}: {avg} vs {want}"
                            );
                        }
                    }
                    let width = x.end - x.start;
                    assert_eq!(
                        x.percent_good,
                        (width > 0).then(|| good as f64 * 100.0 / width as f64),
                        "{at}"
                    );
                }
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
