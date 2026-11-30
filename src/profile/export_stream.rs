//! An export written record by record as the records are given
//! ([`Exporter::stream`]).
//!
//! The whole export folds the dataset's records as drafts, writes them as
//! text, reads that text back as a dataset and writes it
//! ([`Exporter::write`]). When each fold of the profile changes a record
//! reading that record alone ([`Exporter::streams`]), each record goes
//! through the same steps on its own ([`Folder`]): folded as a draft,
//! written as the text the whole export writes of it, at the same lines,
//! read back as the record of a dataset of its own, then written by a
//! [`GedcomStreamWriter`] that a survey of the records folded so made
//! write what the whole export writes ([`StreamSurvey`]). What the folds
//! did is kept by kind and step, and reported as the whole export reports
//! it.

use std::io;

use crate::GedcomVersion;
use crate::model::read::read_records_as_written;
use crate::model::{Dataset, RecordRef};
use crate::writer::{GedcomStreamWriter, StreamSurvey, WriteError};

use super::export::{Counter, ExportReport, Exporter, Limits, StreamFolds, drafts_of};
use super::util::{child, child_text};

/// Folds records one at a time as an export does ([`Exporter::stream`]).
pub(super) struct Folder {
    exporter: Exporter,
    /// The version the folded header declares, which the text of the
    /// records is read in.
    declared: Box<str>,
    /// The line of the folded text the next record starts at.
    line: u32,
    /// What the folds did and the importer's limits, when kept.
    folds: Option<(StreamFolds, Limits<'static>)>,
}

impl Folder {
    /// A folder for `exporter`, and the header of `front` folded, as a
    /// dataset; with `report`, what the folds did is kept.
    pub(super) fn new(exporter: Exporter, front: &Dataset, report: bool) -> (Self, Dataset) {
        let mut folds = StreamFolds::default();
        let mut limits = exporter.limits();
        let mut text = String::new();
        let mut version = GedcomVersion::V5_5_1;
        let mut declared = String::from(version.as_str());
        let head = front.header_ref().map(RecordRef::Header);
        for mut draft in drafts_of(front, head.into_iter()) {
            exporter.fold_alone(&mut draft, true, front.read_source.as_deref(), &mut folds);
            if let Some(v) = child(&draft, "GEDC").and_then(|g| child_text(g, "VERS")) {
                declared = v.to_string();
                version = GedcomVersion::from_version_str(v);
            }
            limits.record(&draft);
            draft.write_gedcom(&mut text, 0, version);
        }
        let line = lines(&text).saturating_add(1);
        let typed = Dataset::parse_as_written(text);
        let folds = report.then_some((folds, limits));
        let this = Self {
            exporter,
            declared: declared.into(),
            line,
            folds,
        };
        (this, typed)
    }

    /// `record` folded, as the record of a dataset of its own (none when
    /// a fold leaves it out).
    pub(super) fn fold(&mut self, record: RecordRef<'_>) -> Dataset {
        let mut text = String::new();
        let version = GedcomVersion::from_version_str(&self.declared);
        let mut scratch = StreamFolds::default();
        for mut draft in drafts_of(record.dataset(), std::iter::once(record)) {
            let (folds, limits) = match &mut self.folds {
                Some((folds, limits)) => (folds, Some(limits)),
                None => (&mut scratch, None),
            };
            self.exporter.fold_alone(&mut draft, false, None, folds);
            if let Some(limits) = limits {
                limits.record(&draft);
            }
            draft.write_gedcom(&mut text, 0, version);
        }
        let line = self.line;
        self.line = line.saturating_add(lines(&text));
        read_records_as_written(text, &self.declared, line)
    }
}

/// The number of lines of `text`, each ended by a line feed.
fn lines(text: &str) -> u32 {
    u32::try_from(text.bytes().filter(|&b| b == b'\n').count()).unwrap_or(u32::MAX)
}

/// An export written record by record ([`Exporter::stream`]).
///
/// ```rust
/// use oxidged::profile::Exporter;
/// use oxidged::Dataset;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let data = Dataset::parse(
///     "0 HEAD\n1 GEDC\n2 VERS 5.5.1\n1 SUBM @U1@\n0 @U1@ SUBM\n1 NAME Ann\n\
///      0 @I1@ INDI\n1 NAME Ann /Example/\n1 RESI\n2 ADDR 1 Example Street\n0 TRLR\n",
/// );
/// let exporter = Exporter::named("familysearch").unwrap();
/// // The records but the header, twice: surveyed, then written.
/// let records = || data.records().skip(1);
/// let Some(mut survey) = exporter.survey(&data) else {
///     unreachable!("FamilySearch's export streams");
/// };
/// records().for_each(|r| survey.add(r));
/// let mut stream = exporter.stream(Vec::new(), &data, survey)?;
/// for record in records() {
///     stream.write_record(record)?;
/// }
/// let (bytes, report) = stream.finish()?;
/// let mut whole = Vec::new();
/// assert_eq!(report, exporter.write(&mut whole, &data)?);
/// assert_eq!(bytes, whole);
/// # Ok(())
/// # }
/// ```
pub struct ExportStream<W: io::Write> {
    exporter: Exporter,
    folder: Folder,
    writer: GedcomStreamWriter<Counter<W>>,
}

impl<W: io::Write> std::fmt::Debug for ExportStream<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportStream")
            .field("profile", &self.exporter.profile().id())
            .finish_non_exhaustive()
    }
}

impl<W: io::Write> ExportStream<W> {
    /// Writes the header of `front`, folded, to `writer`
    /// ([`Exporter::stream`]).
    pub(super) fn start(
        exporter: &Exporter,
        writer: W,
        front: &Dataset,
        survey: StreamSurvey,
    ) -> Result<Self, WriteError> {
        let (folder, typed) = Folder::new(exporter.clone(), front, true);
        let counter = Counter {
            inner: writer,
            bytes: 0,
        };
        let writer = GedcomStreamWriter::surveyed(counter, &typed, survey)?;
        Ok(Self {
            exporter: exporter.clone(),
            folder,
            writer,
        })
    }

    /// Writes `record` for the importer: folded, then repaired for the
    /// version as [`GedcomStreamWriter::write_record`] writes it.
    ///
    /// # Errors
    ///
    /// As [`GedcomStreamWriter::write_record`].
    pub fn write_record(&mut self, record: RecordRef<'_>) -> Result<(), WriteError> {
        let folded = self.folder.fold(record);
        for r in folded.records() {
            self.writer.write_record(r)?;
        }
        Ok(())
    }

    /// Writes the trailer and flushes the writer: the writer, and what the
    /// export did, as [`Exporter::write`] reports it.
    ///
    /// # Errors
    ///
    /// As [`GedcomStreamWriter::finish`].
    pub fn finish(self) -> Result<(W, ExportReport), WriteError> {
        let (counter, written) = self.writer.finish()?;
        let mut report = ExportReport::default();
        if let Some((folds, limits)) = self.folder.folds {
            report.folds = self.exporter.stream_folds(folds);
            limits.done(&mut report);
        }
        report.repairs = written.repairs;
        self.exporter.size_limit(counter.bytes, &mut report);
        Ok((counter.inner, report))
    }
}
