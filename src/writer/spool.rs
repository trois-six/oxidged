//! What a surveyed [`GedcomStreamWriter`](super::GedcomStreamWriter) holds
//! back: the records it writes once the records of their type are written
//! ([`Spool`]), and the output written before its header ([`Body`]); each
//! kept in memory up to [`MEMORY`] bytes, then in a temporary file.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::tree::{Payload, Structure, Tag, Xref};

/// The most bytes of encoded records held in memory before they go to the
/// temporary file.
pub(crate) const MEMORY: usize = 8 << 20;

/// What a record held back is, which says how it is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A record a conversion took out of another (a multimedia record of
    /// an inline `OBJE`, a source record of a citation in words), to
    /// repair as any record.
    Added,
    /// A `NOTE` record moved out of a 5.5.1 record over 32K, repaired
    /// already.
    Note,
}

/// A record held back.
pub(crate) struct Held {
    /// Its rank in the typed model's order (`record_rank`): it is written
    /// before the first record of a later rank.
    pub(crate) rank: u8,
    pub(crate) kind: Kind,
    /// The identifier it is written with.
    pub(crate) xref: Option<String>,
    /// Where its encoding is: in memory or in the file, at this offset.
    at: u64,
    len: usize,
    in_file: bool,
}

/// The records held back, in the order they came.
#[derive(Default)]
pub(crate) struct Spool {
    held: Vec<Held>,
    memory: Vec<u8>,
    file: Option<SpoolFile>,
}

/// The temporary file of a [`Spool`], removed when dropped.
struct SpoolFile {
    file: File,
    path: PathBuf,
    len: u64,
}

impl Drop for SpoolFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl SpoolFile {
    /// A new file in the system's temporary directory.
    fn create() -> io::Result<Self> {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        loop {
            let n = COUNT.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(
                "oxidged-stream-{}-{nanos}-{n}.spool",
                std::process::id()
            ));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => return Ok(Self { file, path, len: 0 }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }
}

impl Spool {
    /// Holds back `record` of `kind`, written with the identifier `xref`
    /// before the first record of a rank after `rank`.
    pub(crate) fn push(
        &mut self,
        rank: u8,
        kind: Kind,
        xref: Option<String>,
        record: &Structure,
    ) -> io::Result<()> {
        let at = self.memory.len();
        encode(record, &mut self.memory);
        self.held.push(Held {
            rank,
            kind,
            xref,
            at: at as u64,
            len: self.memory.len() - at,
            in_file: false,
        });
        if self.memory.len() > MEMORY {
            self.spill()?;
        }
        Ok(())
    }

    /// Moves the records held in memory to the file.
    fn spill(&mut self) -> io::Result<()> {
        if self.file.is_none() {
            self.file = Some(SpoolFile::create()?);
        }
        let Some(f) = &mut self.file else {
            return Ok(());
        };
        f.file.seek(SeekFrom::Start(f.len))?;
        f.file.write_all(&self.memory)?;
        for h in self.held.iter_mut().filter(|h| !h.in_file) {
            h.at += f.len;
            h.in_file = true;
        }
        f.len += self.memory.len() as u64;
        self.memory.clear();
        Ok(())
    }

    /// Whether no record is held.
    pub(crate) fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    /// The records of a rank before `rank`, by rank, in the order they came
    /// within a rank: no longer held, but readable ([`Spool::read`]) until
    /// [`Spool::settle`].
    pub(crate) fn take_below(&mut self, rank: u8) -> Vec<Held> {
        if !self.held.iter().any(|h| h.rank < rank) {
            return Vec::new();
        }
        let (mut ready, kept): (Vec<Held>, Vec<Held>) = std::mem::take(&mut self.held)
            .into_iter()
            .partition(|h| h.rank < rank);
        self.held = kept;
        ready.sort_by_key(|h| h.rank);
        ready
    }

    /// The record `held` holds.
    pub(crate) fn read(&mut self, held: &Held) -> io::Result<Structure> {
        let mut buf;
        let bytes = if held.in_file {
            let f = self
                .file
                .as_mut()
                .ok_or_else(|| io::Error::other("spool file gone"))?;
            f.file.seek(SeekFrom::Start(held.at))?;
            buf = vec![0; held.len];
            f.file.read_exact(&mut buf)?;
            &buf[..]
        } else {
            let at = usize::try_from(held.at).unwrap_or(usize::MAX);
            self.memory
                .get(at..at.saturating_add(held.len))
                .ok_or_else(|| io::Error::other("spooled record out of range"))?
        };
        decode(bytes).ok_or_else(|| io::Error::other("spooled record unreadable"))
    }

    /// Frees the room of the records taken when none is held any more.
    pub(crate) fn settle(&mut self) -> io::Result<()> {
        if self.held.is_empty() {
            self.memory.clear();
            if let Some(f) = &mut self.file {
                f.file.set_len(0)?;
                f.len = 0;
            }
        }
        Ok(())
    }
}

/// Output held back until what goes before it is written: in memory up to
/// [`MEMORY`] bytes, then appended to a temporary file.
#[derive(Default)]
pub(crate) struct Body {
    memory: Vec<u8>,
    file: Option<SpoolFile>,
}

impl io::Write for Body {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.memory.extend_from_slice(buf);
        if self.memory.len() > MEMORY {
            if self.file.is_none() {
                self.file = Some(SpoolFile::create()?);
            }
            if let Some(f) = &mut self.file {
                f.file.write_all(&self.memory)?;
                f.len += self.memory.len() as u64;
            }
            self.memory.clear();
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Body {
    /// Writes what is held to `out`, in order; the file is removed.
    pub(crate) fn copy_to(mut self, out: &mut dyn Write) -> io::Result<()> {
        if let Some(f) = &mut self.file {
            f.file.seek(SeekFrom::Start(0))?;
            let mut held = (&mut f.file).take(f.len);
            io::copy(&mut held, out)?;
        }
        out.write_all(&self.memory)
    }
}

/// The payload kinds of the encoding.
const NONE: u8 = 0;
const POINTER: u8 = 1;
const TEXT: u8 = 2;
/// The length of an absent identifier.
const ABSENT: u32 = u32::MAX;

fn put_u32(out: &mut Vec<u8>, n: u32) {
    out.extend_from_slice(&n.to_le_bytes());
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_u32(out, u32::try_from(s.len()).unwrap_or(u32::MAX));
    out.extend_from_slice(s.as_bytes());
}

/// Appends `root` to `out`: each structure in preorder, its level, line,
/// tag, identifier and payload.
fn encode(root: &Structure, out: &mut Vec<u8>) {
    let mut stack = vec![(0_u32, root)];
    while let Some((level, s)) = stack.pop() {
        put_u32(out, level);
        put_u32(out, s.line);
        put_str(out, s.tag.as_str());
        match &s.xref {
            Some(x) => put_str(out, x.as_str()),
            None => put_u32(out, ABSENT),
        }
        match &s.payload {
            Payload::None => out.push(NONE),
            Payload::Pointer(p) => {
                out.push(POINTER);
                put_str(out, p.as_str());
            }
            Payload::Text(t) => {
                out.push(TEXT);
                put_str(out, t);
            }
        }
        stack.extend(s.substructures.iter().rev().map(|c| (level + 1, c)));
    }
}

/// Reads what [`encode`] wrote.
struct Reader<'b>(&'b [u8]);

impl<'b> Reader<'b> {
    fn u32(&mut self) -> Option<u32> {
        let (n, rest) = self.0.split_first_chunk::<4>()?;
        self.0 = rest;
        Some(u32::from_le_bytes(*n))
    }

    fn byte(&mut self) -> Option<u8> {
        let (b, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(*b)
    }

    fn bytes(&mut self, len: u32) -> Option<&'b str> {
        let len = usize::try_from(len).ok()?;
        if len > self.0.len() {
            return None;
        }
        let (s, rest) = self.0.split_at(len);
        self.0 = rest;
        std::str::from_utf8(s).ok()
    }

    fn str(&mut self) -> Option<&'b str> {
        let len = self.u32()?;
        self.bytes(len)
    }
}

/// The structure [`encode`] wrote into `bytes`.
fn decode(bytes: &[u8]) -> Option<Structure> {
    let mut r = Reader(bytes);
    // The structures open, by level.
    let mut open: Vec<Structure> = Vec::new();
    while !r.0.is_empty() {
        let level = usize::try_from(r.u32()?).ok()?;
        let line = r.u32()?;
        let tag = r.str()?;
        let xref = match r.u32()? {
            ABSENT => None,
            len => Some(Xref::new(r.bytes(len)?)),
        };
        let payload = match r.byte()? {
            NONE => Payload::None,
            POINTER => Payload::Pointer(Xref::new(r.str()?)),
            TEXT => Payload::Text(r.str()?.into()),
            _ => return None,
        };
        if level > open.len() || (level == 0 && !open.is_empty()) {
            return None;
        }
        while open.len() > level {
            let done = open.pop()?;
            open.last_mut()?.substructures.push(done);
        }
        open.push(Structure {
            tag: Tag::new(tag),
            xref,
            payload,
            substructures: Vec::new(),
            line,
        });
    }
    while open.len() > 1 {
        let done = open.pop()?;
        open.last_mut()?.substructures.push(done);
    }
    open.pop()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(n: usize) -> Structure {
        let mut s = Structure::new("SOUR");
        s.xref = Some(Xref::new(format!("@S{n}@")));
        s.line = 7;
        let mut note = Structure::new("NOTE");
        note.payload = Payload::Text(format!("A register {n}\nline two").into());
        let mut deep = Structure::new("_X");
        deep.payload = Payload::Pointer(Xref::new("@I1@"));
        note.substructures.push(deep);
        s.substructures.push(note);
        s.substructures.push(Structure::new("TITL"));
        s
    }

    #[test]
    fn a_body_comes_back_whole_from_memory_and_file() {
        let mut body = Body::default();
        let line = b"0 @I1@ INDI\n1 NAME Ann /Example/\n";
        let n = MEMORY / line.len() + 10;
        for _ in 0..n {
            body.write_all(line).unwrap();
        }
        assert!(body.file.is_some());
        let mut out = Vec::new();
        body.copy_to(&mut out).unwrap();
        assert_eq!(out.len(), n * line.len());
        assert!(out.chunks(line.len()).all(|c| c == line));
    }

    #[test]
    fn records_come_back_as_they_went() {
        let s = sample(1);
        let mut bytes = Vec::new();
        encode(&s, &mut bytes);
        assert_eq!(decode(&bytes), Some(s));
    }

    #[test]
    fn records_come_back_by_rank_from_memory_and_file() {
        let mut spool = Spool::default();
        spool.push(8, Kind::Added, None, &sample(1)).unwrap();
        spool
            .push(6, Kind::Added, Some("@S2@".into()), &sample(2))
            .unwrap();
        spool.spill().unwrap();
        spool.push(6, Kind::Note, None, &sample(3)).unwrap();
        let ready = spool.take_below(7);
        assert_eq!(ready.len(), 2);
        assert_eq!(spool.read(&ready[0]).unwrap(), sample(2));
        assert_eq!(ready[0].xref.as_deref(), Some("@S2@"));
        assert_eq!(spool.read(&ready[1]).unwrap(), sample(3));
        spool.settle().unwrap();
        let last = spool.take_below(u8::MAX);
        assert_eq!(spool.read(&last[0]).unwrap(), sample(1));
        spool.settle().unwrap();
        assert!(spool.is_empty());
    }
}
