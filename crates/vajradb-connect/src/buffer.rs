//! The store-and-forward buffer: readings on disk, in the order they were appended, until the
//! server has taken them.
//!
//! The buffer is a directory of segment files, `<n>.seg`, numbered in order, and a `read`
//! file holding how far the server has taken: a segment number and an offset in it, both
//! `u64` little-endian. Each append is one record: `len: u32`, `xxh64(payload): u64`, then
//! `payload`: for each reading, `tag_len: u32`, the tag's UTF-8 bytes, `t: i64`, `v: f64`,
//! `q: u32`, all little-endian. This is the server's write-ahead log record (`snapshot` in
//! the `vajradb` library), so a record torn by a crash fails its checksum and is cut off on
//! open. Appends go to the last segment until it reaches its size, then to a new one; a
//! segment is deleted once the server has taken all of it. A `lock` file holds the
//! advisory lock that keeps a second process out (see [`Buffer::open`]).

use std::collections::VecDeque;
use std::fs::TryLockError;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use twox_hash::XxHash64;

use crate::Reading;

/// Bytes before the payload of a record: its length and its checksum.
const HEADER: usize = 12;
/// Largest segment file, unless the buffer is small: then a quarter of it.
const SEGMENT: u64 = 16 << 20;

/// Where reading the buffer has got to: a segment and an offset in it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mark {
    seg: u64,
    offset: u64,
    /// Readings between the buffer's read position and this mark.
    readings: u64,
}

/// Readings on disk, in append order, until [`Buffer::ack`] says the server has them. One
/// process owns a buffer's directory, holding its lock while the buffer is open.
pub struct Buffer {
    dir: PathBuf,
    /// The open `lock` file, locked; closing it (or the process dying) releases the lock.
    _lock: File,
    pub(crate) max: u64,
    segment_max: u64,
    /// Each segment's number and length, oldest first; never empty.
    segments: VecDeque<(u64, u64)>,
    /// The last segment, open for appending.
    file: File,
    read: Mark,
    /// Readings appended and not yet taken.
    unread: u64,
}

impl Buffer {
    /// Opens the buffer in `dir`, creating the directory if needed, holding at most
    /// `max_bytes` of records on disk. A torn record at the end, left by a crash mid-append,
    /// is cut off. Readings appended and synced before a crash or a kill are all there, from
    /// where the last [`Buffer::ack`] left off.
    ///
    /// Takes an advisory lock on the file `lock` in `dir` and holds it until the buffer is
    /// dropped; the operating system releases it when the process ends, killed or not. An
    /// error naming the directory if another process (or another open buffer) holds it.
    pub fn open(dir: &Path, max_bytes: u64) -> io::Result<Buffer> {
        let lock = lock(dir)?;
        let mut numbers = vec![];
        for entry in fs::read_dir(dir)? {
            let name = entry?.file_name();
            let name = name.to_string_lossy();
            if let Some(n) = name
                .strip_suffix(".seg")
                .and_then(|n| n.parse::<u64>().ok())
            {
                numbers.push(n);
            }
        }
        numbers.sort_unstable();
        if numbers.is_empty() {
            numbers.push(1);
        }
        let mut segments = VecDeque::new();
        for &n in &numbers {
            let len = match fs::metadata(segment(dir, n)) {
                Ok(m) => m.len(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
                Err(e) => return Err(e),
            };
            segments.push_back((n, len));
        }
        let (last, _) = *segments.back().unwrap();
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(segment(dir, last))?;
        // Cut a torn last record off.
        let mut bytes = vec![];
        file.read_to_end(&mut bytes)?;
        let mut at = 0;
        while let Some((_, next)) = record(&bytes, at) {
            at = next;
        }
        if at < bytes.len() {
            file.set_len(at as u64)?;
            file.sync_all()?;
        }
        segments.back_mut().unwrap().1 = at as u64;

        let (first, _) = segments[0];
        let read = match fs::read(dir.join("read")) {
            Ok(b) if b.len() == 16 => Mark {
                seg: u64::from_le_bytes(b[..8].try_into().unwrap()),
                offset: u64::from_le_bytes(b[8..].try_into().unwrap()),
                readings: 0,
            },
            _ => Mark {
                seg: first,
                offset: 0,
                readings: 0,
            },
        };
        let read = match segments.iter().find(|(n, _)| *n == read.seg) {
            // An offset past the end can only follow a power loss that took unsynced data.
            Some(&(seg, len)) => Mark {
                seg,
                offset: read.offset.min(len),
                readings: 0,
            },
            // A crash between deleting a segment and moving past it.
            None => Mark {
                seg: first,
                offset: 0,
                readings: 0,
            },
        };
        let mut buffer = Buffer {
            dir: dir.to_path_buf(),
            _lock: lock,
            max: max_bytes,
            segment_max: SEGMENT.min(max_bytes / 4).max(1),
            segments,
            file,
            read,
            unread: 0,
        };
        // ponytail: counts the unread readings by reading them all, a few seconds for a full
        // gigabyte; keep a count on disk if starting with a full buffer must be quick.
        buffer.unread = buffer.walk(usize::MAX, false)?.1.readings;
        Ok(buffer)
    }

    /// Appends `readings` as one record, not yet synced: call [`Buffer::sync`] before telling
    /// anyone they are safe. Returns `false`, appending nothing, if the record would take the
    /// buffer past its size.
    pub fn append(&mut self, readings: &[Reading]) -> io::Result<bool> {
        let mut payload = vec![];
        for r in readings {
            payload.extend((r.tag.len() as u32).to_le_bytes());
            payload.extend(r.tag.as_bytes());
            payload.extend(r.t.to_le_bytes());
            payload.extend(r.v.to_le_bytes());
            payload.extend(r.q.to_le_bytes());
        }
        let mut rec = Vec::with_capacity(HEADER + payload.len());
        rec.extend((payload.len() as u32).to_le_bytes());
        rec.extend(XxHash64::oneshot(0, &payload).to_le_bytes());
        rec.extend(payload);
        let len = rec.len() as u64;
        if self.bytes() + len > self.max {
            return Ok(false);
        }
        let (last, last_len) = *self.segments.back().unwrap();
        if last_len > 0 && last_len + len > self.segment_max {
            // The old segment must be durable before the new one can be.
            self.file.sync_data()?;
            let n = last + 1;
            self.file = OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(segment(&self.dir, n))?;
            #[cfg(unix)]
            File::open(&self.dir)?.sync_all()?;
            self.segments.push_back((n, 0));
        }
        self.file.write_all(&rec)?;
        self.segments.back_mut().unwrap().1 += len;
        self.unread += readings.len() as u64;
        Ok(true)
    }

    /// Syncs every appended record to disk.
    pub fn sync(&mut self) -> io::Result<()> {
        self.file.sync_data()
    }

    /// Bytes of records on disk, those the server has taken from the oldest segment included.
    pub fn bytes(&self) -> u64 {
        self.segments.iter().map(|(_, len)| len).sum()
    }

    /// Readings appended and not yet taken ([`Buffer::ack`]).
    pub fn unread(&self) -> u64 {
        self.unread
    }

    /// The earliest time among the oldest record the server has not taken (the readings
    /// appended first), or `None` if it has taken everything.
    pub fn oldest(&mut self) -> io::Result<Option<i64>> {
        Ok(self.peek(1)?.0.iter().map(|r| r.t).min())
    }

    /// The oldest readings the server has not taken, whole records of them in append order:
    /// records are added until there are at least `n` readings or none are left, so there may
    /// be more than `n`. Also returns where reading stopped, for [`Buffer::ack`]. Reading again
    /// without an ack returns the same readings. A record that fails its checksum, which only
    /// damage to the disk can cause in a segment that is not the last, ends its segment.
    pub fn peek(&mut self, n: usize) -> io::Result<(Vec<Reading>, Mark)> {
        self.walk(n, true)
    }

    /// [`Buffer::peek`], keeping the readings only if `keep` (the mark counts them anyway).
    fn walk(&mut self, n: usize, keep: bool) -> io::Result<(Vec<Reading>, Mark)> {
        let mut readings = vec![];
        let mut mark = Mark {
            readings: 0,
            ..self.read
        };
        let (last, _) = *self.segments.back().unwrap();
        loop {
            let len = self.len(mark.seg);
            if mark.offset < len {
                let mut f = BufReader::new(File::open(segment(&self.dir, mark.seg))?);
                f.seek(SeekFrom::Start(mark.offset))?;
                while (mark.readings as usize) < n && mark.offset < len {
                    let Some((rec, size)) = next(&mut f)? else {
                        mark.offset = len; // Damaged: skip the rest of the segment.
                        break;
                    };
                    mark.readings += rec.len() as u64;
                    if keep {
                        readings.extend(rec);
                    }
                    mark.offset += size;
                }
            }
            if mark.readings as usize >= n || mark.seg == last {
                return Ok((readings, mark));
            }
            let i = self
                .segments
                .iter()
                .position(|(s, _)| *s == mark.seg)
                .unwrap();
            mark = Mark {
                seg: self.segments[i + 1].0,
                offset: 0,
                ..mark
            };
        }
    }

    /// Marks everything [`Buffer::peek`] returned with `mark` as taken by the server, so it is
    /// not read again, even after a restart, and deletes the segments it emptied. The mark is
    /// written but not synced: after a power loss, up to the last sync of the file system's
    /// own may be read again (sent twice), never skipped.
    pub fn ack(&mut self, mark: Mark) -> io::Result<()> {
        self.unread = self.unread.saturating_sub(mark.readings);
        self.read = mark;
        while self.segments.len() > 1 {
            let (seg, len) = self.segments[0];
            if seg == self.read.seg && self.read.offset >= len {
                self.read = Mark {
                    seg: self.segments[1].0,
                    offset: 0,
                    readings: 0,
                };
            } else if seg == self.read.seg {
                break;
            }
            self.segments.pop_front();
            fs::remove_file(segment(&self.dir, seg))?;
        }
        let mut b = self.read.seg.to_le_bytes().to_vec();
        b.extend(self.read.offset.to_le_bytes());
        let tmp = self.dir.join("read.tmp");
        fs::write(&tmp, b)?;
        fs::rename(tmp, self.dir.join("read"))
    }

    fn len(&self, seg: u64) -> u64 {
        self.segments
            .iter()
            .find(|(s, _)| *s == seg)
            .map_or(0, |(_, len)| *len)
    }
}

/// Creates `dir` if needed and locks the file `lock` in it, without waiting.
// ponytail: the same few lines as `vajradb::lock`, copied: this crate does not depend on
// the `vajradb` library.
fn lock(dir: &Path) -> io::Result<File> {
    fs::create_dir_all(dir)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            format!(
                "{}: another process holds this directory (its lock file is locked)",
                dir.display()
            ),
        )),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

fn segment(dir: &Path, n: u64) -> PathBuf {
    dir.join(format!("{n:020}.seg"))
}

/// The readings of the record at `at` in `bytes`, and where the next one starts; `None` at the
/// end or at a record that is short or fails its checksum.
fn record(bytes: &[u8], at: usize) -> Option<(Vec<Reading>, usize)> {
    let header = bytes.get(at..at + HEADER)?;
    let len = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
    let sum = u64::from_le_bytes(header[4..].try_into().unwrap());
    let payload = bytes.get(at + HEADER..at + HEADER + len)?;
    if XxHash64::oneshot(0, payload) != sum {
        return None;
    }
    Some((decode(payload)?, at + HEADER + len))
}

/// The next record from `f` and its size in bytes; `None` at the end or at a damaged record.
fn next(f: &mut impl Read) -> io::Result<Option<(Vec<Reading>, u64)>> {
    let mut header = [0; HEADER];
    if let Err(e) = f.read_exact(&mut header) {
        return if e.kind() == io::ErrorKind::UnexpectedEof {
            Ok(None)
        } else {
            Err(e)
        };
    }
    let len = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
    let mut bytes = header.to_vec();
    bytes.resize(HEADER + len, 0);
    if let Err(e) = f.read_exact(&mut bytes[HEADER..]) {
        return if e.kind() == io::ErrorKind::UnexpectedEof {
            Ok(None)
        } else {
            Err(e)
        };
    }
    Ok(record(&bytes, 0).map(|(r, size)| (r, size as u64)))
}

fn decode(mut p: &[u8]) -> Option<Vec<Reading>> {
    let mut take = |n: usize| -> Option<&[u8]> {
        let (head, rest) = p.split_at_checked(n)?;
        p = rest;
        Some(head)
    };
    let mut readings = vec![];
    while let Some(len) = take(4) {
        let len = u32::from_le_bytes(len.try_into().unwrap()) as usize;
        let tag = String::from_utf8(take(len)?.to_vec()).ok()?;
        let t = i64::from_le_bytes(take(8)?.try_into().unwrap());
        let v = f64::from_le_bytes(take(8)?.try_into().unwrap());
        let q = u32::from_le_bytes(take(4)?.try_into().unwrap());
        readings.push(Reading { tag, t, v, q });
    }
    Some(readings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("vajradb-connect-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn readings(from: i64, n: i64) -> Vec<Reading> {
        (from..from + n)
            .map(|i| Reading {
                tag: format!("tag/{}", i % 3),
                t: i,
                v: i as f64 * 0.1,
                q: (i % 2) as u32,
            })
            .collect()
    }

    /// Takes everything left, `n` readings at a time, acking each.
    fn drain(b: &mut Buffer, n: usize) -> Vec<Reading> {
        let mut all = vec![];
        loop {
            let (r, mark) = b.peek(n).unwrap();
            if r.is_empty() {
                return all;
            }
            all.extend(r);
            b.ack(mark).unwrap();
        }
    }

    #[test]
    fn readings_come_back_in_order_until_acked() {
        let dir = temp_dir("order");
        let mut b = Buffer::open(&dir, 1 << 20).unwrap();
        for i in 0..10 {
            assert!(b.append(&readings(i * 5, 5)).unwrap());
        }
        b.sync().unwrap();
        // Whole records: asking for 7 gives two records of 5.
        let (first, mark) = b.peek(7).unwrap();
        assert_eq!(first, readings(0, 10));
        assert_eq!(b.peek(7).unwrap().0, first, "not acked: read again");
        b.ack(mark).unwrap();
        assert_eq!(drain(&mut b, 7), readings(10, 40));
        assert_eq!(b.peek(7).unwrap().0, vec![]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_reopened_buffer_resumes_where_the_server_left_off() {
        let dir = temp_dir("reopen");
        let mut b = Buffer::open(&dir, 1 << 20).unwrap();
        for i in 0..4 {
            b.append(&readings(i * 10, 10)).unwrap();
        }
        b.sync().unwrap();
        let (_, mark) = b.peek(15).unwrap();
        b.ack(mark).unwrap();
        drop(b);
        let mut b = Buffer::open(&dir, 1 << 20).unwrap();
        b.append(&readings(40, 10)).unwrap();
        assert_eq!(drain(&mut b, 100), readings(20, 30));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_torn_record_is_cut_off_and_appending_goes_on() {
        let dir = temp_dir("torn");
        let mut b = Buffer::open(&dir, 1 << 20).unwrap();
        b.append(&readings(0, 10)).unwrap();
        b.append(&readings(10, 10)).unwrap();
        b.sync().unwrap();
        drop(b);
        // Cut the last record short, as a crash mid-append would.
        let path = segment(&dir, 1);
        let len = fs::metadata(&path).unwrap().len();
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(len - 5)
            .unwrap();
        let mut b = Buffer::open(&dir, 1 << 20).unwrap();
        b.append(&readings(20, 10)).unwrap();
        let mut want = readings(0, 10);
        want.extend(readings(20, 10));
        assert_eq!(drain(&mut b, 100), want);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn segments_roll_and_are_deleted_once_taken() {
        let dir = temp_dir("segments");
        // Segments of a quarter of 40 kB: each 100-reading record is about 3 kB.
        let mut b = Buffer::open(&dir, 40_000).unwrap();
        for i in 0..8 {
            assert!(b.append(&readings(i * 100, 100)).unwrap());
        }
        let segs = || fs::read_dir(&dir).unwrap().count() - 2; // Less the read and lock files.
        assert!(b.segments.len() > 2, "{:?}", b.segments);
        // Drained across a reopen, in order.
        let (r, mark) = b.peek(350).unwrap();
        assert_eq!(r, readings(0, 400));
        b.ack(mark).unwrap();
        drop(b);
        let mut b = Buffer::open(&dir, 40_000).unwrap();
        assert_eq!(drain(&mut b, 150), readings(400, 400));
        assert_eq!(segs(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_full_buffer_refuses_readings_until_some_are_taken() {
        let dir = temp_dir("full");
        let mut b = Buffer::open(&dir, 10_000).unwrap();
        let mut appended = 0;
        while b.append(&readings(appended, 10)).unwrap() {
            appended += 10;
        }
        assert!(appended > 0 && b.bytes() <= 10_000);
        assert!(!b.append(&readings(appended, 10)).unwrap(), "still full");
        // Taking the oldest segments frees room.
        let (_, mark) = b.peek(appended as usize / 2).unwrap();
        b.ack(mark).unwrap();
        assert!(b.append(&readings(appended, 10)).unwrap());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unread_readings_and_the_oldest_time_are_known_across_a_reopen() {
        let dir = temp_dir("unread");
        let mut b = Buffer::open(&dir, 40_000).unwrap();
        assert_eq!((b.unread(), b.oldest().unwrap()), (0, None));
        for i in 0..8 {
            b.append(&readings(i * 100, 100)).unwrap();
        }
        assert_eq!((b.unread(), b.oldest().unwrap()), (800, Some(0)));
        let (_, mark) = b.peek(250).unwrap();
        b.ack(mark).unwrap();
        assert_eq!((b.unread(), b.oldest().unwrap()), (500, Some(300)));
        drop(b);
        let mut b = Buffer::open(&dir, 40_000).unwrap();
        assert_eq!((b.unread(), b.oldest().unwrap()), (500, Some(300)));
        drain(&mut b, 150);
        assert_eq!((b.unread(), b.oldest().unwrap()), (0, None));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_second_open_is_refused_until_the_first_is_closed() {
        let dir = temp_dir("lock");
        let b = Buffer::open(&dir, 1 << 20).unwrap();
        let e = Buffer::open(&dir, 1 << 20).err().unwrap();
        assert!(
            e.to_string().contains(&*dir.to_string_lossy()) && e.to_string().contains("another"),
            "{e}"
        );
        drop(b);
        Buffer::open(&dir, 1 << 20).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
