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
//! stored in whichever form is estimated smaller in the archive's format, without encoding
//! either ([`Format::estimate`]), the lossless one on a tie. A block stored losslessly has `step` 0 in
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
//! names are gone. [`Archive::purge`] removes them from disk in bounded steps, each behind
//! the same journal: the oldest late files folded in as a compaction does, dropping hidden
//! late blocks; then the files holding hidden blocks rewritten without them; each a group of
//! up to [`PURGE_BYTES`] at a time; then the record removed. A data file name the record holds is
//! never given to new blocks, so a block written later is never hidden.
//!
//! Every summary is kept in memory, one per tag per data file, so [`Archive::write`] merges
//! small data files as they pile up, behind the same journal: each tag's blocks from them
//! that follow one another in time joined into one, its points unchanged. The summaries then
//! grow with the points stored rather than with the seals.

use std::collections::{BTreeMap, HashMap, HashSet};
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

/// A data file with fewer rows than this is small: merged with others once there are
/// [`MERGE_AT`] small files (see docs/design.md, Storage).
const SMALL: usize = 1 << 19;

/// Small data files that make [`Archive::write`] merge them first.
const MERGE_AT: usize = 64;

/// A data file whose blocks hold fewer points than this on average is small too, however
/// many rows it has: one seal of many tags (a million tags with a reading each). Below what one
/// merge joins (up to [`MERGE_AT`] such files), so a merged file is not small again.
const FEW: usize = 32;

/// Most rows a merge reads and writes in all: bounds its time (see [`MERGED_ROWS`] for memory).
const MERGE_ROWS: usize = 1 << 26;

/// Most rows a merge reads at once (a group of tags, unless one tag's blocks are larger), and
/// most rows in a file it writes (unless one block is larger).
const MERGED_ROWS: usize = 1 << 20;

/// Most points a merge joins into one block (unless one block it joins is larger).
const MERGED_POINTS: usize = 1 << 14;

/// Most bytes of data files one purge step rewrites, unless one file is larger
/// ([`Archive::purge_step`]): about the extra disk a purge needs.
// ponytail: a fixed guess, a few merged files' worth; make it an option if sites need less.
pub const PURGE_BYTES: u64 = 1 << 28;

/// What a purge removed ([`Archive::purge`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Purged {
    /// The deleted tags whose history is gone, each once, in the order deleted; filled when
    /// the deletion record is removed, the last step.
    pub tags: Vec<String>,
    /// Data and late files removed: rewritten without hidden blocks, or folded in.
    pub files: usize,
    /// Bytes freed: those of the files removed less those of the files written in their
    /// place (negative only if folding late files in wrote more than it removed).
    pub bytes: i64,
}

/// A change to the archive's files, half done: its new files written behind the compaction
/// journal, its old ones still there and still read. Made by [`Archive::compaction`],
/// [`Archive::merging`] or [`Archive::purging`] from the archive or a clone of it, so a caller
/// can write the files without the archive's lock, and finished by [`Archive::apply`].
///
/// Between the two, the archive may be read and written ([`Archive::write_unmerged`]: new
/// data and late files, which the change leaves alone), but nothing else may change it: no
/// other change, deletion or [`Archive::write`] (which merges). A crash in between leaves the
/// journal, so opening the archive finishes the change (every new file on disk) or undoes it;
/// after an error in either half, [`Archive::reopen`] does the same. [`Archive::apply`] waits
/// for the clones of the archive to drop, the one the change was prepared from too.
#[derive(Debug)]
pub struct Change {
    /// The files to remove: data files, late files, the deletion record.
    old: Vec<String>,
    /// The data files written, and their summaries.
    new: Vec<(String, Vec<Summary>)>,
    /// Bytes written.
    written: i64,
    /// The deletions the record held, when the change removes it.
    tags: Vec<String>,
}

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
///
/// A clone is a view: the index (the summaries) as it is now, shared until either side
/// changes it (then that side copies it), so cloning is cheap. A clone reads the files it
/// names while the archive goes on being written, and a [`Change`] can be prepared from
/// one. The files a change replaces stay on disk while any clone made before it was
/// applied is alive ([`Archive::switch`], [`Removal::finish`]).
#[derive(Clone)]
pub struct Archive {
    dir: PathBuf,
    /// The format new files are written in.
    format: Format,
    /// Per tag: (data file name, summary), in time order.
    // ponytail: copied whole when written while a clone holds it (a seal during a query or a
    // change); share per tag if that copy shows next to the seal.
    index: Arc<HashMap<String, Vec<(String, Summary)>>>,
    /// Per tag: (late file name, summary), in the order written.
    late: Arc<HashMap<String, Vec<(String, Summary)>>>,
    /// Held by this archive and every clone of it until a change is switched in
    /// ([`Archive::switch`]): then the archive takes a new one, and the change's old files
    /// are removed once no one else holds this one.
    readers: Arc<()>,
    /// The sequence number of the next late file.
    next_late: u64,
    /// Calls to [`Archive::read_late`], for tests.
    #[cfg(test)]
    pub(crate) late_reads: Arc<std::sync::atomic::AtomicUsize>,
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
            index: Arc::default(),
            late: Arc::default(),
            readers: Arc::default(),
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
        archive.sort();
        Ok(archive)
    }

    /// The data file names (without extension) the deletion record holds: taken by hidden
    /// blocks, so never given to new blocks ([`free_name`]).
    fn taken(&self) -> Result<HashSet<String>> {
        let record = self.record()?;
        Ok((record.lines().flat_map(|l| l.split('\t').skip(1)))
            .filter_map(|f| Some(Format::of(f)?.1.to_string()))
            .collect())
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
        let maps = [
            (Arc::make_mut(&mut self.index), true),
            (Arc::make_mut(&mut self.late), false),
        ];
        for (map, by_time) in maps {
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
    /// archive already has does nothing, except that late blocks are stored again. Before
    /// storing the data file, once there are enough small data files, merges the oldest into
    /// larger ones (see docs/design.md, Storage), which every query answers the same from, so the
    /// summaries grow with the points stored rather than with the seals; on an error there,
    /// nothing of the seal's data file is stored and the archive is reopened as it is on disk.
    pub fn write(&mut self, blocks: Vec<Block>) -> Result<()> {
        self.write_with(blocks, true)
    }

    /// [`Archive::write`] without merging, for a caller that merges ([`Archive::merging`])
    /// once the seal is done (the snapshot will not deliver its blocks again), without the
    /// archive's lock.
    pub fn write_unmerged(&mut self, blocks: Vec<Block>) -> Result<()> {
        self.write_with(blocks, false)
    }

    fn write_with(&mut self, blocks: Vec<Block>, merge: bool) -> Result<()> {
        let (late, blocks): (Vec<Block>, Vec<Block>) = blocks.into_iter().partition(|b| b.late);
        if !late.is_empty() {
            let name = format!("{:016x}.late", self.next_late);
            self.store(&name, &late)?;
            self.next_late += 1;
        }
        if blocks.is_empty() {
            return Ok(());
        }
        let name = free_name(&blocks, &self.taken()?);
        let stored = |f: Format| format!("{name}.summary.{}", f.extension());
        if Format::ALL
            .iter()
            .any(|&f| self.dir.join(stored(f)).exists())
        {
            return Ok(()); // already stored, in whatever format was current then
        }
        // Before storing: the files merged are then from seals already done, never delivered
        // again (docs/design.md, Storage).
        if merge {
            self.recover(|a| a.merge_with(MERGE_AT, MERGED_POINTS, &mut || Ok(())))?;
        }
        let blocks: Vec<Block> = blocks.into_iter().map(|b| self.smaller(b)).collect();
        self.store(&name, &blocks)
    }

    /// `b` in the form estimated to encode smaller in the archive's format, alone
    /// ([`Format::estimate`]): as it is, or its lossless form ([`Block::raw`]) when that is
    /// estimated no larger.
    fn smaller(&self, mut b: Block) -> Block {
        let Some((points, quality)) = b.raw.take() else {
            return b;
        };
        let lossless = Block {
            step: 0.0,
            points,
            quality,
            ..b.clone()
        };
        let size = |b: &Block| self.format.estimate(&encode(std::slice::from_ref(b)).0);
        if size(&lossless) <= size(&b) {
            lossless
        } else {
            b
        }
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
        self.sort();
        Ok(())
    }

    /// Makes the renames and removals in the directory durable. Windows can't open a
    /// directory as a file; NTFS journals renames itself.
    fn sync_dir(&self) -> Result<()> {
        sync_dir(&self.dir)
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

    /// An estimate of the memory the summaries kept in memory take, in bytes: each block's
    /// entry and the strings it holds, without the maps' spare capacity.
    pub fn summary_bytes(&self) -> usize {
        let entry = std::mem::size_of::<(String, Summary)>();
        [&self.index, &self.late]
            .into_iter()
            .flat_map(|m| m.iter())
            .map(|(tag, blocks)| {
                let strings: usize = blocks.iter().map(|(f, s)| f.len() + s.tag.len()).sum();
                tag.len() + blocks.len() * entry + strings
            })
            .sum()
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
    /// themselves, without brackets, and stay hidden. [`Archive::compaction`] does the same
    /// in two parts, for a caller that writes the files without the archive's lock.
    pub fn compact(&mut self, codec: impl Fn(&str) -> Option<Codec>) -> Result<()> {
        self.recover(|a| a.compact_with(&codec, false, &mut || Ok(())).map(drop))
    }

    /// The first part of [`Archive::compact`]: writes the compacted files behind the journal
    /// and returns the change, without changing what the archive reads, or `None` if there
    /// is no late file. [`Archive::apply`] finishes it. See [`Change`] for what may happen
    /// in between, and for errors.
    pub fn compaction(&self, codec: impl Fn(&str) -> Option<Codec>) -> Result<Option<Change>> {
        self.fold(&codec, false, None, &mut || Ok(()))
    }

    /// The merge [`Archive::write`] does before storing a seal, as a [`Change`] (see
    /// [`Archive::compaction`]): `None` if there are too few small files to merge.
    pub fn merging(&self) -> Result<Option<Change>> {
        self.merge_small(MERGE_AT, MERGED_POINTS, &mut || Ok(()))
    }

    /// The next step of [`Archive::purge_step`], as a [`Change`] (see [`Archive::compaction`]):
    /// `None` once there is no deletion record. The step that removes the record is the last;
    /// [`Archive::apply`] then names the deletions it held.
    pub fn purging(&self, codec: impl Fn(&str) -> Option<Codec>) -> Result<Option<Change>> {
        self.purge_next(&codec, PURGE_BYTES, &mut || Ok(()))
    }

    /// Finishes a [`Change`] made from this archive or a clone of it: [`Archive::switch`],
    /// then [`Removal::finish`]. Returns what it removed: the data and late files, the bytes
    /// freed (those removed less those the change wrote) and, if it removed the deletion
    /// record, the deletions it held. Waits while a clone of the archive is alive, so drop
    /// them first (the one the change was prepared from too). On an error,
    /// [`Archive::reopen`] before anything else.
    pub fn apply(&mut self, change: Change) -> Result<Purged> {
        self.apply_with(change, &mut || Ok(()))
    }

    /// The first part of [`Archive::apply`]: reads the change's new files in place of its old
    /// ones, which stay on disk, behind the journal, for clones made before (a crash now
    /// finishes the change on open). The archive may be read and written meanwhile, as
    /// between [`Archive::compaction`] and this, until [`Removal::finish`] removes the old
    /// files once those clones are dropped.
    pub fn switch(&mut self, change: Change) -> Removal {
        let Change {
            old,
            new,
            written,
            tags,
        } = change;
        // Seals since the change was made added files; only the old ones go.
        for map in [
            Arc::make_mut(&mut self.index),
            Arc::make_mut(&mut self.late),
        ] {
            for files in map.values_mut() {
                files.retain(|(f, _)| !old.contains(f));
            }
            map.retain(|_, files| !files.is_empty());
        }
        for (name, summaries) in new {
            self.add(&name, summaries);
        }
        self.sort();
        Removal {
            dir: self.dir.clone(),
            readers: std::mem::take(&mut self.readers),
            old,
            written,
            tags,
        }
    }

    /// Opens the archive again from disk, finishing or undoing a change an error stopped
    /// (see [`Archive::compact`]).
    pub fn reopen(&mut self) -> Result<()> {
        *self = Archive::open(&self.dir, self.format)?;
        Ok(())
    }

    /// Runs `f`, reopening the archive if it errs.
    fn recover<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let result = f(self);
        if result.is_err() {
            let _ = self.reopen();
        }
        result
    }

    /// How many deletions ([`Archive::delete`]) the deletion record holds: 0 if there is
    /// none, as in a data directory written before deletion existed.
    pub fn deletions(&self) -> Result<usize> {
        Ok(self.record()?.lines().count())
    }

    /// Removes deleted tags' history from disk, in bounded steps ([`Archive::purge_step`])
    /// until none is left, and says what it removed. With no deletion record it changes
    /// nothing and returns an empty [`Purged`]. Errors as [`Archive::purge_step`] does.
    pub fn purge(&mut self, codec: impl Fn(&str) -> Option<Codec>) -> Result<Purged> {
        let mut purged = Purged::default();
        while !self.purge_step(&codec, &mut purged)? {}
        Ok(purged)
    }

    /// One step of removing deleted tags' history from disk, adding what it removed to
    /// `purged`; `true` once nothing is left to do (then the deletion record is gone, and
    /// `purged.tags` names the deletions it held). Each step is the first of these that
    /// applies, behind the compaction journal, so a crash or error part way finishes or undoes
    /// that step alone (on an error the archive is reopened that way at once), and every other
    /// tag answers as before throughout ([`Archive::compact`]'s guarantees):
    ///
    /// 1. a deleted tag's late blocks are held: the oldest late files are folded in, as
    ///    [`Archive::compact`] does, dropping those blocks, as many as keep the files the
    ///    fold reads and rewrites within [`PURGE_BYTES`] (at least one late file; the rest
    ///    are still read in order on top);
    /// 2. a data file holds hidden blocks: the next group of such files, up to
    ///    [`PURGE_BYTES`] of them (at least one file), is rewritten without them, a file left
    ///    with no block removed;
    /// 3. the deletion record is removed.
    ///
    /// So the extra disk a step needs is about one group's. Late files without hidden blocks
    /// may stay.
    ///
    /// The steps look at the archive as it is, so writes and deletions may come between them:
    /// a deletion made part way is purged too. A tag deleted, purged and written again holds
    /// only what was written after. Errors as [`Archive::compact`] does; seal first, so the
    /// snapshot holds no late points when step 1 runs (answers bit for bit).
    pub fn purge_step(
        &mut self,
        codec: impl Fn(&str) -> Option<Codec>,
        purged: &mut Purged,
    ) -> Result<bool> {
        self.recover(|a| a.purge_with(&codec, PURGE_BYTES, purged, &mut || Ok(())))
    }

    /// [`Archive::purge_step`] with groups of up to `bytes`, calling `step` after each file
    /// written or removed; an error from it stops there, as a crash would.
    pub(crate) fn purge_with(
        &mut self,
        codec: &dyn Fn(&str) -> Option<Codec>,
        bytes: u64,
        purged: &mut Purged,
        step: &mut dyn FnMut() -> Result<()>,
    ) -> Result<bool> {
        let Some(change) = self.purge_next(codec, bytes, step)? else {
            return Ok(true);
        };
        let done = self.apply_with(change, step)?;
        for tag in &done.tags {
            if !purged.tags.contains(tag) {
                purged.tags.push(tag.clone());
            }
        }
        purged.files += done.files;
        purged.bytes += done.bytes;
        Ok(!done.tags.is_empty())
    }

    /// The change of [`Archive::purge_with`]'s step, `None` with no deletion record.
    fn purge_next(
        &self,
        codec: &dyn Fn(&str) -> Option<Codec>,
        bytes: u64,
        step: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Option<Change>> {
        let record = self.record()?;
        if record.is_empty() {
            return Ok(None);
        }
        let hidden = |tag: &String| tag.starts_with('\0');
        if self.late.keys().any(hidden) {
            let group = self.late_group(bytes)?;
            return self.fold(codec, true, Some(&group), step);
        }
        let mut held: Vec<&String> = (self.index.iter())
            .filter(|(tag, _)| hidden(tag))
            .flat_map(|(_, files)| files.iter().map(|(f, _)| f))
            .collect();
        held.sort();
        held.dedup();
        if held.is_empty() {
            let mut change = self.prepare(vec![DELETED.to_string()], &[], step)?;
            for line in record.lines() {
                change
                    .tags
                    .push(line.split('\t').next().unwrap_or_default().into());
            }
            return Ok(Some(change));
        }
        let mut size = 0;
        let mut group = HashMap::new();
        for f in held {
            let len = fs::metadata(self.dir.join(f))?.len();
            if !group.is_empty() && size + len > bytes {
                break;
            }
            size += len;
            group.insert(Some(f.clone()), HashMap::new());
        }
        self.rewrite(group, codec, true, Vec::new(), step).map(Some)
    }

    /// [`Archive::compact`], calling `step` after each file written or removed; an error from
    /// it stops there, as a crash would. With `purge`, a deleted tag's hidden late blocks are
    /// dropped rather than compacted among themselves.
    pub(crate) fn compact_with(
        &mut self,
        codec: &dyn Fn(&str) -> Option<Codec>,
        purge: bool,
        step: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Purged> {
        match self.fold(codec, purge, None, step)? {
            Some(change) => self.apply_with(change, step),
            None => Ok(Purged::default()),
        }
    }

    /// The oldest late files, in the order written, that one fold of a purge takes: as many
    /// as keep the files it reads and rewrites (the late files, and the data files holding the
    /// blocks [`Archive::span`] gives for each tag's late points in them) within `bytes`, and
    /// at least one. Folding the oldest first keeps the order: the late files left are read
    /// on top of the folded points, as they were on top of the older late files.
    // ponytail: sums the files' sizes again for each late file added, quadratic in late
    // files; keep running totals if purges fold thousands at once.
    fn late_group(&self, bytes: u64) -> Result<HashSet<String>> {
        let mut by_file: BTreeMap<&str, Vec<&Summary>> = BTreeMap::new(); // in sequence order
        for (f, s) in self.late.values().flatten() {
            by_file.entry(f).or_default().push(s);
        }
        let mut group: HashSet<String> = HashSet::new();
        // Per tag that is not hidden (hidden blocks are dropped, not folded): its late
        // points' first and last time in the group.
        let mut ranges: HashMap<&str, (i64, i64)> = HashMap::new();
        for (file, blocks) in by_file {
            let mut next = ranges.clone();
            for s in blocks.into_iter().filter(|s| !s.tag.starts_with('\0')) {
                let r = next.entry(&s.tag).or_insert((s.first.0.0, s.last.0.0));
                *r = (r.0.min(s.first.0.0), r.1.max(s.last.0.0));
            }
            let mut files: HashSet<&str> = group.iter().map(|f| f.as_str()).collect();
            files.insert(file);
            for (tag, (start, end)) in &next {
                files.extend(self.span(tag, *start, *end).iter().map(|(f, _)| f.as_str()));
            }
            let mut size = 0;
            for f in files {
                size += fs::metadata(self.dir.join(f))?.len();
            }
            if !group.is_empty() && size > bytes {
                break;
            }
            group.insert(file.to_string());
            ranges = next;
        }
        Ok(group)
    }

    /// `tag`'s blocks a merge of late points from `start` to `end` reads, as `read_around`
    /// picks them: those overlapping the range and the nearest either side, which hold every
    /// point the merge can change or reads, widened to whole files (a compacted file can hold
    /// several runs of a tag).
    fn span(&self, tag: &str, start: i64, end: i64) -> &[(String, Summary)] {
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
        files.get(a..b).unwrap_or_default()
    }

    /// The change of [`Archive::compact_with`], `None` with no late file; with `only`, of
    /// folding only those late files (the oldest, so the rest still read in order on top).
    fn fold(
        &self,
        codec: &dyn Fn(&str) -> Option<Codec>,
        purge: bool,
        only: Option<&HashSet<String>>,
        step: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Option<Change>> {
        let folded = |f: &String| only.is_none_or(|o| o.contains(f));
        // Per tag: its late blocks folded, in the order written.
        let mut folding: Vec<(&String, Vec<(String, Summary)>)> = (self.late.iter())
            .map(|(tag, blocks)| {
                let blocks = blocks.iter().filter(|(f, _)| folded(f)).cloned();
                (tag, blocks.collect::<Vec<_>>())
            })
            .filter(|(_, blocks)| !blocks.is_empty())
            .collect();
        if folding.is_empty() {
            return Ok(None);
        }
        folding.sort_by(|x, y| x.0.cmp(y.0));
        // Per data file, per tag: its points there once the late points are merged in.
        let mut changed: HashMap<Option<String>, HashMap<String, Points>> = HashMap::new();
        for (tag, blocks) in &folding {
            if purge && tag.starts_with('\0') {
                continue; // dropped
            }
            // A deleted tag's hidden blocks are merged exactly, read as they were stored.
            let (codec, hold) = match codec(tag) {
                Some(c) => (c, c == Codec::Deadband),
                None if tag.starts_with('\0') => (Codec::Lossless, blocks[0].1.hold),
                None => return Err(format!("{tag}: not in the catalog").into()),
            };
            let (p, q) = self.read_files(blocks)?;
            let late: Vec<(Point, Quality)> = p.into_iter().zip(q).collect();
            let times = late.iter().map(|(p, _)| p.0);
            let (start, end) = (times.clone().min().unwrap_or(0), times.max().unwrap_or(0));
            let span = self.span(tag, start, end);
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
                let (points, quality) = rows.entry(tag.to_string()).or_default();
                points.push(p);
                quality.push(q);
            }
        }

        let mut late: Vec<String> = (folding.into_iter())
            .flat_map(|(_, blocks)| blocks.into_iter().map(|(f, _)| f))
            .collect();
        late.sort();
        late.dedup();
        self.rewrite(changed, codec, false, late, step).map(Some)
    }

    /// The change that replaces the data files `changed` names (`None`: no file, its tags
    /// new) with new ones holding, per tag, the points `changed` gives or else its blocks there
    /// as they are, and removes the files `also` (late files) with them ([`Archive::prepare`]).
    /// With `purge`, hidden blocks are left out, and a file left with no block is not written.
    fn rewrite(
        &self,
        changed: HashMap<Option<String>, HashMap<String, Points>>,
        codec: &dyn Fn(&str) -> Option<Codec>,
        purge: bool,
        also: Vec<String>,
        step: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Change> {
        let taken = self.taken()?;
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
            let name = format!("{}.{}", free_name(&blocks, &taken), self.format.extension());
            new.push((name, blocks));
        }
        // A file that comes out as it was, under its old name, is neither rewritten nor
        // removed: listed as new, undoing the compaction after a crash would remove it.
        let same: HashSet<String> = (new.iter().map(|(n, _)| n.clone()))
            .filter(|n| old.contains(n))
            .collect();
        new.retain(|(n, _)| !same.contains(n));
        old.retain(|f| !same.contains(f));
        old.extend(also);
        self.prepare(old, &new, step)
    }

    /// The first half of replacing the files `old` (data files, late files, the deletion
    /// record) with the data files `new`: each new data file, then the journal, then each new
    /// file's summary, calling `step` after each file written. The archive reads none of them
    /// yet, and removes nothing: [`Archive::apply_with`] does the rest. See `finish_compaction`.
    fn prepare(
        &self,
        old: Vec<String>,
        new: &[(String, Vec<Block>)],
        step: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Change> {
        let mut written = Vec::new();
        for (name, blocks) in new {
            written.push(self.write_data(name, blocks, step)?);
        }
        self.prepare_written(old, written, step)
    }

    /// Writes a change's new data file `name` without its summary, so the archive does not
    /// read it and [`Archive::open`] removes it after a crash; [`Archive::prepare_written`]
    /// writes the summary. Returns the name, the summaries and the bytes written.
    fn write_data(
        &self,
        name: &str,
        blocks: &[Block],
        step: &mut dyn FnMut() -> Result<()>,
    ) -> Result<(String, Vec<Summary>, usize)> {
        let (data, summaries) = encode(blocks);
        let data = self.format.write(&data)?;
        self.put(name, &data)?;
        step()?;
        Ok((name.to_string(), summaries, data.len()))
    }

    /// [`Archive::prepare`] once the new data files are written ([`Archive::write_data`]):
    /// the journal, then each new file's summary.
    fn prepare_written(
        &self,
        old: Vec<String>,
        new: Vec<(String, Vec<Summary>, usize)>,
        step: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Change> {
        self.sync_dir()?;
        let mut journal = String::new();
        for f in &old {
            journal.push_str(&format!("old\t{f}\n"));
        }
        for (f, _, _) in &new {
            journal.push_str(&format!("new\t{f}\n"));
        }
        self.put(JOURNAL, journal.as_bytes())?;
        self.sync_dir()?;
        step()?;
        let mut change = Change {
            old,
            new: Vec::new(),
            written: 0,
            tags: Vec::new(),
        };
        for (name, summaries, bytes) in new {
            let summary = self.format.write(&summary_batch(&summaries))?;
            self.put(&summary_name(&name)?, &summary)?;
            step()?;
            change.written += (bytes + summary.len()) as i64;
            change.new.push((name, summaries));
        }
        self.sync_dir()?;
        Ok(change)
    }

    /// [`Archive::apply`], calling `step` after each file removed; an error from it stops
    /// there, as a crash would.
    fn apply_with(
        &mut self,
        change: Change,
        step: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Purged> {
        self.switch(change).finish_with(step)
    }

    /// Once there are `at` small data files (fewer rows than [`SMALL`], or fewer than [`FEW`]
    /// points per block), merges the oldest (by their earliest point), up to [`MERGE_ROWS`]
    /// rows, into new data files: each tag's blocks from them that follow one another in time,
    /// with the same `hold`, joined into one block of up to `points` points (stored as
    /// [`runs_of`] stores it: every point reads back bit for bit), and a file holds one joined
    /// block per tag at most. The tags are read and written in groups of up to
    /// [`MERGED_ROWS`] rows, so memory stays bounded however many tags a file holds. Every
    /// query answers as before, a time-weighted aggregate up to rounding. Behind the
    /// compaction journal, so a crash finishes or undoes it, calling `step` as
    /// [`Archive::compact_with`] does. Fewer than two files to merge: nothing.
    pub(crate) fn merge_with(
        &mut self,
        at: usize,
        points: usize,
        step: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        if let Some(change) = self.merge_small(at, points, step)? {
            self.apply_with(change, step)?;
        }
        Ok(())
    }

    /// The change of [`Archive::merge_with`], `None` if it has nothing to merge.
    // ponytail: counts the small files over every summary at each seal; keep a count if the
    // index grows large enough for that to show next to the seal.
    fn merge_small(
        &self,
        at: usize,
        points: usize,
        step: &mut dyn FnMut() -> Result<()>,
    ) -> Result<Option<Change>> {
        // Per data file: its rows, its blocks and its earliest point.
        let mut files: HashMap<&str, (usize, usize, i64)> = HashMap::new();
        for (f, s) in self.index.values().flatten() {
            let e = files.entry(f).or_insert((0, 0, i64::MAX));
            e.0 += s.count;
            e.1 += 1;
            e.2 = e.2.min(s.first.0.0);
        }
        let mut small: Vec<(i64, &str, usize)> = (files.into_iter())
            .filter(|(_, (n, blocks, _))| *n < SMALL || *n < FEW * blocks)
            .map(|(f, (n, _, t))| (t, f, n))
            .collect();
        if small.len() < at.max(2) {
            return Ok(None);
        }
        small.sort();
        let mut rows = 0;
        let merged: HashSet<&str> = (small.into_iter())
            .take_while(|(_, _, n)| {
                rows += n;
                rows <= MERGE_ROWS
            })
            .map(|(_, f, _)| f)
            .collect();
        if merged.len() < 2 {
            return Ok(None);
        }
        let mut keys: Vec<&String> = self.index.keys().collect();
        keys.sort();
        let mut merge = Merge {
            merged,
            points,
            taken: self.taken()?,
            written: Vec::new(),
            same: HashSet::new(),
        };
        // The tags in groups of up to MERGED_ROWS rows in the merged files (one tag's may be more).
        let (mut group, mut rows) = (Vec::new(), 0);
        for key in keys {
            let n: usize = (self.index[key].iter())
                .filter(|(f, _)| merge.merged.contains(f.as_str()))
                .map(|(_, s)| s.count)
                .sum();
            if n == 0 {
                continue;
            }
            if !group.is_empty() && rows + n > MERGED_ROWS {
                self.merge_group(&mut merge, &group, step)?;
                (group, rows) = (Vec::new(), 0);
            }
            group.push(key);
            rows += n;
        }
        if !group.is_empty() {
            self.merge_group(&mut merge, &group, step)?;
        }
        let mut old: Vec<String> = (merge.merged.iter())
            .filter(|f| !merge.same.contains(**f))
            .map(|f| f.to_string())
            .collect();
        old.sort();
        if merge.written.is_empty() {
            return Ok(None);
        }
        self.prepare_written(old, merge.written, step).map(Some)
    }

    /// Merges the blocks of the tags `group` holds in the files [`Merge::merged`] names, and
    /// writes the data files they make ([`Archive::write_data`]).
    fn merge_group(
        &self,
        merge: &mut Merge<'_>,
        group: &[&String],
        step: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        // Per merged file, the rows from the group's first block there to its last, read once:
        // a row range per block would be a read per tag per file.
        // ponytail: one span per file, as seals and merges write tags in order; a file whose
        // tags are not in order reads more rows than the group's.
        let mut spans: HashMap<&str, (usize, usize)> = HashMap::new();
        for key in group {
            for (f, s) in &self.index[*key] {
                if merge.merged.contains(f.as_str()) {
                    let e = spans.entry(f.as_str()).or_insert((usize::MAX, 0));
                    e.0 = e.0.min(s.offset);
                    e.1 = e.1.max(s.offset + s.count);
                }
            }
        }
        let mut batches = HashMap::new();
        for (f, (start, end)) in spans {
            let (format, _) = Format::of(f).ok_or("archive file of unknown format")?;
            let batch = format.read_rows(&self.dir.join(f), start, end - start)?;
            if batch.num_rows() != end - start {
                return Err(format!("{f}: fewer rows than its summary has").into());
            }
            batches.insert(f, (start, batch));
        }
        // Per tag, its blocks in them joined while they follow one another: (tag, hold, step,
        // points, whether it follows the one before, split from it only by `points`).
        let mut joined: Vec<(&str, bool, f64, Points, bool)> = Vec::new();
        for key in group {
            let mut next = false; // the block before was joined, so this one follows it
            for (f, s) in &self.index[*key] {
                let Some((start, batch)) = batches.get(f.as_str()) else {
                    next = false;
                    continue;
                };
                let (p, q) = points_of(&batch.slice(s.offset - start, s.count), s)?;
                let follows = next && joined.last().is_some_and(|j| j.1 == s.hold);
                match joined.last_mut() {
                    Some((_, _, step, (jp, jq), _))
                        if follows && jp.len() + p.len() <= merge.points =>
                    {
                        *step = step.max(s.step);
                        jp.extend(p);
                        jq.extend(q);
                    }
                    _ => joined.push((key, s.hold, s.step, (p, q), follows)),
                }
                next = true;
            }
        }
        let mut new: Vec<Vec<Block>> = Vec::new();
        let (mut blocks, mut tags, mut rows) = (Vec::new(), HashSet::new(), 0);
        // A tag's runs in a file follow one another, as compaction expects.
        for (key, hold, step, (p, q), follows) in joined {
            let apart = tags.contains(key) && !follows;
            if !blocks.is_empty() && (apart || rows + p.len() > MERGED_ROWS) {
                new.push(std::mem::take(&mut blocks));
                (tags, rows) = (HashSet::new(), 0);
            }
            rows += p.len();
            tags.insert(key);
            blocks.extend(runs_of(key, hold, step, p, q));
        }
        if !blocks.is_empty() {
            new.push(blocks);
        }
        for blocks in new {
            let name = format!(
                "{}.{}",
                free_name(&blocks, &merge.taken),
                self.format.extension()
            );
            // A file that comes out as it was keeps its name: neither written nor removed.
            if merge.merged.contains(name.as_str()) {
                merge.same.insert(name);
            } else {
                merge.written.push(self.write_data(&name, &blocks, step)?);
            }
        }
        Ok(())
    }

    /// Finishes or undoes a compaction a crash stopped, as its journal says. The new data
    /// files are written first, without summaries (so [`Archive::open`] removes them if a crash
    /// comes before the journal), then the journal, then the new files' summaries, then the
    /// old files' removal (a purge's journal lists the deletion record last among them), and
    /// the journal is removed last. If every new summary is on disk, the new files are
    /// complete and the rest of the old files are removed; otherwise the new files are removed
    /// and the old ones, all still there, stay.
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
            let (p, q) = points_of(&batch, s)?;
            points.extend(p);
            quality.extend(q);
        }
        Ok((points, quality))
    }

    /// Adds `file`'s summaries; call [`Archive::sort`] after.
    fn add(&mut self, file: &str, summaries: Vec<Summary>) {
        let late = file.contains(".late.");
        // Late files opened in name order, written in sequence: both in the order written.
        let map = Arc::make_mut(if late {
            &mut self.late
        } else {
            &mut self.index
        });
        for s in summaries {
            map.entry(s.tag.clone())
                .or_default()
                .push((file.to_string(), s));
        }
    }

    /// Puts each tag's blocks in time order, after [`Archive::add`]. A stable sort, so a
    /// compacted file's runs stay in their order.
    fn sort(&mut self) {
        for files in Arc::make_mut(&mut self.index).values_mut() {
            files.sort_by_key(|(_, s)| s.first.0.0);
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

/// A merge's state across its groups of tags ([`Archive::merge_small`]).
struct Merge<'a> {
    /// The data files merged.
    merged: HashSet<&'a str>,
    /// Most points in a joined block.
    points: usize,
    /// Names not to give new files ([`Archive::taken`]).
    taken: HashSet<String>,
    /// The new data files written: name, summaries, bytes.
    written: Vec<(String, Vec<Summary>, usize)>,
    /// Merged files that came out as they were.
    same: HashSet<String>,
}

/// The data file name (without extension) for `blocks`: their hash, with the first seed
/// whose name is not `taken` ([`Archive::taken`]).
fn free_name(blocks: &[Block], taken: &HashSet<String>) -> String {
    (0..)
        .map(|seed| format!("{:016x}", hash(blocks, seed)))
        .find(|name| !taken.contains(name))
        .expect("a free name")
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

/// A change's old files, which the archive no longer reads but clones of it made before
/// the change was switched in may ([`Archive::switch`]), still on disk behind the journal.
#[must_use = "the old files and the journal stay until finished"]
pub struct Removal {
    dir: PathBuf,
    /// The switched archive's `readers`: held by the clones made before.
    readers: Arc<()>,
    old: Vec<String>,
    written: i64,
    tags: Vec<String>,
}

impl Removal {
    /// Waits until no clone of the archive made before the switch is alive, then removes
    /// the change's old files, then the journal, and returns what [`Archive::apply`]
    /// returns. On an error the journal stays: [`Archive::reopen`] finishes the removal.
    /// Never returns while such a clone is alive on this thread.
    pub fn finish(self) -> Result<Purged> {
        self.finish_with(&mut || Ok(()))
    }

    /// [`Removal::finish`], calling `step` after each file removed.
    fn finish_with(self, step: &mut dyn FnMut() -> Result<()>) -> Result<Purged> {
        // ponytail: polls; a condition variable signalled by the last clone if this shows.
        while Arc::strong_count(&self.readers) > 1 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut freed = -self.written;
        let len = |p: &Path| fs::metadata(p).map_or(0, |m| m.len() as i64);
        for f in &self.old {
            if f != DELETED {
                let summary = self.dir.join(summary_name(f)?);
                freed += len(&summary);
                remove(&summary)?;
                step()?;
            }
            freed += len(&self.dir.join(f));
            remove(&self.dir.join(f))?;
            step()?;
        }
        fs::remove_file(self.dir.join(JOURNAL))?;
        sync_dir(&self.dir)?;
        step()?;
        Ok(Purged {
            files: self.old.iter().filter(|f| *f != DELETED).count(),
            tags: self.tags,
            bytes: freed,
        })
    }
}

/// Makes the renames and removals in `dir` durable (see [`Archive::sync_dir`]).
fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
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

/// The points of `batch`, a block's rows, decoded with its summary, and the quality of each.
fn points_of(batch: &RecordBatch, s: &Summary) -> Result<Points> {
    let t = column::<Int64Array>(batch, "t")?.values();
    let k = column::<Int64Array>(batch, "v")?.values();
    let q = column::<UInt32Array>(batch, "q")?.values();
    let points = t.iter().zip(k.iter()).map(|(&t, &k)| (t, decode(s, k)));
    Ok((points.collect(), q.to_vec()))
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

        // Each block is stored in the form estimated smaller, recorded in its summary; here
        // the estimate picks as encoding each form alone does.
        let size = |b: &Block| {
            format
                .write(&encode(std::slice::from_ref(b)).0)
                .unwrap()
                .len()
        };
        let estimate = |b: &Block| format.estimate(&encode(std::slice::from_ref(b)).0);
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
            let won = estimate(&exact) <= estimate(b);
            assert_eq!(won, size(&exact) <= size(b), "{} in {format:?}", b.tag);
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

    /// A clone taken before a compaction is switched in reads the files it names as before:
    /// they stay on disk, behind the journal, until it is dropped, and are removed then.
    #[test]
    fn old_files_stay_while_a_clone_reads_them() {
        let dir = temp_dir("clone");
        let mut archive = Archive::open(&dir, Format::Vortex).unwrap();
        let block = |times: std::ops::Range<i64>, late: bool| {
            let points: Vec<Point> = times.map(|t| (t, t as f64 + late as i64 as f64)).collect();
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
        (archive.write(vec![block(100..200, false), block(50..51, true)])).unwrap();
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
        let files = || {
            let mut names: Vec<String> = (fs::read_dir(&dir).unwrap())
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        let want = read(&archive);
        let clone = archive.clone();
        let change = archive.compaction(|_| Some(Codec::Lossless)).unwrap();
        let removal = archive.switch(change.unwrap());
        let finishing = std::thread::spawn(move || removal.finish());
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!finishing.is_finished(), "waits for the clone");
        assert!(dir.join(JOURNAL).exists());
        assert_eq!(archive.late_files(), 0);
        assert_eq!(read(&archive), want);
        // Written meanwhile, kept.
        archive.write(vec![block(200..300, false)]).unwrap();
        let before = files();
        assert_eq!(clone.late_files(), 1);
        assert_eq!(read(&clone), want, "the old files read");
        drop(clone);
        let purged = finishing.join().unwrap().unwrap();
        assert!(purged.files > 0);
        let after = files();
        assert!(after.iter().all(|f| before.contains(f)));
        assert!(!after.iter().any(|f| f.contains(".late.") || f == JOURNAL));
        let want: Vec<Point> = (0..300)
            .map(|t| (t, t as f64 + (t == 50) as i64 as f64))
            .collect();
        assert_eq!(read(&Archive::open(&dir, Format::Vortex).unwrap()), want);
        fs::remove_dir_all(&dir).unwrap();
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
            (a.index.iter().chain(a.late.iter()))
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
            let (mut n, mut purged, mut groups) = (0, Purged::default(), 0);
            let bytes = |dir: &Path| -> u64 {
                let files = fs::read_dir(dir).unwrap();
                files.map(|e| e.unwrap().metadata().unwrap().len()).sum()
            };
            // The largest data file and its summary: one group's worth below.
            let largest = (fs::read_dir(&dir).unwrap())
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|f| kind(f) == Some(Kind::Data))
                .map(|f| bytes_of(&dir, &f) + bytes_of(&dir, &summary_name(&f).unwrap()))
                .max()
                .unwrap();
            let result = loop {
                let start = bytes(&dir);
                let folding = archive.late.keys().any(|t| t.starts_with('\0'));
                // One byte a group: a fold step per late file, a group step per file holding
                // hidden blocks.
                let done =
                    archive.purge_with(&|_| Some(Codec::Lossless), 1, &mut purged, &mut || {
                        n += 1;
                        // A step needs at most one group's extra disk (and the journal): a
                        // group step one file, a fold step the data files its late file's
                        // points are merged into, a block and its neighbours here.
                        let extra = bytes(&dir).saturating_sub(start);
                        let group = if folding { 3 * largest } else { largest };
                        assert!(extra <= group + 512, "{extra} > {group}");
                        if Some(n) == stop {
                            return Err("crash".into());
                        }
                        Ok(())
                    });
                match done {
                    Ok(false) => groups += 1,
                    other => break other,
                }
            };
            assert_eq!(result.is_ok(), stop.is_none());
            if stop.is_none() {
                assert_eq!(
                    groups, 6,
                    "the three late files holding b's late blocks folded one by one, then three \
                     files one by one"
                );
                assert_eq!(purged.tags, ["b"]);
                // Folding: three late files and four data files (where a's late points are
                // merged in, and a neighbour read for them whose b blocks then take their
                // hidden name); then the three files holding b's hidden blocks. b's new late
                // file stays.
                assert_eq!(purged.files, 10);
                assert!(purged.bytes > 0, "{purged:?}");
            }
            n
        };
        let steps = run(None);
        for stop in (1..=steps).map(Some).chain([None]) {
            let ran = run(stop);
            let mut archive = Archive::open(&dir, format).unwrap();
            let hidden = hidden_blocks(&archive);
            let deletions = archive.deletions().unwrap();
            // Hidden blocks go a step at a time, the record last.
            assert!(hidden <= all_hidden, "{stop:?}: {hidden}");
            assert!(deletions == 1 || hidden == 0, "{stop:?}: {hidden}");
            assert_eq!(
                answers(&archive),
                before,
                "{format:?} stopped after {stop:?}"
            );
            let purged = archive.purge(|_| Some(Codec::Lossless)).unwrap();
            assert_eq!(purged.tags.len(), deletions, "{stop:?}");
            assert_eq!(answers(&archive), before, "{format:?} {stop:?}, purged");
            // Nothing hidden on disk, no record, no journal; b's new late file folded in by
            // a fold whose group took it too, or not.
            let archive = Archive::open(&dir, format).unwrap();
            assert_eq!(answers(&archive), before);
            assert_eq!(hidden_blocks(&archive), 0);
            assert!(archive.late_files() <= 1);
            for e in fs::read_dir(&dir).unwrap() {
                let name = e.unwrap().file_name().to_string_lossy().into_owned();
                assert!(kind(&name).is_some(), "{stop:?}: {name} left");
            }
            assert!(stop.is_some() || ran == steps);
        }

        // Deleted again, purged and written again: only the new points.
        let mut archive = Archive::open(&dir, format).unwrap();
        archive.delete("a").unwrap();
        assert_eq!(
            archive.purge(|_| Some(Codec::Lossless)).unwrap().tags,
            ["a"]
        );
        archive.write(vec![block("a", false, 50..52, 7.0)]).unwrap();
        let archive = Archive::open(&dir, format).unwrap();
        assert_eq!(archive.read("a").unwrap().0, [(50, 57.0), (51, 58.0)]);
        assert_eq!(answers(&archive)[2], before[2]);
        fs::remove_dir_all(&base).unwrap();
    }

    fn bytes_of(dir: &Path, name: &str) -> u64 {
        fs::metadata(dir.join(name)).unwrap().len()
    }

    /// Seals merge the small files before them once there are [`MERGE_AT`]: a tag's blocks
    /// read back the same, a seal delivered again is found stored, a deleted tag's blocks
    /// stay hidden and are purged as before.
    #[test]
    fn writes_merge_small_files() {
        let dir = temp_dir("merge");
        let block = |tag: &str, seal: i64| {
            let points: Vec<Point> = (seal * 10..seal * 10 + 10)
                .map(|t| (t, t as f64 * 0.5))
                .collect();
            Block {
                tag: tag.to_string(),
                step: if tag == "a" { 0.5 } else { 0.0 },
                hold: false,
                late: false,
                quality: vec![GOOD; points.len()],
                points,
                raw: None,
            }
        };
        let seal = |k: i64| vec![block("a", k), block("b", k)];
        let mut archive = Archive::open(&dir, Format::Vortex).unwrap();
        for k in 0..10 {
            archive.write(seal(k)).unwrap();
        }
        archive.delete("a").unwrap();
        let n = MERGE_AT as i64 + 5;
        for k in 10..n {
            archive.write(seal(k)).unwrap();
        }
        let data_files = || {
            (fs::read_dir(&dir).unwrap())
                .filter(|e| {
                    kind(&e.as_ref().unwrap().file_name().to_string_lossy()) == Some(Kind::Data)
                })
                .count()
        };
        // 64 small files merged into one before the 65th seal was stored, and five seals since.
        assert_eq!(data_files(), 6);
        let points = |seals: std::ops::Range<i64>| -> Vec<Point> {
            seals.flat_map(|k| block("b", k).points).collect()
        };
        let check = |archive: &Archive| {
            assert_eq!(archive.read("a").unwrap().0, points(10..n));
            assert_eq!(archive.read("b").unwrap().0, points(0..n));
            assert_eq!(archive.read(&hidden(0, "a")).unwrap().0, points(0..10));
            // One block for the merged seals (up to the deletion for `a`), one per seal since.
            assert_eq!(archive.summaries("a").len(), 6);
            assert_eq!(archive.summaries("b").len(), 6);
            // Runs on the grid stay on it.
            assert_eq!(archive.summaries("a")[0].step, 0.5);
        };
        check(&archive);
        // The last seal delivered again, as after a crash before the log was emptied.
        archive.write(seal(n - 1)).unwrap();
        assert_eq!(data_files(), 6);
        check(&archive);
        let mut archive = Archive::open(&dir, Format::Vortex).unwrap();
        check(&archive);
        assert_eq!(
            archive.purge(|_| Some(Codec::Lossless)).unwrap().tags.len(),
            1
        );
        let archive = Archive::open(&dir, Format::Vortex).unwrap();
        assert_eq!(archive.read(&hidden(0, "a")).unwrap().0, []);
        assert_eq!(archive.read("a").unwrap().0, points(10..n));
        assert_eq!(archive.read("b").unwrap().0, points(0..n));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Two blocks of a tag whose `hold` differs are not joined, so each file comes out of a
    /// merge as it was: it keeps its name and is neither written nor removed.
    #[test]
    fn a_merge_keeps_a_file_that_comes_out_as_it_was() {
        let dir = temp_dir("merge-same");
        let block = |hold: bool, times: std::ops::Range<i64>| {
            let points: Vec<Point> = times.map(|t| (t, t as f64)).collect();
            Block {
                tag: "x".into(),
                step: 0.0,
                hold,
                late: false,
                quality: vec![GOOD; points.len()],
                points,
                raw: None,
            }
        };
        let mut archive = Archive::open(&dir, Format::Vortex).unwrap();
        archive.write(vec![block(false, 0..10)]).unwrap();
        archive.write(vec![block(true, 10..20)]).unwrap();
        let names = || {
            let mut n: Vec<_> = (fs::read_dir(&dir).unwrap())
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            n.sort();
            n
        };
        let before = names();
        archive
            .merge_with(2, MERGED_POINTS, &mut || Ok(()))
            .unwrap();
        assert_eq!(names(), before);
        let want: Vec<Point> = (0..20).map(|t| (t, t as f64)).collect();
        assert_eq!(archive.read("x").unwrap().0, want);
        let archive = Archive::open(&dir, Format::Vortex).unwrap();
        assert_eq!(archive.read("x").unwrap().0, want);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// How close [`Format::estimate`]'s pick of a block's form comes to encoding both forms
    /// alone, on the public datasets (`DATASETS=target/datasets cargo test --release -p
    /// vajradb estimate_against_encoding -- --ignored --nocapture`, after
    /// scripts/public-datasets.sh has downloaded them; docs/compression.md): per dataset,
    /// format, block size and bound (swinging door at the default step), the bytes of the
    /// blocks stored as the estimate picks against the smaller of each, and bounded alone.
    #[test]
    #[ignore]
    fn estimate_against_encoding() {
        let dir = std::env::var("DATASETS").unwrap();
        for name in ["WindSpeed", "WindDirection", "Wafer", "Pressure", "Cricket"] {
            let text = fs::read_to_string(format!("{dir}/{name}.csv")).unwrap();
            let data: Vec<Point> = (text.lines())
                .filter_map(|l| {
                    let (t, v) = l.split_once(',')?;
                    Some((t.trim().parse().ok()?, v.trim().parse().ok()?))
                })
                .collect();
            let (lo, hi) =
                (data.iter()).fold((f64::MAX, f64::MIN), |(a, b), p| (a.min(p.1), b.max(p.1)));
            for (format, block, bound) in Format::ALL
                .into_iter()
                .flat_map(|f| [600, 100_000].map(|b| (f, b)))
                .flat_map(|(f, b)| [0.001, 0.01, 0.05].map(|d| (f, b, d)))
            {
                let dev = (hi - lo) * bound;
                let step = crate::codec::default_step(dev);
                let (mut picked, mut best, mut bounded, mut wrong) = (0, 0, 0, 0);
                for chunk in data.chunks(block) {
                    let form = |points: Vec<Point>, step| Block {
                        tag: "x".into(),
                        step,
                        hold: false,
                        late: false,
                        quality: vec![GOOD; points.len()],
                        points,
                        raw: None,
                    };
                    let b = form(crate::codec::swinging_door(chunk, dev, step), step);
                    let l = form(chunk.to_vec(), 0.0);
                    let batch = |b: &Block| encode(std::slice::from_ref(b)).0;
                    let size = |b: &Block| format.write(&batch(b)).unwrap().len();
                    let (sb, sl) = (size(&b), size(&l));
                    let lossless = format.estimate(&batch(&l)) <= format.estimate(&batch(&b));
                    picked += if lossless { sl } else { sb };
                    best += sb.min(sl);
                    bounded += sb;
                    wrong += usize::from(lossless != (sl <= sb));
                }
                let over = |x: usize| 100.0 * (x as f64 / best as f64 - 1.0);
                println!(
                    "{name} {format:?} blocks of {block} at {bound}: {wrong} of {} picked \
                     wrong, picked +{:.2}% over the smaller, bounded alone +{:.2}%",
                    data.len().div_ceil(block),
                    over(picked),
                    over(bounded)
                );
            }
        }
    }

    /// A seal of more tags than [`SMALL`] rows, a point each, is small by its points per
    /// block: two of them are merged, in two groups of tags (more than [`MERGED_ROWS`] rows
    /// in all), into two files of one block per tag.
    #[test]
    fn a_file_of_many_one_point_blocks_is_merged() {
        let dir = temp_dir("merge-many");
        let n = SMALL + 1;
        let tag = |i: usize| format!("t{i:07}");
        let seal = |t: i64| -> Vec<Block> {
            (0..n)
                .map(|i| Block {
                    tag: tag(i),
                    step: 0.0,
                    hold: false,
                    late: false,
                    points: vec![(t, i as f64)],
                    quality: vec![GOOD],
                    raw: None,
                })
                .collect()
        };
        let mut archive = Archive::open(&dir, Format::Vortex).unwrap();
        archive.write_unmerged(seal(0)).unwrap();
        archive.write_unmerged(seal(1)).unwrap();
        assert!(2 * n > MERGED_ROWS);
        archive
            .merge_with(2, MERGED_POINTS, &mut || Ok(()))
            .unwrap();
        let check = |archive: &Archive| {
            for i in [0, n / 2, n - 1] {
                assert_eq!(archive.summaries(&tag(i)).len(), 1);
                let want = vec![(0, i as f64), (1, i as f64)];
                assert_eq!(archive.read(&tag(i)).unwrap().0, want);
            }
            let files: HashSet<&str> = (archive.index.values().flatten())
                .map(|(f, _)| f.as_str())
                .collect();
            assert_eq!(files.len(), 2);
        };
        check(&archive);
        check(&Archive::open(&dir, Format::Vortex).unwrap());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The summary index's memory after `SEALS` seals (default 4,380, a month at the default
    /// 600 s) of 1,000 tags with three points each, opened in a fresh process (`SEALS=52560
    /// cargo test --release -p vajradb summary_memory -- --ignored --nocapture`; Linux).
    #[test]
    #[ignore]
    fn summary_memory() {
        let seals: i64 = std::env::var("SEALS").map_or(4380, |s| s.parse().unwrap());
        let dir = temp_dir("memory");
        let mut archive = Archive::open(&dir, Format::Vortex).unwrap();
        let started = std::time::Instant::now();
        for seal in 0..seals {
            let blocks = (0..1000)
                .map(|k| {
                    let points: Vec<Point> = [0, 300, 599]
                        .map(|dt| {
                            let t = seal * 600 + dt;
                            (t, (value("door", t / 60 + k) * 10.0).round() / 10.0)
                        })
                        .into();
                    Block {
                        tag: format!("tag{k:04}"),
                        step: 0.1,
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
        let written = started.elapsed();
        drop(archive);
        // Opened in a fresh process, so memory freed after writing does not count.
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "archive::tests::summary_memory_open",
            ])
            .args(["--nocapture", "--test-threads=1"])
            .env("VAJRADB_MEMORY_DIR", &dir)
            .output()
            .unwrap();
        let bytes: u64 = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum();
        eprintln!(
            "{seals} seals of 1,000 tags written in {written:?}, {} files, {} MB\n{}",
            fs::read_dir(&dir).unwrap().count(),
            bytes / 1_000_000,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// [`summary_memory`]'s second half, in the fresh process; does nothing on its own.
    #[test]
    #[ignore]
    fn summary_memory_open() {
        let Ok(dir) = std::env::var("VAJRADB_MEMORY_DIR") else {
            return;
        };
        let rss = || -> i64 {
            let status = fs::read_to_string("/proc/self/status").unwrap();
            let line = status.lines().find(|l| l.starts_with("VmRSS:")).unwrap();
            line.split_whitespace()
                .nth(1)
                .unwrap()
                .parse::<i64>()
                .unwrap()
                * 1024
        };
        let before = rss();
        let started = std::time::Instant::now();
        let archive = Archive::open(Path::new(&dir), Format::Vortex).unwrap();
        let opened = started.elapsed();
        let after = rss();
        let rows: usize = archive.index.values().map(Vec::len).sum();
        eprintln!(
            "opened in {opened:?}: {rows} summary rows, resident {} MB ({} MB before open), \
             {} bytes per row; size_of::<Summary>() {}",
            after / 1_000_000,
            before / 1_000_000,
            (after - before) / rows.max(1) as i64,
            std::mem::size_of::<Summary>(),
        );
    }
}
