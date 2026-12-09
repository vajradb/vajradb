//! The archive subsystem: sealed blocks stored in immutable Vortex files, with a summary per
//! tag per file.
//!
//! Each [`Archive::write`] (one seal) makes one data file holding every tag's block, rows
//! grouped by tag and ordered by time, in the archive's [`Format`] (Vortex by default):
//!
//! | column | type | |
//! |---|---|---|
//! | `tag` | Utf8 | |
//! | `t` | Int64 | timestamp |
//! | `v` | Int64 | the value as a whole number, decoded with the tag's summary |
//! | `q` | UInt32 | quality, an OPC UA status code |
//!
//! `v` is `round(v / step)` for a bounded block; for an exact one, `round(v * 10^decimals)`
//! with the fewest decimals that give every value back bit for bit, or the value's raw bits
//! (`decimals` = -1) when there are none. A summary file beside it holds, per tag, how to
//! decode `v`, the tag's rows, and the figures aggregates need without reading the points:
//! count, first and last point, min and max, and the time-weighted integral with the time it
//! covers. Bad stretches count in neither min, max nor the integral.
//!
//! Files are named by a hash of their contents and written to a temporary name, synced and
//! renamed, the summary last: a file counts only once its summary exists, and writing the
//! same blocks again (as the snapshot does after a crash mid-seal) finds them already there.
//!
//! A block that carries its lossless form ([`Block::raw`], for tags that are not lossless) is
//! stored in whichever form is smaller: each form is encoded alone in the archive's format
//! and the smaller kept, the lossless one on a tie. A block stored losslessly has `step` 0 in
//! its summary and decodes like a lossless tag's; readers read it as the tag's codec says
//! (interpolated, or held for step tags), and get every reading back exactly. The file name
//! hashes the bounded form, so a block re-delivered after a crash is found whichever was kept.
//!
//! Late blocks ([`Block::late`]) go to a file of their own per seal, named by a sequence
//! number rather than a hash, `<seq>.late.<ext>` with its summary, so their order is known:
//! of two late points at one time the later written wins. A late file written twice after a
//! crash mid-seal holds the same points twice, which reads the same.
//!
//! Each file's extension names its format, and files are read by it, so one archive can hold
//! several formats: changing the format for new seals leaves old files readable.
//!
//! [`Archive::compact`] folds the late files into the data files, rewriting those whose
//! blocks change under new names, behind a journal that [`Archive::open`] uses to finish or
//! undo a compaction a crash stopped (see docs/design.md, Storage).
//!
//! [`Archive::delete`] hides a tag's blocks without rewriting a file: it lists the files
//! holding them in the deletion record, `deleted` (one line per deletion: the tag, then the
//! files, separated by tabs), rewritten atomically. On open, the blocks the record names are
//! moved under a name no tag can have ([`hidden`]), and a compaction that rewrites a file
//! holding them writes them under that name, so they stay hidden after the record's file
//! names are gone. [`Archive::purge`] is a compaction that also rewrites every file holding
//! hidden blocks, without them, and removes the record, all behind the same journal.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::{
    Array, BooleanArray, Float64Array, Int64Array, RecordBatch, StringArray, StringViewArray,
    UInt32Array,
};
use twox_hash::XxHash64;

use crate::catalog::Codec;
use crate::codec::Point;
use crate::file::{Format, Result, column, decimals};
use crate::query::Series;
use crate::snapshot::{Block, Quality, is_bad};

/// The compaction journal's file name in the archive directory.
const JOURNAL: &str = "compaction";

/// The deletion record's file name in the archive directory.
const DELETED: &str = "deleted";

/// A tag's run of points on its grid shorter than this, inside a compacted block that also
/// holds points off the grid, is stored exactly with them rather than as a run of its own.
// ponytail: a fixed guess at where a summary row costs more than storing the points
// exactly; measure if compacted archives grow.
const MIN_RUN: usize = 64;

/// One tag's block in one data file: how to decode it, and figures for aggregates.
#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    pub tag: String,
    /// Grid step (bounded tags), or 0 for a block stored exactly (a lossless tag's, or one a
    /// bounded tag stored in its lossless form because that was smaller), decoded with
    /// `decimals`.
    pub step: f64,
    /// For step 0: decimals of the whole numbers, or -1 for raw bits.
    pub decimals: i64,
    /// Read by holding each value (step tags) rather than by linear interpolation.
    pub hold: bool,
    /// The tag's rows in the data file.
    pub offset: usize,
    pub count: usize,
    pub first: (Point, Quality),
    pub last: (Point, Quality),
    /// Over points that are not Bad, ordered by [`f64::total_cmp`]; NaN if there are none.
    pub min: f64,
    pub max: f64,
    /// Where a plot finds `min` and `max`: the time and quality of the first point holding
    /// `min` and of the last holding `max`, as [`Series::plot`] picks them; the inner `None`
    /// if every point is Bad. The outer `None` in summaries written by 0.1, which lack them.
    pub extremes: Option<Option<[(i64, Quality); 2]>>,
    /// The time-weighted integral of the stored signal, read as `hold` says, over the
    /// intervals that are not Bad, and the time those intervals cover. An interval between
    /// two points takes the worse of their qualities (with `hold`, the first point's).
    pub integral: f64,
    pub duration: i64,
}

/// Sealed files in a directory and the summaries of their blocks.
pub struct Archive {
    dir: PathBuf,
    /// The format new files are written in.
    format: Format,
    /// Per tag: (data file name, summary), in time order.
    index: HashMap<String, Vec<(String, Summary)>>,
    /// Per tag: (late file name, summary), in the order written.
    late: HashMap<String, Vec<(String, Summary)>>,
    /// The sequence number of the next late file.
    next_late: u64,
    /// Calls to [`Archive::read_late`], for tests.
    #[cfg(test)]
    pub(crate) late_reads: std::sync::atomic::AtomicUsize,
}

impl Archive {
    /// Opens the archive in `dir`, creating it if needed, writing new files in `format`.
    /// Files of every format are read. Data files whose summary was never written, and
    /// temporary files, are left from a crash mid-write and are removed. Only names the
    /// archive writes are read or removed ([`kind`], the journal, the deletion record, and
    /// their temporary files); any other file or folder is left alone.
    pub fn open(dir: &Path, format: Format) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let mut archive = Archive {
            dir: dir.to_path_buf(),
            format,
            index: HashMap::new(),
            late: HashMap::new(),
            next_late: 0,
            #[cfg(test)]
            late_reads: Default::default(),
        };
        archive.finish_compaction()?;
        let mut names: Vec<String> = fs::read_dir(dir)?
            .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<_>>()?;
        names.sort(); // late files, with fixed-width numbers, in the order written
        for name in &names {
            let written = name.strip_suffix(".tmp").unwrap_or(name);
            if kind(written).is_none() && written != JOURNAL && written != DELETED {
                continue; // not the archive's
            }
            if written != name {
                fs::remove_file(dir.join(name))?;
                continue;
            }
            let Some((f, stem)) = Format::of(name) else {
                continue;
            };
            let ext = f.extension();
            if let Some(stem) = stem.strip_suffix(".summary") {
                let summaries = read_summaries(f.read(fs::read(dir.join(name))?)?)?;
                if let Some(seq) = stem.strip_suffix(".late") {
                    let seq = u64::from_str_radix(seq, 16).map_err(|_| "bad late file name")?;
                    archive.next_late = archive.next_late.max(seq + 1);
                }
                archive.add(&format!("{stem}.{ext}"), summaries);
            } else if !names.contains(&format!("{stem}.summary.{ext}")) {
                fs::remove_file(dir.join(name))?;
            }
        }
        for (n, line) in archive.record()?.lines().enumerate() {
            let mut fields = line.split('\t').map(str::to_string);
            let tag = fields.next().ok_or("bad deletion record")?;
            let files: Vec<String> = fields.collect();
            for f in &files {
                // A late file's number is never used again, so no new block is hidden.
                if let Some(seq) = f.split_once(".late.").map(|(seq, _)| seq) {
                    let seq = u64::from_str_radix(seq, 16).map_err(|_| "bad late file name")?;
                    archive.next_late = archive.next_late.max(seq + 1);
                }
            }
            archive.hide(n, &tag, &files);
        }
        Ok(archive)
    }

    /// The deletion record's text; empty if there is none.
    // ponytail: read from disk at each seal rather than kept, a small file; keep it in memory
    // if deletions grow into the thousands.
    fn record(&self) -> Result<String> {
        match fs::read_to_string(self.dir.join(DELETED)) {
            Ok(text) => Ok(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(e.into()),
        }
    }

    /// Deletes `tag`'s history: hides every block of it the archive holds now, late ones too,
    /// from every read, and returns once the deletion record is on disk. No file is
    /// rewritten. Blocks of the tag written later are read as usual, so a tag deleted then
    /// written again holds only what was written after. Seal first, so the tag's unsealed
    /// points are among the blocks hidden.
    pub fn delete(&mut self, tag: &str) -> Result<()> {
        let mut files: Vec<String> = [&self.index, &self.late]
            .into_iter()
            .filter_map(|m| m.get(tag))
            .flatten()
            .map(|(f, _)| f.clone())
            .collect();
        files.sort();
        files.dedup();
        let mut record = self.record()?;
        let n = record.lines().count();
        record += tag;
        for f in &files {
            record += "\t";
            record += f;
        }
        record += "\n";
        self.put(DELETED, record.as_bytes())?;
        self.sync_dir()?;
        self.hide(n, tag, &files);
        Ok(())
    }

    /// Moves `tag`'s blocks in `files` under [`hidden`]`(n, tag)`, deletion `n`'s name.
    fn hide(&mut self, n: usize, tag: &str, files: &[String]) {
        let key = hidden(n, tag);
        for (map, by_time) in [(&mut self.index, true), (&mut self.late, false)] {
            let Some(blocks) = map.get_mut(tag) else {
                continue;
            };
            let (gone, kept): (Vec<_>, Vec<_>) =
                blocks.drain(..).partition(|(f, _)| files.contains(f));
            *blocks = kept;
            if blocks.is_empty() {
                map.remove(tag);
            }
            let to = map.entry(key.clone()).or_default();
            to.extend(gone.into_iter().map(|(f, s)| {
                (
                    f,
                    Summary {
                        tag: key.clone(),
                        ..s
                    },
                )
            }));
            if by_time {
                to.sort_by_key(|(_, s)| s.first.0.0);
            }
        }
    }

    /// Stores the blocks of one seal as a data file and its summary, and the late blocks as
    /// a late file and its summary, and returns once all are on disk. Writing blocks the
    /// archive already has does nothing, except that late blocks are stored again.
    pub fn write(&mut self, blocks: Vec<Block>) -> Result<()> {
        let (late, blocks): (Vec<Block>, Vec<Block>) = blocks.into_iter().partition(|b| b.late);
        if !late.is_empty() {
            let name = format!("{:016x}.late", self.next_late);
            self.store(&name, &late)?;
            self.next_late += 1;
        }
        if blocks.is_empty() {
            return Ok(());
        }
        // A name the deletion record holds is taken by hidden blocks: the next seed's, then.
        let record = self.record()?;
        let taken: HashSet<&str> = (record.lines().flat_map(|l| l.split('\t').skip(1)))
            .filter_map(|f| Some(Format::of(f)?.1))
            .collect();
        let mut seed = 0;
        let name = loop {
            let name = format!("{:016x}", hash(&blocks, seed));
            if !taken.contains(&name[..]) {
                break name;
            }
            seed += 1;
        };
        let stored = |f: Format| format!("{name}.summary.{}", f.extension());
        if Format::ALL
            .iter()
            .any(|&f| self.dir.join(stored(f)).exists())
        {
            return Ok(()); // already stored, in whatever format was current then
        }
        let blocks = blocks
            .into_iter()
            .map(|b| self.smaller(b))
            .collect::<Result<Vec<_>>>()?;
        self.store(&name, &blocks)
    }

    /// `b` in the form that encodes smaller in the archive's format, measured alone: as it
    /// is, or its lossless form ([`Block::raw`]) when that is no larger.
    // ponytail: two extra encodes per block per seal; estimate from point counts first if
    // sealing many tags gets slow.
    fn smaller(&self, mut b: Block) -> Result<Block> {
        let Some((points, quality)) = b.raw.take() else {
            return Ok(b);
        };
        let lossless = Block {
            step: 0.0,
            points,
            quality,
            ..b.clone()
        };
        let size = |b: &Block| -> Result<usize> {
            Ok(self.format.write(&encode(std::slice::from_ref(b)).0)?.len())
        };
        Ok(if size(&lossless)? <= size(&b)? {
            lossless
        } else {
            b
        })
    }

    /// Writes `blocks` as data file `name` and its summary, and indexes them.
    fn store(&mut self, name: &str, blocks: &[Block]) -> Result<()> {
        let (f, ext) = (self.format, self.format.extension());
        let data_name = format!("{name}.{ext}");
        let (data, summaries) = encode(blocks);
        self.put(&data_name, &f.write(&data)?)?;
        self.put(
            &format!("{name}.summary.{ext}"),
            &f.write(&summary_batch(&summaries))?,
        )?;
        self.sync_dir()?;
        self.add(&data_name, summaries);
        Ok(())
    }

    /// Makes the renames and removals in the directory durable. Windows can't open a
    /// directory as a file; NTFS journals renames itself.
    fn sync_dir(&self) -> Result<()> {
        #[cfg(unix)]
        File::open(&self.dir)?.sync_all()?;
        Ok(())
    }

    /// The summaries of `tag`'s blocks, in time order.
    pub fn summaries(&self, tag: &str) -> Vec<&Summary> {
        self.index
            .get(tag)
            .map_or_else(Vec::new, |f| f.iter().map(|(_, s)| s).collect())
    }

    /// Every stored point of `tag` that was not late, in time order, and the quality of each.
    pub fn read(&self, tag: &str) -> Result<(Vec<Point>, Vec<Quality>)> {
        self.read_files(self.index.get(tag).map_or(&[][..], |f| &f[..]))
    }

    /// `tag`'s stored points that were not late, in time order, and the quality of each, from
    /// the data files whose blocks overlap `start..=end` and the nearest file either side: so
    /// every point from `start` to `end`, the last point before `start` and the first after
    /// `end` (where there are such points), and possibly more around them. Other files are
    /// not opened.
    pub fn read_around(
        &self,
        tag: &str,
        start: i64,
        end: i64,
    ) -> Result<(Vec<Point>, Vec<Quality>)> {
        let (points, quality, _) = self.read_around_with(tag, start, end, &|_| false)?;
        Ok((points, quality))
    }

    /// [`Archive::read_around`], but each block that `summarized` accepts is not read: it
    /// stands as its first and last points and the points holding its min and max (those
    /// its summary knows, [`Summary::extremes`]), and its summary is returned, in time order.
    pub fn read_around_with(
        &self,
        tag: &str,
        start: i64,
        end: i64,
        summarized: &dyn Fn(&Summary) -> bool,
    ) -> Result<(Vec<Point>, Vec<Quality>, Vec<Summary>)> {
        let files = self.index.get(tag).map_or(&[][..], |f| &f[..]);
        // A tag's blocks follow one another in time: seals are in order, late points apart.
        let a = files
            .partition_point(|(_, s)| s.last.0.0 < start)
            .saturating_sub(1);
        let b = (files.partition_point(|(_, s)| s.first.0.0 <= end) + 1).min(files.len());
        let (mut points, mut quality, mut spans) = (Vec::new(), Vec::new(), Vec::new());
        let mut read = Vec::new(); // consecutive blocks to read, read together
        for block in files.get(a..b).unwrap_or_default() {
            let s = &block.1;
            if !summarized(s) {
                read.push(block.clone());
                continue;
            }
            let (p, q) = self.read_files(&std::mem::take(&mut read))?;
            points.extend(p);
            quality.extend(q);
            let mut stand = vec![s.first, s.last];
            if let Some(Some([(tn, qn), (tx, qx)])) = s.extremes {
                stand.extend([((tn, s.min), qn), ((tx, s.max), qx)]);
            }
            stand.sort_by_key(|(p, _)| p.0);
            stand.dedup_by_key(|(p, _)| p.0);
            points.extend(stand.iter().map(|(p, _)| *p));
            quality.extend(stand.iter().map(|(_, q)| *q));
            spans.push(s.clone());
        }
        let (p, q) = self.read_files(&read)?;
        points.extend(p);
        quality.extend(q);
        Ok((points, quality, spans))
    }

    /// `tag`'s late blocks that hold a point from `start` to `end`, in the order written, each
    /// in time order (with any of its points outside the range), and the quality of each
    /// point. Other late files are not opened.
    pub fn read_late(&self, tag: &str, start: i64, end: i64) -> Result<(Vec<Point>, Vec<Quality>)> {
        #[cfg(test)]
        self.late_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let files: Vec<_> = self
            .late
            .get(tag)
            .into_iter()
            .flatten()
            .filter(|(_, s)| s.first.0.0 <= end && s.last.0.0 >= start)
            .cloned()
            .collect();
        self.read_files(&files)
    }

    /// A time by which `tag` has stored at least `n` points that were not late from `start`
    /// on, counting only the blocks that begin at or after `start`: the last point of the
    /// block that reaches `n`. `None` if those blocks hold fewer. A query from `start` to that
    /// time holds at least `n` points (a late point replaces the stored one at its time or adds
    /// to them), so a reader that needs only the first `n` can stop there.
    pub fn end_for(&self, tag: &str, start: i64, n: usize) -> Option<i64> {
        let files = self.index.get(tag)?;
        let from = files.partition_point(|(_, s)| s.first.0.0 < start);
        let mut count = 0;
        for (_, s) in &files[from..] {
            count += s.count;
            if count >= n {
                return Some(s.last.0.0);
            }
        }
        None
    }

    /// How many late files the archive holds.
    pub fn late_files(&self) -> usize {
        let files: HashSet<&str> = self.late.values().flatten().map(|(f, _)| &f[..]).collect();
        files.len()
    }

    /// Folds every late file into the data files and removes the late files. Each tag with
    /// late points has them merged into its stored points as a query merges them
    /// ([`Series::merge`], brackets included for tags whose `codec` is not lossless), and the
    /// data files holding the blocks that changed are rewritten under new names, with every
    /// other tag's block in them as it was. Every query then answers as before, bit for bit.
    ///
    /// Late points still in the snapshot are merged on the compacted points as they are read,
    /// one merge on top of another, which reads the same up to floating-point rounding: run it
    /// right after a seal, which empties the snapshot's late points, for answers bit for bit.
    ///
    /// A crash or error part way leaves a journal that [`Archive::open`] uses to finish or
    /// undo the compaction, so the archive answers as before either way; on an error the
    /// archive is reopened that way at once. Errors if `codec` does not know a tag with late
    /// points. A deleted tag's hidden blocks ([`Archive::delete`]) are compacted among
    /// themselves, without brackets, and stay hidden.
    pub fn compact(&mut self, codec: impl Fn(&str) -> Option<Codec>) -> Result<()> {
        let result = self.compact_with(&codec, false, &mut || Ok(()));
        if result.is_err()
            && let Ok(archive) = Archive::open(&self.dir, self.format)
        {
            *self = archive;
        }
        result
    }

    /// How many deletions ([`Archive::delete`]) the deletion record holds: 0 if there is
    /// none, as in a data directory written before deletion existed.
    pub fn deletions(&self) -> Result<usize> {
        Ok(self.record()?.lines().count())
    }

    /// Removes deleted tags' history from disk: a compaction ([`Archive::compact`], with its
    /// guarantees: every other tag answers as before, during a crash and after) that also
    /// rewrites every data file holding a deleted tag's hidden blocks without them, drops
    /// their late points, and removes the deletion record once all of that is on disk. A
    /// file left with no block is removed. Returns how many deletions it applied; with no
    /// deletion record it changes nothing and returns 0. A tag deleted, purged and written
    /// again holds only what was written after. Errors as [`Archive::compact`] does.
    pub fn purge(&mut self, codec: impl Fn(&str) -> Option<Codec>) -> Result<usize> {
        let n = self.deletions()?;
        if n == 0 {
            return Ok(0);
        }
        let result = self.compact_with(&codec, true, &mut || Ok(()));
        if result.is_err()
            && let Ok(archive) = Archive::open(&self.dir, self.format)
        {
            *self = archive;
        }
        result.map(|()| n)
    }

    /// [`Archive::compact`], or with `purge` [`Archive::purge`], calling `step` after each
    /// file written or removed; an error from it stops there, as a crash would.
    pub(crate) fn compact_with(
        &mut self,
        codec: &dyn Fn(&str) -> Option<Codec>,
        purge: bool,
        step: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        if self.late.is_empty() && !purge {
            return Ok(());
        }
        // Per data file, per tag: its points there once the late points are merged in.
        let mut changed: HashMap<Option<String>, HashMap<String, Points>> = HashMap::new();
        let mut tags: Vec<&String> = self.late.keys().collect();
        tags.sort();
        for tag in tags.into_iter().filter(|t| !(purge && t.starts_with('\0'))) {
            // A deleted tag's hidden blocks are merged exactly, read as they were stored.
            let (codec, hold) = match codec(tag) {
                Some(c) => (c, c == Codec::Deadband),
                None if tag.starts_with('\0') => (Codec::Lossless, self.late[tag][0].1.hold),
                None => return Err(format!("{tag}: not in the catalog").into()),
            };
            let (p, q) = self.read_files(&self.late[tag])?;
            let late: Vec<(Point, Quality)> = p.into_iter().zip(q).collect();
            let times = late.iter().map(|(p, _)| p.0);
            let (start, end) = (times.clone().min().unwrap_or(0), times.max().unwrap_or(0));
            // As `read_around` picks them: the blocks overlapping the late points and the
            // nearest either side, which hold every point the merge can change or reads,
            // widened to whole files (a compacted file can hold several runs of a tag).
            let files = self.index.get(tag).map_or(&[][..], |f| &f[..]);
            let mut a = files
                .partition_point(|(_, s)| s.last.0.0 < start)
                .saturating_sub(1);
            let mut b = (files.partition_point(|(_, s)| s.first.0.0 <= end) + 1).min(files.len());
            while a > 0 && files[a - 1].0 == files[a].0 {
                a -= 1;
            }
            while b > 0 && b < files.len() && files[b].0 == files[b - 1].0 {
                b += 1;
            }
            let span = files.get(a..b).unwrap_or_default();
            let (points, quality) = self.read_files(span)?;
            let mut series = Series {
                points,
                quality,
                hold,
            };
            series.merge(late, codec != Codec::Lossless);
            // Each point goes to the file of the last block that begins at or before it (the
            // first, before them all), so the tag's blocks still follow one another in time.
            let mut starts: Vec<(i64, &str)> = Vec::new();
            for (f, s) in span {
                if starts.last().is_none_or(|(_, g)| g != f) {
                    starts.push((s.first.0.0, f));
                }
            }
            for (p, q) in series.points.into_iter().zip(series.quality) {
                let i = starts.partition_point(|(t, _)| *t <= p.0).saturating_sub(1);
                // A tag with no stored block (late points written before a crash stopped
                // the seal's data file) gets a file of its own.
                let file = starts.get(i).map(|(_, f)| f.to_string());
                let rows = changed.entry(file).or_default();
                let (points, quality) = rows.entry(tag.clone()).or_default();
                points.push(p);
                quality.push(q);
            }
        }

        if purge {
            // Every file holding hidden blocks is rewritten without them.
            for (tag, files) in &self.index {
                if tag.starts_with('\0') {
                    for (f, _) in files {
                        changed.entry(Some(f.clone())).or_default();
                    }
                }
            }
        }

        // The new data files: every tag of a changed file, its new points or its old ones.
        let mut by_file: HashMap<&str, Vec<&Summary>> = HashMap::new();
        for (f, s) in self.index.values().flatten() {
            by_file.entry(f).or_default().push(s);
        }
        let mut old: Vec<String> = changed.keys().flatten().cloned().collect();
        old.sort();
        let mut new: Vec<(String, Vec<Block>)> = Vec::new();
        let mut files: Vec<_> = changed.into_iter().collect();
        files.sort_by(|x, y| x.0.cmp(&y.0));
        for (file, mut rows) in files {
            let mut blocks = Vec::new();
            let mut summaries = file
                .as_deref()
                .map_or_else(Vec::new, |f| by_file[f].clone());
            summaries.sort_by_key(|s| s.offset);
            summaries.retain(|s| !(purge && s.tag.starts_with('\0')));
            let mut done: HashSet<&str> = HashSet::new();
            for s in &summaries {
                if !done.insert(&s.tag) {
                    continue; // a later run of a tag already taken whole
                }
                let runs: Vec<&Summary> = summaries
                    .iter()
                    .filter(|r| r.tag == s.tag)
                    .copied()
                    .collect();
                let step = runs.iter().map(|r| r.step).fold(0.0, f64::max);
                let (points, quality) = match rows.remove(&s.tag) {
                    Some(p) => p,
                    None => {
                        let f = file.as_deref().expect("a file with summaries");
                        let span: Vec<_> =
                            runs.iter().map(|&r| (f.to_string(), r.clone())).collect();
                        self.read_files(&span)?
                    }
                };
                blocks.extend(runs_of(&s.tag, s.hold, step, points, quality));
            }
            let mut rest: Vec<_> = rows.into_iter().collect(); // tags with no stored block
            rest.sort_by(|x, y| x.0.cmp(&y.0));
            for (tag, (points, quality)) in rest {
                let hold = match codec(&tag) {
                    Some(c) => c == Codec::Deadband,
                    None => self.late[&tag][0].1.hold, // a hidden tag's, as stored
                };
                blocks.extend(runs_of(&tag, hold, 0.0, points, quality));
            }
            if blocks.is_empty() {
                continue; // a file of hidden blocks only, purged
            }
            let name = format!("{:016x}.{}", hash(&blocks, 0), self.format.extension());
            new.push((name, blocks));
        }
        // A file that comes out as it was, under its old name, is neither rewritten nor
        // removed: listed as new, undoing the compaction after a crash would remove it.
        let same: HashSet<String> = (new.iter().map(|(n, _)| n.clone()))
            .filter(|n| old.contains(n))
            .collect();
        new.retain(|(n, _)| !same.contains(n));
        old.retain(|f| !same.contains(f));
        let mut late: Vec<String> = self
            .late
            .values()
            .flatten()
            .map(|(f, _)| f.clone())
            .collect();
        late.sort();
        late.dedup();
        old.extend(late);
        if purge {
            old.push(DELETED.to_string()); // removed last, once no hidden block is left
        }

        // The journal, then the new files, then the old ones removed: see `finish_compaction`.
        let mut journal = String::new();
        for f in &old {
            journal.push_str(&format!("old\t{f}\n"));
        }
        for (f, _) in &new {
            journal.push_str(&format!("new\t{f}\n"));
        }
        self.put(JOURNAL, journal.as_bytes())?;
        self.sync_dir()?;
        step()?;
        let mut added = Vec::new();
        for (name, blocks) in &new {
            let (data, summaries) = encode(blocks);
            self.put(name, &self.format.write(&data)?)?;
            step()?;
            self.put(
                &summary_name(name)?,
                &self.format.write(&summary_batch(&summaries))?,
            )?;
            step()?;
            added.push((name.clone(), summaries));
        }
        self.sync_dir()?;
        for f in &old {
            if f != DELETED {
                remove(&self.dir.join(summary_name(f)?))?;
                step()?;
            }
            remove(&self.dir.join(f))?;
            step()?;
        }
        fs::remove_file(self.dir.join(JOURNAL))?;
        self.sync_dir()?;
        step()?;

        self.late.clear();
        if purge {
            self.index.retain(|tag, _| !tag.starts_with('\0'));
        }
        for files in self.index.values_mut() {
            files.retain(|(f, _)| !old.contains(f));
        }
        for (name, summaries) in added {
            self.add(&name, summaries);
        }
        Ok(())
    }

    /// Finishes or undoes a compaction a crash stopped, as its journal says. The journal is
    /// written first and removed last; in between come the new data files, each with its
    /// summary, then the old files' removal (a purge's journal lists the deletion record
    /// last among them). If every new summary is on disk, the new files are complete and the
    /// rest of the old files are removed; otherwise the new files are removed and the old
    /// ones, all still there, stay.
    fn finish_compaction(&self) -> Result<()> {
        let path = self.dir.join(JOURNAL);
        let journal = match fs::read_to_string(&path) {
            Ok(j) => j,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let (mut old, mut new) = (Vec::new(), Vec::new());
        for line in journal.lines() {
            match line.split_once('\t') {
                Some(("old", f)) => old.push(f),
                Some(("new", f)) => new.push(f),
                _ => return Err("bad compaction journal".into()),
            }
        }
        let mut done = true;
        for f in &new {
            done &= self.dir.join(summary_name(f)?).exists();
        }
        for f in if done { old } else { new } {
            if f != DELETED {
                remove(&self.dir.join(summary_name(f)?))?;
            }
            remove(&self.dir.join(f))?;
        }
        fs::remove_file(path)?;
        self.sync_dir()
    }

    /// The points of the blocks `files` names, reading only each block's rows (its summary's
    /// row range) from its data file.
    fn read_files(&self, files: &[(String, Summary)]) -> Result<(Vec<Point>, Vec<Quality>)> {
        let (mut points, mut quality) = (Vec::new(), Vec::new());
        for (file, s) in files {
            let (f, _) = Format::of(file).ok_or("archive file of unknown format")?;
            let batch = f.read_rows(&self.dir.join(file), s.offset, s.count)?;
            if batch.num_rows() != s.count {
                return Err(format!(
                    "{file}: {} rows where its summary has {}",
                    batch.num_rows(),
                    s.count
                )
                .into());
            }
            let t = column::<Int64Array>(&batch, "t")?.values();
            let k = column::<Int64Array>(&batch, "v")?.values();
            let q = column::<UInt32Array>(&batch, "q")?.values();
            points.extend(t.iter().zip(k.iter()).map(|(&t, &k)| (t, decode(s, k))));
            quality.extend(q.iter().copied());
        }
        Ok((points, quality))
    }

    fn add(&mut self, file: &str, summaries: Vec<Summary>) {
        let late = file.contains(".late.");
        for s in summaries {
            if late {
                // Opened in name order, written in sequence: both in the order written.
                let files = self.late.entry(s.tag.clone()).or_default();
                files.push((file.to_string(), s));
            } else {
                let files = self.index.entry(s.tag.clone()).or_default();
                files.push((file.to_string(), s));
                files.sort_by_key(|(_, s)| s.first.0.0);
            }
        }
    }

    /// Writes `bytes` to `name` atomically: a synced temporary file, then a rename.
    fn put(&self, name: &str, bytes: &[u8]) -> Result<()> {
        let tmp = self.dir.join(format!("{name}.tmp"));
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(tmp, self.dir.join(name))?;
        Ok(())
    }
}

/// Points in time order and the quality of each.
type Points = (Vec<Point>, Vec<Quality>);

/// A tag's points as blocks to store, in time order. With `step` 0, one block stored exactly.
/// Otherwise each point that decodes back bit for bit from the grid is stored on it, and the
/// rest (late points and brackets, after a compaction) exactly, in runs of each; a run on the
/// grid shorter than [`MIN_RUN`] between them is stored exactly too.
fn runs_of(
    tag: &str,
    hold: bool,
    step: f64,
    points: Vec<Point>,
    quality: Vec<Quality>,
) -> Vec<Block> {
    let on_grid = |v: f64| step > 0.0 && ((v / step).round() * step).to_bits() == v.to_bits();
    let mut grid: Vec<bool> = points.iter().map(|p| on_grid(p.1)).collect();
    if grid.contains(&false) {
        let mut i = 0;
        while i < grid.len() {
            let j = i + grid[i..].iter().take_while(|&&g| g == grid[i]).count();
            if grid[i] && j - i < MIN_RUN {
                grid[i..j].fill(false);
            }
            i = j;
        }
    }
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < points.len() {
        let j = i + grid[i..].iter().take_while(|&&g| g == grid[i]).count();
        blocks.push(Block {
            tag: tag.to_string(),
            step: if grid[i] { step } else { 0.0 },
            hold,
            late: false,
            points: points[i..j].to_vec(),
            quality: quality[i..j].to_vec(),
            raw: None,
        });
        i = j;
    }
    blocks
}

/// The name deletion `n` of `tag` hides its blocks under: with control characters, which no
/// tag name has ([`crate::catalog::check_tag`]).
fn hidden(n: usize, tag: &str) -> String {
    format!("\0{n}\0{tag}")
}

/// What an archive file is, by its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `<hash>.<ext>`: one seal's blocks, or a compaction's.
    Data,
    /// `<seq>.late.<ext>`: one seal's late blocks.
    Late,
    /// `<hash>.summary.<ext>` or `<seq>.late.summary.<ext>`: a data or late file's summary.
    Summary,
}

/// The kind of archive file `name` is, or `None` if the archive never writes that name
/// (`<16 hex digits>[.late][.summary].<ext>`, `<ext>` a [`Format`]'s extension). The archive
/// reads and removes only files it names, and leaves any other alone.
pub fn kind(name: &str) -> Option<Kind> {
    let (_, stem) = Format::of(name)?;
    let (stem, summary) = match stem.strip_suffix(".summary") {
        Some(s) => (s, true),
        None => (stem, false),
    };
    let (stem, late) = match stem.strip_suffix(".late") {
        Some(s) => (s, true),
        None => (stem, false),
    };
    let hex = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
    if stem.len() != 16 || !stem.bytes().all(hex) {
        return None;
    }
    Some(match (summary, late) {
        (true, _) => Kind::Summary,
        (false, true) => Kind::Late,
        (false, false) => Kind::Data,
    })
}

/// The name of data file `name`'s summary file.
fn summary_name(name: &str) -> Result<String> {
    let (f, stem) = Format::of(name).ok_or("archive file of unknown format")?;
    Ok(format!("{stem}.summary.{}", f.extension()))
}

/// Removes the file at `path` if it is there.
fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

fn hash(blocks: &[Block], seed: u64) -> u64 {
    let mut bytes = Vec::new();
    for b in blocks {
        bytes.extend(b.tag.as_bytes());
        bytes.push(0);
        bytes.extend(b.step.to_le_bytes());
        bytes.push(b.hold as u8);
        for (p, q) in b.points.iter().zip(&b.quality) {
            bytes.extend(p.0.to_le_bytes());
            bytes.extend(p.1.to_le_bytes());
            bytes.extend(q.to_le_bytes());
        }
    }
    XxHash64::oneshot(seed, &bytes)
}

/// The data batch for `blocks` and the summary of each.
fn encode(blocks: &[Block]) -> (RecordBatch, Vec<Summary>) {
    let (mut tag, mut t, mut v, mut q) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut summaries = Vec::new();
    for b in blocks {
        let decimals = if b.step > 0.0 {
            0
        } else {
            decimals(&b.points).map_or(-1, i64::from)
        };
        let mut s = summarize(b, decimals);
        s.offset = t.len();
        for (p, &pq) in b.points.iter().zip(&b.quality) {
            tag.push(b.tag.as_str());
            t.push(p.0);
            v.push(if b.step > 0.0 {
                (p.1 / b.step).round() as i64
            } else if decimals >= 0 {
                (p.1 * 10f64.powi(decimals as i32)).round() as i64
            } else {
                p.1.to_bits() as i64
            });
            q.push(pq);
        }
        summaries.push(s);
    }
    let batch = RecordBatch::try_from_iter([
        ("tag", Arc::new(StringArray::from(tag)) as Arc<dyn Array>),
        ("t", Arc::new(Int64Array::from(t))),
        ("v", Arc::new(Int64Array::from(v))),
        ("q", Arc::new(UInt32Array::from(q))),
    ])
    .expect("columns match");
    (batch, summaries)
}

fn decode(s: &Summary, k: i64) -> f64 {
    if s.step > 0.0 {
        k as f64 * s.step
    } else if s.decimals >= 0 {
        k as f64 / 10f64.powi(s.decimals as i32)
    } else {
        f64::from_bits(k as u64)
    }
}

/// The summary of `b`, for values as they will read back (snapped to the grid already).
fn summarize(b: &Block, decimals: i64) -> Summary {
    let n = b.points.len();
    // As `Series::plot` picks them: the first smallest and the last largest.
    let good = || {
        b.points
            .iter()
            .zip(&b.quality)
            .filter(|(_, q)| !is_bad(**q))
    };
    let min = good().min_by(|x, y| x.0.1.total_cmp(&y.0.1));
    let max = good().max_by(|x, y| x.0.1.total_cmp(&y.0.1));
    let (mut integral, mut duration) = (0.0, 0);
    for i in 1..n {
        let (a, z) = (b.points[i - 1], b.points[i]);
        let q = if b.hold {
            b.quality[i - 1]
        } else {
            b.quality[i - 1].max(b.quality[i]) // the higher severity bits are the worse
        };
        if is_bad(q) {
            continue;
        }
        let dt = z.0 - a.0;
        integral += dt as f64 * if b.hold { a.1 } else { (a.1 + z.1) / 2.0 };
        duration += dt;
    }
    Summary {
        tag: b.tag.clone(),
        step: b.step,
        decimals,
        hold: b.hold,
        offset: 0,
        count: n,
        first: (b.points[0], b.quality[0]),
        last: (b.points[n - 1], b.quality[n - 1]),
        min: min.map_or(f64::NAN, |p| p.0.1),
        max: max.map_or(f64::NAN, |p| p.0.1),
        extremes: Some(min.zip(max).map(|(n, x)| [(n.0.0, *n.1), (x.0.0, *x.1)])),
        integral,
        duration,
    }
}

fn summary_batch(summaries: &[Summary]) -> RecordBatch {
    let f =
        |g: fn(&Summary) -> f64| Arc::new(Float64Array::from_iter_values(summaries.iter().map(g)));
    let i =
        |g: fn(&Summary) -> i64| Arc::new(Int64Array::from_iter_values(summaries.iter().map(g)));
    let u =
        |g: fn(&Summary) -> u32| Arc::new(UInt32Array::from_iter_values(summaries.iter().map(g)));
    // Null where every point is Bad.
    let at = |k: usize| {
        summaries
            .iter()
            .map(move |s| s.extremes.flatten().map(|e| e[k]))
    };
    RecordBatch::try_from_iter([
        (
            "tag",
            Arc::new(StringArray::from_iter_values(
                summaries.iter().map(|s| &s.tag),
            )) as Arc<dyn Array>,
        ),
        ("step", f(|s| s.step)),
        ("decimals", i(|s| s.decimals)),
        (
            "hold",
            Arc::new(BooleanArray::from_iter(
                summaries.iter().map(|s| Some(s.hold)),
            )),
        ),
        ("offset", i(|s| s.offset as i64)),
        ("count", i(|s| s.count as i64)),
        ("first_t", i(|s| s.first.0.0)),
        ("first_v", f(|s| s.first.0.1)),
        ("first_q", u(|s| s.first.1)),
        ("last_t", i(|s| s.last.0.0)),
        ("last_v", f(|s| s.last.0.1)),
        ("last_q", u(|s| s.last.1)),
        ("min", f(|s| s.min)),
        ("max", f(|s| s.max)),
        ("integral", f(|s| s.integral)),
        ("duration", i(|s| s.duration)),
        (
            "min_t",
            Arc::new(Int64Array::from_iter(at(0).map(|e| e.map(|e| e.0)))),
        ),
        (
            "min_q",
            Arc::new(UInt32Array::from_iter(at(0).map(|e| e.map(|e| e.1)))),
        ),
        (
            "max_t",
            Arc::new(Int64Array::from_iter(at(1).map(|e| e.map(|e| e.0)))),
        ),
        (
            "max_q",
            Arc::new(UInt32Array::from_iter(at(1).map(|e| e.map(|e| e.1)))),
        ),
    ])
    .expect("columns match")
}

fn read_summaries(b: RecordBatch) -> Result<Vec<Summary>> {
    let f = |name| column::<Float64Array>(&b, name).map(|c| c.values().to_vec());
    let i = |name| column::<Int64Array>(&b, name).map(|c| c.values().to_vec());
    let u = |name| column::<UInt32Array>(&b, name).map(|c| c.values().to_vec());
    // Vortex reads strings back as views, Parquet as plain strings.
    let tag: Vec<String> = match column::<StringViewArray>(&b, "tag") {
        Ok(views) => views
            .iter()
            .map(|s| s.unwrap_or_default().to_string())
            .collect(),
        Err(_) => column::<StringArray>(&b, "tag")?
            .iter()
            .map(|s| s.unwrap_or_default().to_string())
            .collect(),
    };
    let hold = column::<BooleanArray>(&b, "hold")?;
    let (step, decimals, offset, count) = (f("step")?, i("decimals")?, i("offset")?, i("count")?);
    let (first_t, first_v, first_q) = (i("first_t")?, f("first_v")?, u("first_q")?);
    let (last_t, last_v, last_q) = (i("last_t")?, f("last_v")?, u("last_q")?);
    let (min, max, integral, duration) = (f("min")?, f("max")?, f("integral")?, i("duration")?);
    // Missing from summaries written by 0.1.
    let at = |t: &str, q: &str| -> Option<(&Int64Array, &UInt32Array)> {
        Some((column(&b, t).ok()?, column(&b, q).ok()?))
    };
    let (min_at, max_at) = (at("min_t", "min_q"), at("max_t", "max_q"));
    let extremes = |r: usize| {
        let ((nt, nq), (xt, xq)) = min_at.zip(max_at)?;
        Some((!nt.is_null(r)).then(|| [(nt.value(r), nq.value(r)), (xt.value(r), xq.value(r))]))
    };
    Ok((0..b.num_rows())
        .map(|r| Summary {
            tag: tag[r].clone(),
            step: step[r],
            decimals: decimals[r],
            hold: hold.value(r),
            offset: offset[r] as usize,
            count: count[r] as usize,
            first: ((first_t[r], first_v[r]), first_q[r]),
            last: ((last_t[r], last_v[r]), last_q[r]),
            min: min[r],
            max: max[r],
            integral: integral[r],
            duration: duration[r],
            extremes: extremes(r),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Codec, Settings};
    use crate::codec::{hold, interpolate};
    use crate::snapshot::{GOOD, Snapshot};

    const UNCERTAIN: Quality = 0x4000_0000;
    const BAD: Quality = 0x8000_0000;

    fn settings(tag: &str) -> Option<Settings> {
        let (codec, dev, step) = match tag {
            "door" => (Codec::SwingingDoor, 0.5, 0.1),
            "pla" => (Codec::Pla, 0.5, 0.1),
            "band" => (Codec::Deadband, 0.5, 0.1),
            _ => (Codec::Lossless, 0.0, 0.0), // "exact" (2 decimals) and "raw" (any float)
        };
        Some(Settings {
            codec,
            dev,
            step,
            max_gap: 0,
        })
    }

    fn quality(i: i64) -> Quality {
        match i % 1000 {
            200..300 => UNCERTAIN,
            600..650 => BAD,
            _ => GOOD,
        }
    }

    fn value(tag: &str, i: i64) -> f64 {
        let v = 50.0 + 10.0 * (i as f64 / 40.0).sin();
        match tag {
            _ if is_bad(quality(i)) && tag != "exact" => f64::NAN,
            "exact" => (v * 100.0).round() / 100.0,
            "raw" => v + 1e-9 * i as f64,
            _ => v,
        }
    }

    const TAGS: [&str; 5] = ["door", "pla", "band", "exact", "raw"];

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("vajradb-archive-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// Two seals of 1,000 points per tag, from the snapshot into the archive; returns the
    /// blocks the snapshot handed over.
    fn fill(dir: &Path, format: Format) -> Vec<Block> {
        let mut snapshot = Snapshot::open(&dir.join("snapshot"), settings, []).unwrap();
        let mut archive = Archive::open(&dir.join("archive"), format).unwrap();
        let mut sealed = Vec::new();
        for seal in 0..2 {
            for i in seal * 1000..(seal + 1) * 1000 {
                let batch = TAGS.map(|t| (t, (i, value(t, i)), quality(i)));
                snapshot.write(&batch).unwrap();
            }
            snapshot
                .seal(|blocks| {
                    sealed.extend(blocks.clone());
                    archive.write(blocks)
                })
                .unwrap();
        }
        sealed
    }

    #[test]
    fn blocks_round_trip_with_quality() {
        for format in Format::ALL {
            blocks_round_trip_with_quality_in(format);
        }
    }

    fn blocks_round_trip_with_quality_in(format: Format) {
        let dir = temp_dir(&format!("round-trip-{format:?}"));
        let sealed = fill(&dir, format);
        let archive = Archive::open(&dir.join("archive"), format).unwrap();
        for tag in TAGS {
            let mut points: Vec<Point> = Vec::new();
            let mut quality: Vec<Quality> = Vec::new();
            for b in sealed.iter().filter(|b| b.tag == tag) {
                points.extend(&b.points);
                quality.extend(&b.quality);
            }
            let (back, back_q) = archive.read(tag).unwrap();
            let bits = |p: &[Point]| p.iter().map(|p| (p.0, p.1.to_bits())).collect::<Vec<_>>();
            assert_eq!(bits(&back), bits(&points), "{tag}");
            assert_eq!(back_q, quality, "{tag}");
            assert_eq!(archive.summaries(tag).len(), 2, "{tag}: one block per seal");
        }
        // Enough points from a time: whole blocks after it, counted.
        assert_eq!(archive.end_for("exact", 0, 1000), Some(999));
        assert_eq!(archive.end_for("exact", 0, 1001), Some(1999));
        assert_eq!(archive.end_for("exact", 1, 5), Some(1999));
        assert_eq!(archive.end_for("exact", 0, 2001), None);
        assert_eq!(archive.end_for("nope", 0, 1), None);
        // Lossless storage picks its encoding per block.
        assert_eq!(archive.summaries("exact")[0].decimals, 2);
        assert_eq!(archive.summaries("raw")[0].decimals, -1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn summaries_match_the_decoded_points() {
        for format in Format::ALL {
            summaries_match_the_decoded_points_in(format);
        }
    }

    fn summaries_match_the_decoded_points_in(format: Format) {
        let dir = temp_dir(&format!("summaries-{format:?}"));
        fill(&dir, format);
        let archive = Archive::open(&dir.join("archive"), format).unwrap();
        for tag in TAGS {
            let (points, quality) = archive.read(tag).unwrap();
            let mut at = 0;
            for s in archive.summaries(tag) {
                let (p, q) = (&points[at..at + s.count], &quality[at..at + s.count]);
                at += s.count;
                assert_eq!(s.first, (p[0], q[0]), "{tag}");
                assert_eq!(s.last, (p[s.count - 1], q[s.count - 1]), "{tag}");
                let good: Vec<f64> = p
                    .iter()
                    .zip(q)
                    .filter(|(_, q)| !is_bad(**q))
                    .map(|(p, _)| p.1)
                    .collect();
                assert_eq!(
                    s.min,
                    good.iter().copied().fold(f64::INFINITY, f64::min),
                    "{tag}"
                );
                assert_eq!(
                    s.max,
                    good.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                    "{tag}"
                );
                // Where a plot finds them: the first smallest, the last largest.
                let at = |want: f64, last: bool| {
                    let mut hits = (0..s.count).filter(|&i| !is_bad(q[i]) && p[i].1 == want);
                    let i = if last { hits.next_back() } else { hits.next() }.unwrap();
                    (p[i].0, q[i])
                };
                let extremes = (!good.is_empty()).then(|| [at(s.min, false), at(s.max, true)]);
                assert_eq!(s.extremes, Some(extremes), "{tag}");
                // The integral, one time unit at a time with the readers, skipping units whose
                // reading would be Bad.
                let (mut integral, mut duration) = (0.0, 0);
                for t in p[0].0..p[s.count - 1].0 {
                    let i = p.partition_point(|x| x.0 <= t) - 1; // the point at or before t
                    let worst = if s.hold { q[i] } else { q[i].max(q[i + 1]) };
                    if is_bad(worst) {
                        continue;
                    }
                    integral += if s.hold {
                        hold(p, t)
                    } else {
                        (interpolate(p, t) + interpolate(p, t + 1)) / 2.0
                    };
                    duration += 1;
                }
                assert_eq!(s.duration, duration, "{tag}");
                assert!(
                    (s.integral - integral).abs() < 1e-6 * integral.abs(),
                    "{tag}: {} vs {integral}",
                    s.integral
                );
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn writing_the_same_blocks_again_changes_nothing() {
        for format in Format::ALL {
            writing_the_same_blocks_again_changes_nothing_in(format);
        }
    }

    fn writing_the_same_blocks_again_changes_nothing_in(format: Format) {
        let dir = temp_dir(&format!("again-{format:?}"));
        let sealed = fill(&dir, format);
        let mut archive = Archive::open(&dir.join("archive"), format).unwrap();
        let files = || fs::read_dir(dir.join("archive")).unwrap().count();
        let before = files();
        // The second seal's blocks, as the snapshot re-delivers them after a crash mid-seal.
        let again: Vec<Block> = sealed
            .iter()
            .filter(|b| b.points[0].0 >= 1000)
            .cloned()
            .collect();
        archive.write(again).unwrap();
        assert_eq!(files(), before);
        let door: usize = sealed
            .iter()
            .filter(|b| b.tag == "door")
            .map(|b| b.points.len())
            .sum();
        assert_eq!(archive.read("door").unwrap().0.len(), door);
        assert_eq!(archive.summaries("door").len(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_crash_mid_write_leaves_no_half_file() {
        for format in Format::ALL {
            a_crash_mid_write_leaves_no_half_file_in(format);
        }
    }

    fn a_crash_mid_write_leaves_no_half_file_in(format: Format) {
        let dir = temp_dir(&format!("crash-{format:?}"));
        fill(&dir, format);
        let adir = dir.join("archive");
        // A data file whose summary was never written, and a temporary file.
        let ext = format.extension();
        let (data, tmp) = (
            format!("00000000000000ff.{ext}"),
            format!("00000000000000ff.summary.{ext}.tmp"),
        );
        fs::write(adir.join(&data), b"partial").unwrap();
        fs::write(adir.join(&tmp), b"partial").unwrap();
        let archive = Archive::open(&adir, format).unwrap();
        assert!(!adir.join(&data).exists());
        assert!(!adir.join(&tmp).exists());
        assert_eq!(archive.summaries("door").len(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stores_each_block_in_its_smaller_form() {
        for format in Format::ALL {
            stores_each_block_in_its_smaller_form_in(format);
        }
    }

    /// `door` is a smooth sine at dev 0.5, where the bounded form wins. `fine` has two
    /// decimals and noise at its resolution, at dev 0.002 (step 0.001), below its resolution: the codec keeps most
    /// points, at irregular times and on a finer grid than the data, so the lossless form
    /// wins. Both have Uncertain and Bad stretches; `fine` writes its Bad readings as -1.
    fn stores_each_block_in_its_smaller_form_in(format: Format) {
        use crate::query::Series;
        let settings = |tag: &str| {
            Some(match tag {
                "fine" => Settings {
                    codec: Codec::SwingingDoor,
                    dev: 0.002,
                    step: 0.001,
                    max_gap: 0,
                },
                _ => settings(tag).unwrap(),
            })
        };
        let value = |tag: &str, i: i64| match tag {
            "fine" if is_bad(quality(i)) => -1.0,
            "fine" => {
                let noise = ((i * 7919) % 7 - 3) as f64 / 100.0;
                ((value("exact", i) + noise) * 100.0).round() / 100.0
            }
            _ => value(tag, i),
        };
        let dev = |tag: &str| settings(tag).unwrap().dev;
        let dir = temp_dir(&format!("smaller-{format:?}"));
        let open = || {
            (
                Snapshot::open(&dir.join("snapshot"), settings, []).unwrap(),
                Archive::open(&dir.join("archive"), format).unwrap(),
            )
        };
        let (mut snapshot, mut archive) = open();
        let tags = ["door", "fine"];
        let write = |s: &mut Snapshot, times: std::ops::Range<i64>| {
            for i in times {
                s.write(&tags.map(|t| (t, (i, value(t, i)), quality(i))))
                    .unwrap();
            }
        };
        let mut sealed = Vec::new();
        for seal in 0..2 {
            // Half of each block written before a restart: the lossless form comes from the log.
            write(&mut snapshot, seal * 1000..seal * 1000 + 500);
            drop(snapshot);
            (snapshot, archive) = open();
            write(&mut snapshot, seal * 1000 + 500..(seal + 1) * 1000);
            snapshot
                .seal(|b| {
                    sealed.extend(b.clone());
                    archive.write(b)
                })
                .unwrap();
        }
        // A late point in each block, after both seals.
        snapshot
            .write(&tags.map(|t| (t, (1234, 55.0), GOOD)))
            .unwrap();
        snapshot.seal(|b| archive.write(b)).unwrap();

        // Each block is stored in the form that encodes smaller alone, recorded in its summary.
        let size = |b: &Block| {
            format
                .write(&encode(std::slice::from_ref(b)).0)
                .unwrap()
                .len()
        };
        let mut lossless = Vec::new();
        for b in &sealed {
            let (points, quality) = b.raw.clone().unwrap();
            let exact = Block {
                step: 0.0,
                points,
                quality,
                raw: None,
                ..b.clone()
            };
            let won = size(&exact) <= size(b);
            let summaries = archive.summaries(&b.tag);
            let s = summaries
                .iter()
                .find(|s| s.first.0.0 == b.points[0].0)
                .unwrap();
            assert_eq!(s.step, if won { 0.0 } else { b.step }, "{}", b.tag);
            lossless.push((b.tag.clone(), won));
        }
        // Bounded wins for `door` in every format; lossless wins for `fine` in Vortex, the
        // default (Parquet's zstd, without delta coding, favours fewer rows).
        assert!(lossless.iter().all(|(t, won)| (t == "fine") == *won) || format != Format::Vortex);
        assert!(lossless.iter().all(|(t, won)| t == "fine" || !won));
        if lossless.iter().any(|(t, won)| t == "fine" && *won) {
            // A block stored losslessly reads back every reading as written, with value 0
            // for Bad ones (written as -1).
            let (points, q) = archive.read("fine").unwrap();
            let written: Vec<Point> = (0..2000)
                .map(|i| {
                    (
                        i,
                        if is_bad(quality(i)) {
                            0.0
                        } else {
                            value("fine", i)
                        },
                    )
                })
                .collect();
            assert_eq!(points, written);
            assert_eq!(q, (0..2000).map(quality).collect::<Vec<_>>());
        }
        // Reading either form, late point merged in, meets the tag's bound at every time.
        for tag in tags {
            let s = Series::of(&archive, &snapshot, tag, Codec::SwingingDoor, 0, 1999).unwrap();
            for t in 0..2000 {
                let (v, q) = s.at(t).unwrap();
                if is_bad(quality(t)) {
                    assert_eq!(v, None, "{tag} at {t}");
                } else if t == 1234 {
                    assert_eq!(v, Some(55.0), "{tag}: the late point");
                } else {
                    let err = (v.unwrap() - value(tag, t)).abs();
                    assert!(err <= dev(tag) + 1e-9, "{tag} at {t}: off by {err}");
                    assert_eq!(q, quality(t), "{tag} at {t}");
                }
            }
        }
        // The file is named by the bounded form, so re-delivered blocks are found stored.
        let files = || fs::read_dir(dir.join("archive")).unwrap().count();
        let before = files();
        archive
            .write(
                sealed
                    .into_iter()
                    .filter(|b| b.points[0].0 >= 1000)
                    .collect(),
            )
            .unwrap();
        assert_eq!(files(), before);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compacted_blocks_keep_grid_points_on_the_grid() {
        let block = |i: i64| {
            (
                i,
                if i % 300 == 150 {
                    1.234_567
                } else {
                    i as f64 * 0.1
                },
            )
        };
        let runs = |points: Vec<Point>| {
            let q = vec![GOOD; points.len()];
            runs_of("door", false, 0.1, points, q)
                .iter()
                .map(|b| (b.step, b.points.len()))
                .collect::<Vec<_>>()
        };
        // All on the grid: one run, however short.
        assert_eq!(runs((0..10).map(block).collect()), [(0.1, 10)]);
        // Points off the grid at 150 and 450: exact runs between grid runs; the short grid
        // run at the end (451..=459) is stored exactly with them.
        assert_eq!(
            runs((0..460).map(block).collect()),
            [(0.1, 150), (0.0, 1), (0.1, 299), (0.0, 10)]
        );
        // Step 0: one exact run.
        let q = vec![GOOD; 3];
        let exact = runs_of("x", true, 0.0, vec![(0, 0.1), (1, 0.2), (2, 0.3)], q);
        assert_eq!((exact.len(), exact[0].step, exact[0].hold), (1, 0.0, true));
    }

    /// The late point changes the first file; compaction also rewrites the second, which it
    /// reads for the merge, and that comes out as it was, under its old name.
    #[test]
    fn compaction_keeps_an_unchanged_file_once() {
        for format in Format::ALL {
            let dir = temp_dir(&format!("unchanged-{format:?}"));
            let mut archive = Archive::open(&dir, format).unwrap();
            let block = |times: std::ops::Range<i64>, late: bool| {
                let points: Vec<Point> =
                    times.map(|t| (t, t as f64 + late as i64 as f64)).collect();
                Block {
                    tag: "exact".into(),
                    step: 0.0,
                    hold: false,
                    late,
                    quality: vec![GOOD; points.len()],
                    points,
                    raw: None,
                }
            };
            archive.write(vec![block(0..100, false)]).unwrap();
            archive
                .write(vec![block(100..200, false), block(50..51, true)])
                .unwrap();
            archive.write(vec![block(200..300, false)]).unwrap();
            let want: Vec<Point> = (0..300)
                .map(|t| (t, t as f64 + (t == 50) as i64 as f64))
                .collect();
            let read = |a: &Archive| {
                let mut s = Series {
                    points: a.read("exact").unwrap().0,
                    quality: Vec::new(),
                    hold: false,
                };
                let late = a.read_late("exact", 0, 300).unwrap();
                s.quality = vec![GOOD; s.points.len()];
                s.merge(late.0.into_iter().zip(late.1).collect(), false);
                s.points
            };
            // Stopped after each file operation as by a crash, then reopened: the same.
            let copy = dir.with_extension("copy");
            for stop in 1.. {
                let _ = fs::remove_dir_all(&copy);
                fs::create_dir_all(&copy).unwrap();
                for e in fs::read_dir(&dir).unwrap() {
                    let name = e.unwrap().file_name();
                    fs::copy(dir.join(&name), copy.join(&name)).unwrap();
                }
                let mut n = 0;
                let result = Archive::open(&copy, format).unwrap().compact_with(
                    &|_| Some(Codec::Lossless),
                    false,
                    &mut || {
                        n += 1;
                        if n == stop {
                            Err("crash".into())
                        } else {
                            Ok(())
                        }
                    },
                );
                assert_eq!(read(&Archive::open(&copy, format).unwrap()), want, "{stop}");
                if result.is_ok() {
                    break;
                }
            }
            fs::remove_dir_all(&copy).unwrap();
            archive.compact(|_| Some(Codec::Lossless)).unwrap();
            assert_eq!(archive.read("exact").unwrap().0, want, "{format:?}");
            let archive = Archive::open(&dir, format).unwrap();
            assert_eq!(archive.read("exact").unwrap().0, want, "{format:?}");
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// Reading one tag's block from seals of many tags, whole files then the tag's rows only
    /// (`cargo test --release reading_a_tag_reads_its_rows -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn reading_a_tag_reads_its_rows() {
        for format in Format::ALL {
            let dir = temp_dir(&format!("rows-{format:?}"));
            let mut archive = Archive::open(&dir, format).unwrap();
            // 20 seals of 1,000 tags, 3,600 lossless points each.
            for seal in 0..20i64 {
                let blocks = (0..1000)
                    .map(|k| {
                        let times = seal * 3600..(seal + 1) * 3600;
                        let points: Vec<Point> =
                            times.map(|t| (t, value("exact", t + k))).collect();
                        Block {
                            tag: format!("tag{k:04}"),
                            step: 0.0,
                            hold: false,
                            late: false,
                            quality: vec![GOOD; points.len()],
                            points,
                            raw: None,
                        }
                    })
                    .collect();
                archive.write(blocks).unwrap();
            }
            let files = archive.index["tag0500"].clone();
            let time = |read: &dyn Fn(&str, &Summary) -> usize| {
                let started = std::time::Instant::now();
                let n: usize = files.iter().map(|(f, s)| read(f, s)).sum();
                assert_eq!(n, 20 * 3600);
                started.elapsed() / 20
            };
            let whole = time(&|f, s| {
                let batch = format.read(fs::read(dir.join(f)).unwrap()).unwrap();
                batch.slice(s.offset, s.count).num_rows()
            });
            let rows = time(&|f, s| {
                let batch = format.read_rows(&dir.join(f), s.offset, s.count).unwrap();
                batch.num_rows()
            });
            eprintln!(
                "{format:?}: one tag of 1,000 from a file: whole file {whole:?}, its rows {rows:?}"
            );
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn one_archive_holds_several_formats() {
        let dir = temp_dir("mixed");
        let adir = dir.join("archive");
        let mut snapshot = Snapshot::open(&dir.join("snapshot"), settings, []).unwrap();
        let mut sealed: Vec<Block> = Vec::new();
        // Four seals, the format switching between them as after an upgrade.
        for (seal, format) in [
            Format::Vortex,
            Format::Parquet,
            Format::Vortex,
            Format::Parquet,
        ]
        .into_iter()
        .enumerate()
        {
            let mut archive = Archive::open(&adir, format).unwrap();
            let seal = seal as i64;
            for i in seal * 500..(seal + 1) * 500 {
                snapshot
                    .write(&TAGS.map(|t| (t, (i, value(t, i)), quality(i))))
                    .unwrap();
            }
            snapshot
                .seal(|blocks| {
                    sealed.extend(blocks.clone());
                    archive.write(blocks)
                })
                .unwrap();
        }
        let exts: Vec<String> = fs::read_dir(&adir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        for f in Format::ALL {
            assert!(
                exts.iter().any(|n| n.ends_with(f.extension())),
                "{f:?} file written"
            );
        }
        let archive = Archive::open(&adir, Format::Vortex).unwrap();
        for tag in TAGS {
            let points: Vec<Point> = sealed
                .iter()
                .filter(|b| b.tag == tag)
                .flat_map(|b| b.points.clone())
                .collect();
            let bits = |p: &[Point]| p.iter().map(|p| (p.0, p.1.to_bits())).collect::<Vec<_>>();
            assert_eq!(bits(&archive.read(tag).unwrap().0), bits(&points), "{tag}");
            assert_eq!(archive.summaries(tag).len(), 4, "{tag}");
        }
        // A seal already stored in Parquet is found when the archive now writes Vortex.
        let last: Vec<Block> = sealed
            .iter()
            .filter(|b| b.points[0].0 >= 1500)
            .cloned()
            .collect();
        let mut archive = Archive::open(&adir, Format::Vortex).unwrap();
        archive.write(last).unwrap();
        assert_eq!(fs::read_dir(&adir).unwrap().count(), exts.len());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_deleted_tag_stays_hidden_and_starts_empty() {
        let dir = temp_dir("delete");
        let block = |tag: &str, late: bool, points: Vec<Point>| Block {
            tag: tag.to_string(),
            step: 0.0,
            hold: false,
            late,
            quality: vec![GOOD; points.len()],
            points,
            raw: None,
        };
        let old: Vec<Point> = (0..10).map(|i| (i, i as f64)).collect();
        let seal = || {
            vec![
                block("a", false, old.clone()),
                block("b", false, old.clone()),
            ]
        };
        let mut archive = Archive::open(&dir, Format::Vortex).unwrap();
        archive.write(seal()).unwrap();
        archive
            .write(vec![block("a", true, vec![(5, -1.0)])])
            .unwrap();
        archive.delete("a").unwrap();
        let read = |a: &Archive, tag: &str| {
            let (mut p, _) = a.read(tag).unwrap();
            p.extend(a.read_late(tag, i64::MIN, i64::MAX).unwrap().0);
            p
        };
        assert_eq!(read(&archive, "a"), []);
        assert_eq!(read(&archive, "b"), old);
        // Written again, even the same blocks (a data file of that name holds the hidden
        // ones), the tag holds only the new points.
        archive.write(seal()).unwrap();
        archive
            .write(vec![block("a", true, vec![(5, -2.0)])])
            .unwrap();
        let mut new = old.clone();
        new.push((5, -2.0));
        assert_eq!(read(&archive, "a"), new);
        // As after a restart, and after a compaction, which keeps the hidden blocks hidden.
        let mut archive = Archive::open(&dir, Format::Vortex).unwrap();
        assert_eq!(read(&archive, "a"), new);
        assert_eq!(read(&archive, "b"), [old.clone(), old.clone()].concat());
        archive.compact(|_| Some(Codec::Lossless)).unwrap();
        assert_eq!(archive.late_files(), 0);
        let mut archive = Archive::open(&dir, Format::Vortex).unwrap();
        let mut compacted = old.clone();
        compacted[5].1 = -2.0;
        assert_eq!(read(&archive, "a"), compacted);
        let mut hidden = old.clone();
        hidden[5].1 = -1.0;
        assert_eq!(read(&archive, &super::hidden(0, "a")), hidden);
        // A late file written now gets a number the record does not name.
        archive
            .write(vec![block("a", true, vec![(7, -3.0)])])
            .unwrap();
        let archive = Archive::open(&dir, Format::Vortex).unwrap();
        assert_eq!(archive.read_late("a", 0, 10).unwrap().0, [(7, -3.0)]);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Purge, stopped after each file operation as a crash would stop it: reopened, the
    /// archive answers as before, every hidden block still there or none; purged again, none
    /// is left on disk, nor the record, and a name deleted again starts empty.
    #[test]
    fn a_purge_answers_as_before_through_a_crash() {
        for format in Format::ALL {
            a_purge_answers_as_before_through_a_crash_in(format);
        }
    }

    fn a_purge_answers_as_before_through_a_crash_in(format: Format) {
        let base = temp_dir(&format!("purge-{format:?}"));
        let block = |tag: &str, late: bool, times: std::ops::Range<i64>, v: f64| {
            let points: Vec<Point> = times.map(|t| (t, t as f64 + v)).collect();
            Block {
                tag: tag.to_string(),
                step: 0.0,
                hold: false,
                late,
                quality: vec![GOOD; points.len()],
                points,
                raw: None,
            }
        };
        let fixture = base.join("fixture");
        let mut archive = Archive::open(&fixture, format).unwrap();
        for (k, tags) in [&["a", "b", "c"][..], &["a", "b", "c"], &["b"]]
            .into_iter()
            .enumerate()
        {
            let k = k as i64;
            let mut blocks: Vec<Block> = tags
                .iter()
                .map(|t| block(t, false, k * 100..k * 100 + 100, 0.0))
                .collect();
            blocks.extend(["a", "b"].map(|t| block(t, true, k * 100 + 5..k * 100 + 6, 0.5)));
            archive.write(blocks).unwrap();
        }
        archive.delete("b").unwrap();
        // `b` defined again, with a late point among its new points.
        archive
            .write(vec![
                block("a", false, 300..310, 0.0),
                block("b", false, 300..310, 0.25),
            ])
            .unwrap();
        archive
            .write(vec![block("b", true, 305..306, -1.0)])
            .unwrap();
        drop(archive);

        let snapshot = Snapshot::open(&base.join("snapshot"), settings, []).unwrap();
        let answers = |a: &Archive| -> Vec<Series> {
            ["a", "b", "c"]
                .map(|t| Series::of(a, &snapshot, t, Codec::Lossless, -1, 1000).unwrap())
                .into()
        };
        let before = answers(&Archive::open(&fixture, format).unwrap());
        assert_eq!(before[1].points.len(), 10, "only b's new points");
        let hidden_blocks = |a: &Archive| {
            (a.index.iter().chain(&a.late))
                .filter(|(t, _)| t.starts_with('\0'))
                .map(|(_, f)| f.len())
                .sum::<usize>()
        };
        let all_hidden = hidden_blocks(&Archive::open(&fixture, format).unwrap());
        assert_eq!(all_hidden, 6, "three data blocks and three late");

        let dir = base.join("copy");
        let run = |stop: Option<usize>| {
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            for e in fs::read_dir(&fixture).unwrap() {
                let name = e.unwrap().file_name();
                fs::copy(fixture.join(&name), dir.join(&name)).unwrap();
            }
            let mut archive = Archive::open(&dir, format).unwrap();
            let mut n = 0;
            let result = archive.compact_with(&|_| Some(Codec::Lossless), true, &mut || {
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
        for stop in (1..=steps).map(Some).chain([None]) {
            let ran = run(stop);
            let mut archive = Archive::open(&dir, format).unwrap();
            let hidden = hidden_blocks(&archive);
            assert!(hidden == all_hidden || hidden == 0, "{stop:?}: {hidden}");
            assert_eq!(
                archive.deletions().unwrap(),
                (hidden > 0) as usize,
                "{stop:?}"
            );
            assert_eq!(
                answers(&archive),
                before,
                "{format:?} stopped after {stop:?}"
            );
            assert_eq!(
                archive.purge(|_| Some(Codec::Lossless)).unwrap(),
                (hidden > 0) as usize
            );
            assert_eq!(answers(&archive), before, "{format:?} {stop:?}, purged");
            // Nothing hidden on disk, no late file, no record, no journal.
            let archive = Archive::open(&dir, format).unwrap();
            assert_eq!(answers(&archive), before);
            assert_eq!((hidden_blocks(&archive), archive.late_files()), (0, 0));
            for e in fs::read_dir(&dir).unwrap() {
                let name = e.unwrap().file_name().to_string_lossy().into_owned();
                assert!(kind(&name).is_some(), "{stop:?}: {name} left");
            }
            assert!(stop.is_some() || ran == steps);
        }

        // Deleted again, purged and written again: only the new points.
        let mut archive = Archive::open(&dir, format).unwrap();
        archive.delete("a").unwrap();
        assert_eq!(archive.purge(|_| Some(Codec::Lossless)).unwrap(), 1);
        archive.write(vec![block("a", false, 50..52, 7.0)]).unwrap();
        let archive = Archive::open(&dir, format).unwrap();
        assert_eq!(archive.read("a").unwrap().0, [(50, 57.0), (51, 58.0)]);
        assert_eq!(answers(&archive)[2], before[2]);
        fs::remove_dir_all(&base).unwrap();
    }
}
