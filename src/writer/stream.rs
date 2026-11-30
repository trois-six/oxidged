//! Writing a file one record at a time: [`GedcomStreamWriter`], and the
//! survey of its records that makes it write what [`GedcomWriter`] writes
//! ([`StreamSurvey`]).

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io;
use std::rc::Rc;

use super::emit::{LineSink, candidate_xref, is_valid_pointer, new_xref};
use super::head;
use super::spool::{self, Spool};
use super::xref::{XrefIndex, numbered_xref};
use super::{
    Credentials, Emitter, GedcomWriter, Pointers, Repair, RepairKind, RepairPolicy, WriteError,
    WriteReport, WriterConfig, drop_credentials, holds_credentials, map_pointers, put_flat,
    put_record, put_structure, record_prefix,
};
use crate::convert::{Converter, Entry, Fate, Fresh, Out, Watch, built_structure};
use crate::model::driver::{ToNodes, WriteCx};
use crate::model::write::Built;
use crate::model::{Dataset, Header};
use crate::model::{RecordRef, Store};
use crate::spec::conform::IdTypes;
use crate::spec::conform::streamed::{Known, Outcome, Streamed, Typer};
use crate::spec::conform::{Build, FieldOrder, model_order, record_rank};
use crate::spec::schema::StructId;
use crate::spec::xref_error;
use crate::tree::{Flat, Node, PayloadRef, Structure, Tag, Xref};
use crate::version::{GedcomVersion, VersionRules, XrefGrammar};

/// The identifier of the stub submitter a 5.5.1 header without one points
/// to.
const STUB: &str = "@U1@";

/// Writes GEDCOM records one at a time, with memory bounded by one record.
///
/// [`GedcomStreamWriter`] writes the header, then each record as it is
/// given, then the trailer, with the conformance repair and the line
/// emitter of [`GedcomWriter`]: every line it writes follows the
/// version's grammar, and every record the version's structure rules. It
/// keeps one record and a block of output at a time, and the identifiers
/// of the records it wrote (16 bytes each for nearly all), so that they
/// stay unique.
///
/// # Surveyed: what [`GedcomWriter`] writes
///
/// Started with [`surveyed`](Self::surveyed) and the [`StreamSurvey`] of
/// the records to come, and given those records in the same order, the
/// order [`Dataset::records`] yields them, it writes the bytes
/// [`GedcomWriter::write`] writes of the dataset they are the records of,
/// and returns the same report. The survey tells it, before the header,
/// what the records to come would change: their identifiers and the
/// types of the records they name (renames, dangling pointers, the
/// identifiers of the records it adds), the first submitter the header
/// points to, and the extension tags of known meaning a conversion to 7.x
/// declares in `HEAD.SCHMA`. The records that [`GedcomWriter`] places
/// after the records of their type — those a conversion takes out of
/// another (multimedia records of inline `OBJE`, source records of `SOUR`
/// citations in words) and the notes moved out of a 5.5.1 record over
/// 32K — are held back until a record of a later type comes, then
/// written: in memory up to 8 MiB of them, beyond that in a temporary
/// file of the system's temporary directory, removed once written.
///
/// Its memory is then bounded by one record, the survey's identifiers
/// (each identifier of the records and their pointers once, about 100
/// bytes each), and the records held back (8 MiB, and about 48 bytes for
/// each one held in the file). What stays apart from [`GedcomWriter`]:
///
/// - a structure that a repair relocates under a `HEAD.SCHMA` declaration
///   (7.x) becomes a plain extension structure, the header being written;
/// - the notes moved out of a 5.5.1 source, repository or multimedia
///   record over 32K, or out of an extension record, which
///   [`GedcomWriter`] places with the notes, before those records, are
///   written after the records of their type; and when a standard
///   `NOTE` record without an identifier comes before a 5.5.1 record over
///   32K, the identifiers of the notes moved out of it differ;
/// - a dataset whose producer's conventions are interpreted when it is
///   written in 7.x ([`Dataset::producer`], [`crate::profile`]) is written
///   without that interpretation;
/// - when [`GedcomWriter`] repairs the dataset as a whole (it leaves
///   credentials out ([`Credentials`]), its header needs a repair, a 5.5.1
///   record is over 32K) and a repair takes out the only pointer holding
///   an identifier (a pointer to no record), the identifiers it then makes
///   (a stub submitter's, a record's without one, a moved note's) may be
///   that one, which the streaming writer leaves alone.
///
/// # Not surveyed
///
/// Records are written in the order they are given; [`GedcomWriter`]
/// writes a [`Dataset`] by record type. Given the records of a dataset in
/// the order [`Dataset::records`] yields them, the output is the one
/// [`GedcomWriter`] writes, except where knowing the records to come would
/// change it:
///
/// - **Identifiers.** A record identifier valid in the version and not
///   written yet is kept. An invalid one is written as the valid form
///   [`GedcomWriter`] gives it first (`@i1@` as `@I1@` in 7.x), with a
///   `_2`, `_3`… suffix when that form is taken, and so is a repeated
///   one; a standard record without one gets the first free `@I1@`,
///   `@F1@`…. Free means: not written yet, and not used in the store the
///   record comes with (a dataset's has every identifier of the dataset,
///   a [`StreamedRecord`](crate::StreamedRecord)'s those of the record),
///   as a record's or a pointer's. A later record holding that identifier
///   is then renamed, where [`GedcomWriter`], knowing every identifier
///   first, renames the earlier one.
/// - **Pointers.** A pointer is written as it is when it is valid, and in
///   the valid form of its identifier otherwise (the form a record with
///   that identifier gets, when no suffix was needed): pointers keep
///   naming the records they named. A pointer is taken to name a record
///   of the type its structure points to — that record may come later —
///   so a dangling pointer, or one to a record of another type, is not
///   repaired.
/// - **Header.** The header is written first, completed for the version:
///   a 5.5.1 header without `SUBM` points to a stub submitter `@U1@`,
///   written right after it ([`GedcomWriter`] points to the first
///   submitter of the dataset, when there is one). A structure that a
///   repair relocates in 7.x becomes a plain extension structure, the
///   header being written, where [`GedcomWriter`] declares its tag in
///   `HEAD.SCHMA`.
/// - **Large records.** The notes moved out of a 5.5.1 record over 32K
///   go to `NOTE` records written right after it.
/// - **Conversion.** Records of the other version family (5.5.1 written
///   as 7.x, or back) are converted as [`GedcomWriter`] converts them
///   ([`crate::convert`]), each found to need it as it is written. The
///   header, written first, cannot know which extension tags of known
///   meaning the records will use: converted to 7.x, it declares them all
///   in `HEAD.SCHMA` (at most nine `TAG` lines). The records a conversion
///   takes out of another (multimedia records of inline `OBJE`, source
///   records of `SOUR` citations in words) are written right after it,
///   with identifiers not written yet ([`GedcomWriter`] writes them after
///   the records of their type). A 5.5.1 record named `@VOID@` takes
///   another identifier, as do the pointers to it written after it; those
///   written before it stay `@VOID@`, which in 7.x names nothing.
///
/// Either way, a record that a repair or a conversion makes an extension
/// record is kept until the end and written before the trailer, where
/// [`GedcomWriter`] writes it too: such records (rare: a record type the
/// version does not have, a record that cannot be repaired otherwise, a
/// 5.5.1 submission kept in 7.x) are the only ones held, with those a
/// survey holds back.
///
/// Under [`RepairPolicy::Error`], the first repair is an error as soon as
/// it is found; what was written before stays written.
///
/// # Example
///
/// ```rust
/// use oxidged::{GedcomStreamParser, GedcomStreamWriter, GedcomVersion, WriterConfig};
/// use oxidged::model::RecordRef;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let file: &[u8] = b"0 HEAD\n1 GEDC\n2 VERS 5.5.1\n1 SUBM @U1@\n0 @U1@ SUBM\n1 NAME Ann\n0 @I1@ INDI\n1 NAME Ann /Example/\n0 TRLR\n";
/// let mut records = GedcomStreamParser::new(file)?;
/// let head = records.next().unwrap()?;
/// let RecordRef::Header(header) = head.record() else { unreachable!() };
/// let config = WriterConfig { version: Some(GedcomVersion::V7_0), ..WriterConfig::default() };
/// let mut writer = GedcomStreamWriter::new(Vec::new(), config, header.header(), &head)?;
/// for record in records {
///     let record = record?;
///     writer.write_record(record.record())?;
/// }
/// let (bytes, report) = writer.finish()?;
/// let text = String::from_utf8(bytes)?;
/// assert!(text.contains("0 @I1@ INDI\n1 NAME Ann /Example/\n"));
/// assert!(text.ends_with("0 TRLR\n"));
/// assert!(report.repairs.is_empty());
/// # Ok(())
/// # }
/// ```
pub struct GedcomStreamWriter<W: io::Write> {
    writer: W,
    policy: RepairPolicy,
    rules: &'static VersionRules,
    /// The output not handed to `writer` yet, at most a block and a record.
    sink: LineSink<'static>,
    conform: Streamed,
    xrefs: StreamXrefs,
    /// The records a repair made extension records, with the identifiers
    /// they are written with: written last, as [`GedcomWriter`] writes
    /// them.
    held: Vec<(Structure, Option<String>)>,
    /// The conversion of records of the other version family.
    convert: Option<StreamConversion>,
    /// The records the conversion made extension records, with their
    /// identifiers: repaired and written last, as [`GedcomWriter`] writes
    /// them.
    held_converted: Vec<(Structure, Option<String>)>,
    /// Whether credentials are written ([`Credentials`]).
    credentials: Credentials,
    /// What a survey told of the records to come, when one did.
    survey: Option<Surveyed>,
}

/// The identifiers the records use, as a record's or a pointer's: a new
/// identifier is none of them.
enum Uses<'r> {
    /// Those of the store the record comes with.
    Store(&'r Store),
    /// Those a survey found ([`Surveyed::used`]).
    Surveyed(Rc<XrefIndex<'static, ()>>),
}

impl Uses<'_> {
    fn has(&self, xref: &str) -> bool {
        match self {
            Uses::Store(store) => store.find_xref(xref).is_some(),
            Uses::Surveyed(used) => used.contains_key(xref),
        }
    }
}

/// The conversion of the records a [`GedcomStreamWriter`] writes, when they
/// are of the other version family than the output ([`crate::convert`]).
struct StreamConversion {
    conv: Converter,
    /// What it looks for in the records written as they are.
    watch: Rc<Watch>,
    order: &'static FieldOrder,
    target: GedcomVersion,
}

impl<W: io::Write> std::fmt::Debug for GedcomStreamWriter<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GedcomStreamWriter")
            .field("version", &self.rules.version())
            .field("surveyed", &self.survey.is_some())
            .finish_non_exhaustive()
    }
}

/// What a [`StreamSurvey`] told a [`GedcomStreamWriter`] of the records to
/// come, as the writer uses it.
struct Surveyed {
    /// The identifier each record given is written with when it is not its
    /// own (renamed, or given to a record without one), by the record's
    /// rank among the records given, from 1.
    names: HashMap<u64, Box<str>>,
    /// The identifiers of the records the conversion adds, by prefix, in
    /// the order it asks for them.
    fresh: HashMap<Box<str>, VecDeque<Box<str>>>,
    /// Every identifier the records use, as a record's or a pointer's, and
    /// every one made before the first record: what a new identifier is
    /// none of.
    used: Rc<XrefIndex<'static, ()>>,
    /// The records given so far, and the records surveyed.
    given: u64,
    expected: u64,
    /// The records held back until the records of their type are written.
    spool: Spool,
    /// The repairs of the notes moved out of 5.5.1 records over 32K, which
    /// the whole pass makes after the others.
    sizes: Vec<Repair>,
}

impl<W: io::Write> GedcomStreamWriter<W> {
    /// Starts writing to `writer` with `config`: writes the header (whose
    /// texts and identifiers resolve against `store`), completed and
    /// repaired for the version. The version is the configured one, else
    /// the one the header declares, else 5.5.1; to write a dataset in its
    /// own version whatever its header declares, start with
    /// [`for_dataset`](Self::for_dataset).
    ///
    /// # Errors
    ///
    /// [`WriteError::Io`] when `writer` fails, [`WriteError::Unencodable`]
    /// when the output encoding cannot represent the header, and
    /// [`WriteError::NonConformant`] on a repair under
    /// [`RepairPolicy::Error`].
    pub fn new<S: AsRef<Store> + ?Sized>(
        writer: W,
        config: WriterConfig,
        header: &Header,
        store: &S,
    ) -> Result<Self, WriteError> {
        let store = store.as_ref();
        let from = header
            .declared_version(store)
            .map_or_else(GedcomVersion::default, |v| {
                GedcomVersion::from_version_str(&v)
            });
        Self::start(writer, config, header, store, from, None)
    }

    /// Starts writing `data` to `writer` with `config`: writes its header
    /// (an empty one when it has none), completed and repaired for the
    /// version, as [`new`](Self::new) does. The version is the configured
    /// one, else the dataset's own ([`Dataset::version`]), the version
    /// [`GedcomWriter`] writes it in. Its records follow, given to
    /// [`write_record`](Self::write_record) but for the header (the first
    /// that [`Dataset::records`] yields, when it has one). A stream read by
    /// a [`GedcomStreamParser`](crate::GedcomStreamParser) starts so with
    /// the [`dataset`](crate::StreamedRecord::dataset) of its header, then
    /// writes the records that follow it.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn for_dataset(
        writer: W,
        mut config: WriterConfig,
        data: &Dataset,
    ) -> Result<Self, WriteError> {
        config.version.get_or_insert(data.version());
        let default = Header::default();
        let header = data.header().unwrap_or(&default);
        Self::start(writer, config, header, data.store(), data.version(), None)
    }

    /// Starts writing to `writer` the records `survey` looked at, after
    /// the header of `front`, with the configuration and the version the
    /// survey was made for ([`StreamSurvey::new`], given the same `front`):
    /// the records follow, given to [`write_record`](Self::write_record)
    /// in the order the survey was given them. The output and the report
    /// are those [`GedcomWriter::write`] gives of the dataset whose records
    /// they are ([`GedcomStreamWriter`] says where they are not).
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn surveyed(writer: W, front: &Dataset, survey: StreamSurvey) -> Result<Self, WriteError> {
        let default = Header::default();
        let header = front.header().unwrap_or(&default);
        let config = survey.config.clone();
        Self::start(
            writer,
            config,
            header,
            front.store(),
            front.version(),
            Some(survey),
        )
    }

    /// [`new`](Self::new), the records being of version `from` (what the
    /// output is converted from, when it is of the other family), with
    /// what `survey` found of them.
    fn start(
        writer: W,
        config: WriterConfig,
        header: &Header,
        store: &Store,
        from: GedcomVersion,
        survey: Option<StreamSurvey>,
    ) -> Result<Self, WriteError> {
        let policy = config.on_nonconformant;
        let credentials = config.credentials;
        let gw = GedcomWriter::with_config(config);
        let rules = gw.config().version.unwrap_or(from).rules();
        let encoding = gw.encoding(rules);
        let mut sink = gw.sink(None, rules, encoding, policy);
        if gw.wants_bom(rules, encoding, false) {
            sink.bom();
        }
        let cx = WriteCx::owned(store, rules.version, true);
        let mut head = header.to_node("HEAD", &cx);
        // What the survey found, the identifiers made before any record.
        let mut plan = survey.map(|s| s.plan(&head));
        let convert =
            Converter::new(from, rules.version, gw.config().conversion, false).map(|mut conv| {
                conv.read_head(&head);
                let known = match &mut plan {
                    Some(plan) => {
                        if let Some(void) = plan.void.take() {
                            conv.rename_void(void);
                        }
                        std::mem::take(&mut plan.known)
                    }
                    // The records to come may use any extension tag of
                    // known meaning: the header declares them all.
                    None => conv.declarable(),
                };
                let order = crate::model::field_order(rules.version);
                if conv.head(&mut head, &known) {
                    model_order(&mut head, rules.version, order);
                }
                StreamConversion {
                    watch: Rc::new(Watch::new(conv.clone())),
                    conv,
                    order,
                    target: rules.version,
                }
            });
        let (submitter, new_stub, known) = match &mut plan {
            Some(plan) => (plan.submitter.clone(), plan.stub, plan.known_ids.take()),
            None => (STUB.to_string(), true, None),
        };
        let mut took = false;
        let mut conform = Streamed::header(rules.version, &mut head, &submitter, &mut took, known);
        let mut xrefs = StreamXrefs::new(rules);
        let survey = plan.map(|plan| {
            // The renames come first, as the whole pass makes them.
            conform.repairs.splice(0..0, plan.repairs);
            xrefs.renamed = plan.renamed;
            Surveyed {
                names: plan.names,
                fresh: plan.fresh,
                used: Rc::new(plan.used),
                given: 0,
                expected: plan.expected,
                spool: Spool::default(),
                sizes: Vec::new(),
            }
        });
        // A stub submitter is written when the header points to one.
        let stubbed = took && new_stub;
        let mut this = Self {
            writer,
            policy,
            rules,
            sink,
            conform,
            xrefs,
            held: Vec::new(),
            convert,
            held_converted: Vec::new(),
            credentials,
            survey,
        };
        this.repairs_since(0)?;
        let stub = stubbed.then(|| {
            if this.survey.is_none() {
                this.xrefs.take(STUB);
            }
            head::stub_submitter(submitter.clone())
        });
        map_pointers(&mut head, &mut this.xrefs);
        let charset = this.sink.charset();
        head::complete(&mut head, rules, charset, None);
        let mut out = Emitter {
            rules,
            sink: &mut this.sink,
        };
        put_structure(&mut out, &head)?;
        if let Some(stub) = stub {
            put_structure(&mut out, &stub)?;
        }
        this.sink.drain_to(&mut this.writer, false)?;
        Ok(this)
    }

    /// Writes `record` (of a [`StreamedRecord`](crate::StreamedRecord), or
    /// of any dataset), repaired for the version when it needs it. A
    /// header is written as a `_HEAD` extension record, a trailer with
    /// content as `_TRLR`; an empty trailer is left out, the writer writing
    /// its own. Surveyed, the records held back of the types before its
    /// own are written first.
    ///
    /// # Errors
    ///
    /// As [`GedcomStreamWriter::new`]; [`WriteError::Io`] too when the
    /// temporary file of the records held back fails.
    pub fn write_record(&mut self, record: RecordRef<'_>) -> Result<(), WriteError> {
        if let Some(s) = &mut self.survey {
            s.given += 1;
            let rank = match record.tag(self.rules.version) {
                // Left out, or written as an extension record.
                "TRLR" => None,
                "HEAD" => Some(record_rank("_HEAD")),
                tag => Some(record_rank(tag)),
            };
            if let Some(rank) = rank {
                self.release(rank)?;
            }
        }
        self.write_one(record)
    }

    /// [`write_record`](Self::write_record) of a record counted already.
    fn write_one(&mut self, record: RecordRef<'_>) -> Result<(), WriteError> {
        let cx = WriteCx::of(record.dataset(), self.rules.version, true);
        let mark = self.conform.repairs.len();
        let credentials = self.credentials == Credentials::LeftOut
            && holds_credentials(record.dataset().store().other_tags());
        match record {
            RecordRef::Header(_) => {
                let mut s = record.to_structure(&cx);
                if credentials {
                    drop_credentials(&mut s);
                }
                s.tag = Tag::new("_HEAD");
                self.conform.repairs.push(Repair::new(
                    0,
                    RepairKind::Header,
                    "a second HEAD written as a _HEAD record",
                ));
                self.repairs_since(mark)?;
                let uses = self.uses(record);
                self.put_owned(&s, &|x| uses.has(x))?;
            }
            RecordRef::Other(n) if n.tag() == "TRLR" => {
                if !record.is_empty() || n.xref().is_some() {
                    let mut s = record.to_structure(&cx);
                    if credentials {
                        drop_credentials(&mut s);
                    }
                    s.tag = Tag::new("_TRLR");
                    s.xref = None;
                    self.conform.repairs.push(Repair::new(
                        0,
                        RepairKind::Header,
                        "a TRLR with content written as a _TRLR record",
                    ));
                    self.repairs_since(mark)?;
                    let uses = self.uses(record);
                    self.put_owned(&s, &|x| uses.has(x))?;
                }
            }
            _ if credentials && self.wrote_without_credentials(record)? => {}
            _ => {
                let own = record.xref().map(|id| cx.store.xref(id));
                let tag = record.tag(self.rules.version);
                let uses = self.uses(record);
                let uses = |x: &str| uses.has(x);
                let xref = self.record_xref(own, tag, &uses)?;
                let mut converts = false;
                let surveyed = self.survey.is_some();
                if let Some(c) = &mut self.convert {
                    if let (false, true, Some(x)) = (surveyed, c.conv.names_void(own), &xref) {
                        // Pointers to it from here on take its name.
                        c.conv.rename_void(x.as_str().into());
                        c.watch = Rc::new(Watch::new(c.conv.clone()));
                    }
                    converts = c.watch.record(tag, own);
                }
                let built = Built::new(record, self.rules.version);
                if !converts {
                    let xrefs = &mut self.xrefs;
                    let outcome = self.conform.record(
                        &built,
                        xref.as_deref().map(|x| Cow::Owned(x.to_string())),
                        &mut self.sink,
                        &mut || xrefs.unique("@N1@", &uses),
                        self.convert.as_ref().map(|c| &c.watch),
                    );
                    self.repairs_since(mark)?;
                    if !matches!(outcome, Outcome::Convert) {
                        self.put_outcome(outcome, xref, tag, mark)?;
                        return self.sink.drain_to(&mut self.writer, false);
                    }
                }
                self.convert_record(&built, xref, tag, &uses)?;
            }
        }
        self.sink.drain_to(&mut self.writer, false)
    }

    /// The identifiers the records use: those the survey found, else
    /// those of the store `record` comes with.
    fn uses<'r>(&self, record: RecordRef<'r>) -> Uses<'r> {
        match &self.survey {
            Some(s) => Uses::Surveyed(Rc::clone(&s.used)),
            None => Uses::Store(record.dataset().store()),
        }
    }

    /// Writes `record` without the credentials it holds
    /// ([`Credentials`]), read again from its text without
    /// them; `false` (nothing written) when it holds none.
    fn wrote_without_credentials(&mut self, record: RecordRef<'_>) -> Result<bool, WriteError> {
        let version = record.dataset().version();
        let mut s = record.to_structure(&WriteCx::of(record.dataset(), version, true));
        if drop_credentials(&mut s) == 0 {
            return Ok(false);
        }
        let mut text = format!("0 HEAD\n1 GEDC\n2 VERS {}\n", version.as_str());
        s.write_gedcom(&mut text, 0, version);
        let without = crate::Dataset::parse(text);
        for r in without.records() {
            if !matches!(r, RecordRef::Header(_)) {
                self.write_one(r)?;
            }
        }
        Ok(true)
    }

    /// Converts `built`, a record tagged `tag` written with the identifier
    /// `xref`, and writes it, then the records the conversion takes out of
    /// it (multimedia and source records): right after it, or, surveyed,
    /// after the records of their type. Their identifiers are none the
    /// records `uses`.
    fn convert_record(
        &mut self,
        built: &Built<'_>,
        xref: Option<String>,
        tag: &str,
        uses: &dyn Fn(&str) -> bool,
    ) -> Result<(), WriteError> {
        let Some(c) = &self.convert else {
            return Ok(());
        };
        let mut s = built_structure(built);
        let mut out = Out::default();
        let fate = if let Some(survey) = &mut self.survey {
            let mut fresh = SurveyFresh {
                fresh: &mut survey.fresh,
                xrefs: &mut self.xrefs,
                uses,
            };
            c.conv.record(&mut s, &mut fresh, &mut out)
        } else {
            let mut fresh = StreamFresh(&mut self.xrefs, uses);
            c.conv.record(&mut s, &mut fresh, &mut out)
        };
        if fate == Fate::Remove {
            return Ok(());
        }
        model_order(&mut s, c.target, c.order);
        let mut added = std::mem::take(&mut out.records);
        for r in &mut added {
            model_order(r, c.target, c.order);
        }
        if !tag.starts_with('_') && s.tag.as_str().starts_with('_') {
            // An extension record now, written last.
            self.held_converted.push((s, xref));
        } else {
            self.put_converted(&s, xref, uses)?;
        }
        for r in &added {
            let xref = r.xref.as_ref().map(|x| x.as_str().to_string());
            match &mut self.survey {
                Some(survey) => {
                    let rank = record_rank(r.tag.as_str());
                    survey.spool.push(rank, spool::Kind::Added, xref, r)?;
                }
                None => self.put_converted(r, xref, uses)?,
            }
        }
        Ok(())
    }

    /// Writes `s`, a record converted, with the identifier `xref`,
    /// repaired as any record; the identifiers of the notes a repair moves
    /// out of it are none the records `uses`.
    fn put_converted(
        &mut self,
        s: &Structure,
        xref: Option<String>,
        uses: &dyn Fn(&str) -> bool,
    ) -> Result<(), WriteError> {
        let mark = self.conform.repairs.len();
        let xrefs = &mut self.xrefs;
        let entry = Entry::<Built<'_>>::Owned(s);
        let outcome = self.conform.record(
            &entry,
            xref.as_deref().map(|x| Cow::Owned(x.to_string())),
            &mut self.sink,
            &mut || xrefs.unique("@N1@", uses),
            None,
        );
        self.repairs_since(mark)?;
        self.put_outcome(outcome, xref, s.tag.as_str(), mark)
    }

    /// Writes a record tagged `tag` as [`Streamed::record`] left it, with
    /// the identifier `xref`; one a repair made an extension record is
    /// held until the end. The notes moved out of it go right after it,
    /// or, surveyed, after the other notes (their repairs, made since
    /// `mark`, after the others).
    fn put_outcome(
        &mut self,
        outcome: Outcome<'_>,
        xref: Option<String>,
        tag: &str,
        mark: usize,
    ) -> Result<(), WriteError> {
        match outcome {
            // At the end of the sink already; a record to convert is
            // converted first, when a conversion is looked for.
            Outcome::Lines | Outcome::Convert => {}
            Outcome::Clean(flat) => {
                if let Some(root) = flat.root() {
                    let mut out = Emitter {
                        rules: self.rules,
                        sink: &mut self.sink,
                    };
                    put_flat(&mut out, &mut self.xrefs, xref.as_deref(), root)?;
                }
            }
            Outcome::Repaired(s, notes) => {
                if let Some(survey) = &mut self.survey
                    && !notes.is_empty()
                    && mark <= self.conform.repairs.len()
                {
                    let tail = self.conform.repairs.split_off(mark);
                    let (sizes, others): (Vec<Repair>, Vec<Repair>) = tail
                        .into_iter()
                        .partition(|r| r.kind == RepairKind::RecordSize);
                    self.conform.repairs.extend(others);
                    survey.sizes.extend(sizes);
                }
                if s.tag.as_str().starts_with('_') && !tag.starts_with('_') {
                    self.held.push((s, xref));
                    return Ok(());
                }
                self.put_with(&s, xref.as_deref())?;
                for note in &notes {
                    let xref = note.xref.as_ref().map(|x| x.as_str().to_string());
                    match &mut self.survey {
                        Some(survey) => {
                            let rank = record_rank(note.tag.as_str());
                            survey.spool.push(rank, spool::Kind::Note, xref, note)?;
                        }
                        None => self.put_with(note, xref.as_deref())?,
                    }
                }
            }
        }
        Ok(())
    }

    /// Writes the records held back of a rank before `rank`
    /// ([`Surveyed::spool`]).
    fn release(&mut self, rank: u8) -> Result<(), WriteError> {
        let Some(survey) = &mut self.survey else {
            return Ok(());
        };
        if survey.spool.is_empty() {
            return Ok(());
        }
        let mut spool = std::mem::take(&mut survey.spool);
        let ids = Rc::clone(&survey.used);
        let uses = move |x: &str| ids.contains_key(x);
        for held in spool.take_below(rank) {
            let s = spool.read(&held)?;
            match held.kind {
                spool::Kind::Note => self.put_with(&s, held.xref.as_deref())?,
                spool::Kind::Added => self.put_converted(&s, held.xref, &uses)?,
            }
            self.sink.drain_to(&mut self.writer, false)?;
        }
        spool.settle()?;
        if let Some(survey) = &mut self.survey {
            // (Records are held back only as records are given.)
            debug_assert!(survey.spool.is_empty());
            survey.spool = spool;
        }
        Ok(())
    }

    /// Writes the trailer, hands every byte to the writer and flushes it.
    /// Returns the writer and the repairs made, those of the structures
    /// first, then those of the lines.
    ///
    /// # Errors
    ///
    /// [`WriteError::Io`] when the writer fails, or, surveyed, when the
    /// records given are not as many as the records surveyed.
    pub fn finish(mut self) -> Result<(W, WriteReport), WriteError> {
        self.release(u8::MAX)?;
        if let Some(s) = &self.survey
            && s.given != s.expected
        {
            return Err(WriteError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} records written, {} surveyed: a surveyed stream writes the records surveyed, in order",
                    s.given, s.expected
                ),
            )));
        }
        // Their stores are gone: what was written is all that is known.
        let uses = self.survey.as_ref().map(|s| Rc::clone(&s.used));
        let uses = move |x: &str| uses.as_ref().is_some_and(|u| u.contains_key(x));
        for (s, xref) in std::mem::take(&mut self.held_converted) {
            self.put_converted(&s, xref, &uses)?;
        }
        for (s, xref) in std::mem::take(&mut self.held) {
            self.put_with(&s, xref.as_deref())?;
        }
        let mut out = Emitter {
            rules: self.rules,
            sink: &mut self.sink,
        };
        out.sink.source_line = 0;
        out.put(0, None, "TRLR", PayloadRef::None)?;
        self.sink.drain_to(&mut self.writer, true)?;
        self.writer.flush()?;
        let mut repairs = std::mem::take(&mut self.conform.repairs);
        if let Some(s) = &mut self.survey {
            repairs.append(&mut s.sizes);
        }
        repairs.append(&mut self.sink.repairs);
        Ok((self.writer, WriteReport { repairs }))
    }

    /// Fails with the first repair made since `mark` under
    /// [`RepairPolicy::Error`].
    fn repairs_since(&self, mark: usize) -> Result<(), WriteError> {
        match self.conform.repairs.get(mark..).and_then(<[_]>::first) {
            Some(first) if self.policy == RepairPolicy::Error => {
                Err(WriteError::NonConformant(Box::new(first.clone())))
            }
            _ => Ok(()),
        }
    }

    /// The identifier written for a record with the identifier `xref` and
    /// the tag `tag`: the one the survey gave it, or its own; not
    /// surveyed, its own unless it is taken or invalid, renamed then (the
    /// rename reported) to one the records do not use.
    fn record_xref(
        &mut self,
        xref: Option<&str>,
        tag: &str,
        uses: &dyn Fn(&str) -> bool,
    ) -> Result<Option<String>, WriteError> {
        if let Some(s) = &self.survey {
            let named = s.names.get(&s.given).map(ToString::to_string);
            return Ok(named.or_else(|| xref.map(str::to_string)));
        }
        let (new, repair) = self.xrefs.record(xref, record_prefix(tag), uses);
        if let Some(repair) = repair {
            self.sink.repair(repair)?;
        }
        Ok(new)
    }

    /// Writes an owned record, its identifier made by the writer, none
    /// the records `uses`.
    fn put_owned(&mut self, s: &Structure, uses: &dyn Fn(&str) -> bool) -> Result<(), WriteError> {
        let xref = self.record_xref(s.xref.as_ref().map(Xref::as_str), s.tag.as_str(), uses)?;
        self.put_with(s, xref.as_deref())
    }

    /// Writes an owned record with the identifier `xref`, which the writer
    /// made already.
    fn put_with(&mut self, s: &Structure, xref: Option<&str>) -> Result<(), WriteError> {
        let mut out = Emitter {
            rules: self.rules,
            sink: &mut self.sink,
        };
        put_record(&mut out, &mut self.xrefs, xref, s, &mut Vec::new())
    }
}

/// The identifiers of the records written one at a time: see
/// [`GedcomStreamWriter`].
pub(crate) struct StreamXrefs {
    rules: &'static VersionRules,
    /// Every record identifier written.
    written: XrefIndex<'static, ()>,
    /// The identifier each invalid identifier was first written as (as a
    /// survey found them, when one did).
    renamed: Rc<HashMap<Box<str>, Box<str>>>,
    /// The last number given to records without an identifier, by prefix.
    counters: HashMap<Box<str>, usize>,
}

impl StreamXrefs {
    fn new(rules: &'static VersionRules) -> Self {
        Self {
            rules,
            written: XrefIndex::default(),
            renamed: Rc::default(),
            counters: HashMap::new(),
        }
    }

    /// Notes `xref` as written.
    fn take(&mut self, xref: &str) {
        self.written.insert(Cow::Owned(xref.to_string()), ());
    }

    /// `candidate`, or `candidate` with the first `_n` suffix not written
    /// and not one the store `uses`: taken.
    fn unique(&mut self, candidate: &str, uses: &dyn Fn(&str) -> bool) -> String {
        let mut new = candidate.to_string();
        let mut n = 1_usize;
        while self.written.contains_key(&new) || uses(&new) {
            n += 1;
            new = numbered_xref(self.rules, candidate, n);
        }
        self.take(&new);
        new
    }

    /// The first `@<prefix>n@` not written and not one the store `uses`:
    /// taken.
    pub(crate) fn fresh(&mut self, prefix: &str, uses: &dyn Fn(&str) -> bool) -> String {
        let n = self.counters.entry(prefix.into()).or_insert(0);
        let mut next = *n;
        let new = loop {
            next += 1;
            let candidate = format!("@{prefix}{next}@");
            if !self.written.contains_key(&candidate) && !uses(&candidate) {
                break candidate;
            }
        };
        *n = next;
        self.take(&new);
        new
    }

    /// The identifier of a record with the identifier `xref`, of a kind
    /// whose generated identifiers start with `prefix`: kept when it is
    /// valid and not written yet, renamed otherwise (with the repair) to
    /// one the store does not use.
    fn record(
        &mut self,
        xref: Option<&str>,
        prefix: Option<&'static str>,
        uses: &dyn Fn(&str) -> bool,
    ) -> (Option<String>, Option<Repair>) {
        let Some(x) = xref else {
            return (prefix.map(|p| self.fresh(p, uses)), None);
        };
        let valid = self.rules.is_valid_xref(x);
        if valid && !self.written.contains_key(x) {
            self.take(x);
            return (Some(x.to_string()), None);
        }
        let new = self.unique(&new_xref(self.rules, x), uses);
        if !valid && !self.renamed.contains_key(x) {
            Rc::make_mut(&mut self.renamed).insert(x.into(), new.as_str().into());
        }
        let repair = Repair::new(
            0,
            RepairKind::Xref,
            format!("identifier {x} written as {new}"),
        );
        (Some(new), Some(repair))
    }
}

/// The identifiers of the records a conversion adds, the first not
/// written and not used in the store of the record converted
/// ([`StreamXrefs::fresh`]).
struct StreamFresh<'x>(&'x mut StreamXrefs, &'x dyn Fn(&str) -> bool);

impl Fresh for StreamFresh<'_> {
    fn fresh(&mut self, prefix: &str) -> Box<str> {
        self.0.fresh(prefix, self.1).into()
    }
}

/// The identifiers of the records a conversion adds, as the survey found
/// them ([`StreamSurvey`]); should the conversion ask for more, the first
/// not written and not used ([`StreamXrefs::fresh`]).
struct SurveyFresh<'x> {
    fresh: &'x mut HashMap<Box<str>, VecDeque<Box<str>>>,
    xrefs: &'x mut StreamXrefs,
    uses: &'x dyn Fn(&str) -> bool,
}

impl Fresh for SurveyFresh<'_> {
    fn fresh(&mut self, prefix: &str) -> Box<str> {
        match self.fresh.get_mut(prefix).and_then(VecDeque::pop_front) {
            Some(x) => x,
            None => self.xrefs.fresh(prefix, self.uses).into(),
        }
    }
}

impl Pointers for StreamXrefs {
    fn pointer<'p>(&mut self, pointer: &'p str) -> Cow<'p, str> {
        if self.rules.xref == XrefGrammar::V7 && pointer == "@VOID@" {
            return Cow::Borrowed(pointer);
        }
        if let Some(new) = self.renamed.get(pointer) {
            return Cow::Owned(new.to_string());
        }
        if is_valid_pointer(self.rules, pointer) {
            return Cow::Borrowed(pointer);
        }
        Cow::Owned(candidate_xref(self.rules, pointer))
    }
}

/// A first pass over the records a [`GedcomStreamWriter`] is to write, so
/// that it writes what [`GedcomWriter`] writes of them
/// ([`GedcomStreamWriter::surveyed`]).
///
/// Given each record, in the order the writer will be given them, the
/// survey keeps what the records to come would change of the output:
/// every identifier the records hold (theirs and their pointers'), the
/// type of the record each names, the records whose identifier is invalid
/// or repeated, the first submitter and, for a conversion to the other
/// version family, the identifiers of the records it adds and the
/// extension tags of known meaning it uses. It holds no record: its memory
/// is about 100 bytes for each identifier, the records' and the pointers'.
/// Surveying a record costs a look at its identifiers and pointers; for a
/// conversion, the records that need converting are converted once more.
///
/// ```rust
/// use oxidged::{Dataset, GedcomStreamWriter, GedcomVersion, GedcomWriter, StreamSurvey, WriterConfig};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let data = Dataset::parse(
///     "0 HEAD\n1 GEDC\n2 VERS 5.5.1\n0 @I1@ INDI\n1 NAME Ann /Example/\n\
///      1 OBJE\n2 FILE photo.jpg\n3 FORM jpg\n0 @S1@ SOUR\n1 TITL Register\n0 TRLR\n",
/// );
/// let config = WriterConfig { version: Some(GedcomVersion::V7_0), ..WriterConfig::default() };
/// // The first pass, then the second, over the same records in the same order.
/// let mut survey = StreamSurvey::new(&config, &data);
/// for record in data.records().skip(1) {
///     survey.add(record);
/// }
/// let mut writer = GedcomStreamWriter::surveyed(Vec::new(), &data, survey)?;
/// for record in data.records().skip(1) {
///     writer.write_record(record)?;
/// }
/// let (bytes, report) = writer.finish()?;
/// let mut whole = Vec::new();
/// let whole_report = GedcomWriter::with_config(config).write(&mut whole, &data)?;
/// assert_eq!(bytes, whole);
/// assert_eq!(report, whole_report);
/// # Ok(())
/// # }
/// ```
pub struct StreamSurvey {
    config: WriterConfig,
    rules: &'static VersionRules,
    /// The conversion of records of the other version family, and the
    /// extensions their records write as standard structures.
    conv: Option<(Converter, Option<&'static crate::convert::Adoptions>)>,
    typer: Typer,
    /// Every identifier the records hold, theirs and their pointers'.
    used: XrefIndex<'static, ()>,
    /// The type of the record each identifier names (`None`: an extension
    /// record): the first record holding it, when it is valid.
    named: HashMap<Box<str>, Option<StructId>>,
    /// The records whose identifier is invalid or taken, in order.
    irregular: Vec<Irregular>,
    /// The records the conversion makes extension records, which take
    /// their identifiers after the others.
    late: Vec<Irregular>,
    /// The standard records without an identifier: their rank, and the
    /// prefix of the identifier they get.
    missing: Vec<(u64, &'static str)>,
    /// The first submitter record with an identifier: its rank and
    /// identifier.
    submitter: Option<(u64, Box<str>)>,
    /// The 5.5.1 record named `@VOID@` converted to 7.x: its rank and
    /// type.
    void: Option<(u64, Option<StructId>)>,
    /// The extension tags of known meaning the conversion uses.
    known: BTreeSet<&'static str>,
    /// The identifiers the conversion asks for: by prefix, how many, and
    /// the type of the records they name.
    fresh: Vec<(Box<str>, usize, Option<StructId>)>,
    /// The records surveyed.
    records: u64,
    /// What a record given is surveyed as: itself, or what an export
    /// writes of it ([`StreamSurvey::refolding`]).
    refold: Option<Refold>,
}

/// What an export writes of a record, read back as the records of a
/// dataset ([`crate::profile::Exporter::survey`]).
pub(crate) type Refold = Box<dyn FnMut(RecordRef<'_>) -> Dataset>;

/// A record whose identifier the writer renames ([`StreamSurvey`]).
struct Irregular {
    rank: u64,
    xref: Box<str>,
    ty: Option<StructId>,
    line: u32,
}

impl std::fmt::Debug for StreamSurvey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamSurvey")
            .field("version", &self.rules.version())
            .field("records", &self.records)
            .finish_non_exhaustive()
    }
}

impl StreamSurvey {
    /// A survey of the records written with `config` after the header of
    /// `front` (the dataset [`GedcomStreamWriter::surveyed`] is then given,
    /// whose version is the records'): the version is the configured one,
    /// else `front`'s, as [`GedcomStreamWriter::for_dataset`] chooses it.
    #[must_use]
    pub fn new(config: &WriterConfig, front: &Dataset) -> Self {
        let mut config = config.clone();
        let from = front.version();
        let rules = config.version.get_or_insert(from).rules();
        let to = rules.version;
        let default = Header::default();
        let header = front.header().unwrap_or(&default);
        let head = header.to_node("HEAD", &WriteCx::owned(front.store(), to, true));
        let conv = Converter::new(from, to, config.conversion, false).map(|mut conv| {
            conv.read_head(&head);
            let adopt = (to.is_v7() && !from.is_v7()).then_some(&crate::convert::ADOPTED_UP);
            (conv, adopt)
        });
        let mut this = Self {
            typer: Typer::new(to, &head),
            config,
            rules,
            conv,
            used: XrefIndex::default(),
            named: HashMap::new(),
            irregular: Vec::new(),
            late: Vec::new(),
            missing: Vec::new(),
            submitter: None,
            void: None,
            known: BTreeSet::new(),
            fresh: Vec::new(),
            records: 0,
            refold: None,
        };
        if let Some(h) = front.header_ref() {
            this.note_pointers(RecordRef::Header(h));
        }
        this
    }

    /// [`StreamSurvey::new`] of records that `refold` rewrites before they
    /// are surveyed, as an export rewrites them before it writes them.
    pub(crate) fn refolding(config: &WriterConfig, front: &Dataset, refold: Refold) -> Self {
        let mut this = Self::new(config, front);
        this.refold = Some(refold);
        this
    }

    /// Whether the survey rewrites the records it is given
    /// ([`StreamSurvey::refolding`]).
    pub(crate) fn refolds(&self) -> bool {
        self.refold.is_some()
    }

    /// The configuration the records are written with.
    pub(crate) fn config(&self) -> &WriterConfig {
        &self.config
    }

    /// Notes the identifiers `record`'s pointers hold.
    fn note_pointers(&mut self, record: RecordRef<'_>) {
        let store = record.store();
        let used = &mut self.used;
        record.each_pointer(&mut |id| {
            let x = store.xref(id);
            if !used.contains_key(x) {
                used.insert(Cow::Owned(x.to_string()), ());
            }
        });
    }

    /// Looks at `record`, the next the writer is to write.
    pub fn add(&mut self, record: RecordRef<'_>) {
        if let Some(mut refold) = self.refold.take() {
            let folded = refold(record);
            for r in folded.records() {
                self.look(r);
            }
            self.refold = Some(refold);
            return;
        }
        self.look(record);
    }

    /// [`StreamSurvey::add`] of a record as it is written.
    fn look(&mut self, record: RecordRef<'_>) {
        self.records += 1;
        let rank = self.records;
        self.note_pointers(record);
        let xref = record.xref().map(|id| record.store().xref(id));
        if let Some(x) = xref
            && !self.used.contains_key(x)
        {
            self.used.insert(Cow::Owned(x.to_string()), ());
        }
        let version = self.rules.version;
        let tag = record.tag(version);
        if matches!(record, RecordRef::Header(_)) || tag == "TRLR" {
            // An extension record (a second header, a trailer with
            // content) without an identifier, or the trailer left out.
            return;
        }
        let mut written = tag;
        let mut late = false;
        let mut void = false;
        if let Some((conv, adopt)) = &self.conv {
            let (retagged, fate) = conv.record_tag(tag);
            if fate == Fate::Remove {
                return;
            }
            if let Some(t) = retagged {
                late = !tag.starts_with('_') && t.starts_with('_');
                written = t;
            }
            void = conv.names_void(xref);
            let built = Built::adopting(record, version, *adopt);
            let mut flat = Flat::default();
            built.build(&mut flat);
            if let Some(root) = flat.root()
                && conv.needs(root)
            {
                let mut s = root.to_owned_structure();
                let mut out = Out::default();
                let mut count = Counting(&mut self.fresh);
                let _ = conv.record(&mut s, &mut count, &mut out);
                self.known.append(&mut out.known);
                for r in &out.records {
                    let prefix = r.xref.as_ref().map(|x| x.as_str().trim_matches('@'));
                    let ty = self.typer.of(r.tag.as_str());
                    if let Some(slot) = self.fresh.iter_mut().find(|(p, _, _)| Some(&**p) == prefix)
                    {
                        slot.2 = slot.2.or(ty);
                    }
                }
            }
        }
        let ty = self.typer.of(written);
        match xref {
            Some(_) if void && self.void.is_none() => self.void = Some((rank, ty)),
            // Named as the first, then renamed ([`StreamSurvey::plan`]).
            Some(x) if void => self.irregular.push(Irregular {
                rank,
                xref: x.into(),
                ty,
                line: record_line(record, version),
            }),
            Some(x) => {
                let valid = xref_error(x, self.rules).is_none();
                if !late && valid && !self.named.contains_key(x) {
                    self.named.insert(x.into(), ty);
                } else {
                    let irregular = Irregular {
                        rank,
                        xref: x.into(),
                        ty,
                        line: record_line(record, version),
                    };
                    if late {
                        self.late.push(irregular);
                    } else {
                        self.irregular.push(irregular);
                    }
                }
                if written == "SUBM" && self.submitter.is_none() {
                    self.submitter = Some((rank, x.into()));
                }
            }
            None => {
                if let Some(prefix) = record_prefix(written) {
                    self.missing.push((rank, prefix));
                }
            }
        }
    }

    /// What the writer makes of the survey before the first record, as
    /// [`GedcomWriter`] makes it of the dataset: the identifiers of the
    /// records a conversion adds, the renames, the stub submitter when the
    /// header `head` needs one (it has no `SUBM` pointer, or one the
    /// repair leaves out, naming no submitter) and no record is one, the
    /// identifiers of the records without one.
    fn plan(self, head: &Structure) -> Plan {
        let rules = self.rules;
        let mut ids = Making {
            rules,
            used: self.used,
            types: self.named,
            names: HashMap::new(),
        };
        // The conversion's identifiers first, as it is planned before the
        // conformance repair: `@VOID_1@` first of all.
        let void = self.void.map(|(rank, ty)| {
            let x = ids.alloc("VOID_");
            ids.names.insert(rank, x.clone());
            ids.types.insert(x.clone(), ty);
            x
        });
        let mut fresh: HashMap<Box<str>, VecDeque<Box<str>>> = HashMap::new();
        for (prefix, count, ty) in self.fresh {
            let queue = fresh.entry(prefix.clone()).or_default();
            for _ in 0..count {
                let x = ids.alloc(&prefix);
                ids.types.insert(x.clone(), ty);
                queue.push_back(x);
            }
        }
        // The records made extension records take theirs last; the
        // records named `@VOID@` after the first are named as it is.
        let mut irregular = self.irregular;
        if let Some(void) = &void {
            for r in irregular.iter_mut().filter(|r| &*r.xref == Xref::VOID) {
                r.xref.clone_from(void);
            }
        }
        for r in self.late {
            if xref_error(&r.xref, rules).is_none() && !ids.types.contains_key(&r.xref) {
                ids.types.insert(r.xref, r.ty);
            } else {
                irregular.push(r);
            }
        }
        let (renamed, repairs) = ids.rename(irregular);
        // The header points to the first submitter, else to a stub.
        let first = self
            .submitter
            .map(|(rank, x)| ids.names.get(&rank).cloned().unwrap_or(x));
        let subm = self.typer.of("SUBM");
        let dangles = head
            .first("SUBM")
            .and_then(Structure::pointer)
            .is_some_and(|p| {
                let p = renamed.get(p.as_str()).map_or(p.as_str(), |n| &**n);
                ids.types.get(p) != Some(&subm)
            });
        let needs_submitter =
            head::needs_submitter(head, rules) || (dangles && rules.head_sour_subm);
        let (submitter, stub) = match first {
            Some(x) => (x.to_string(), false),
            None if needs_submitter => {
                let x = (1..usize::MAX)
                    .map(|n| format!("@U{n}@"))
                    .find(|x| !ids.used.contains_key(x))
                    .unwrap_or_else(|| STUB.to_string());
                ids.used.insert(Cow::Owned(x.clone()), ());
                ids.types.insert(x.as_str().into(), subm);
                (x, true)
            }
            None => (STUB.to_string(), true),
        };
        ids.number(self.missing);
        let renamed = Rc::new(renamed);
        let Making {
            used, types, names, ..
        } = ids;
        let known_ids = Known {
            ids: Rc::new(IdTypes::surveyed(types)),
            renamed: Rc::clone(&renamed),
        };
        Plan {
            names,
            fresh,
            used,
            renamed,
            repairs,
            expected: self.records,
            void,
            known: self.known,
            submitter,
            stub,
            known_ids: Some(known_ids),
        }
    }
}

/// The identifiers [`StreamSurvey::plan`] makes, and those it avoids.
struct Making {
    rules: &'static VersionRules,
    /// Every identifier the records use, and those made.
    used: XrefIndex<'static, ()>,
    /// The type of the record each identifier names.
    types: HashMap<Box<str>, Option<StructId>>,
    /// The identifier each record is written with, when not its own.
    names: HashMap<u64, Box<str>>,
}

impl Making {
    /// The first `@<prefix>n@` not used, taken: what a conversion's
    /// identifiers are, one prefix after the other.
    fn alloc(&mut self, prefix: &str) -> Box<str> {
        (1..usize::MAX)
            .map(|n| format!("@{prefix}{n}@"))
            .find(|x| !self.used.contains_key(x))
            .map_or_else(|| format!("@{prefix}@").into(), |x| self.take(x))
    }

    /// Takes `x`.
    fn take(&mut self, x: String) -> Box<str> {
        self.used.insert(Cow::Owned(x.clone()), ());
        x.into()
    }

    /// Renames the `irregular` records, as the conformance repair does:
    /// the renamed invalid identifiers, and the repairs to report.
    fn rename(&mut self, irregular: Vec<Irregular>) -> (HashMap<Box<str>, Box<str>>, Vec<Repair>) {
        let rules = self.rules;
        let mut renamed: HashMap<Box<str>, Box<str>> = HashMap::new();
        let mut repairs = Vec::with_capacity(irregular.len());
        for r in irregular {
            let candidate = new_xref(rules, &r.xref);
            let mut new = candidate.clone();
            let mut n = 1_usize;
            while self.used.contains_key(&new) {
                n += 1;
                new = numbered_xref(rules, &candidate, n);
            }
            let new = self.take(new);
            self.types.insert(new.clone(), r.ty);
            if xref_error(&r.xref, rules).is_some() && !renamed.contains_key(&r.xref) {
                renamed.insert(r.xref.clone(), new.clone());
            }
            repairs.push(Repair::new(
                r.line,
                RepairKind::Xref,
                format!("identifier {} written as {new}", r.xref),
            ));
            self.names.insert(r.rank, new);
        }
        (renamed, repairs)
    }

    /// Names the standard records without an identifier (`missing`: their
    /// rank and prefix), as the writer numbers them.
    fn number(&mut self, missing: Vec<(u64, &'static str)>) {
        let mut counters: HashMap<&'static str, usize> = HashMap::new();
        for (rank, prefix) in missing {
            let n = counters.entry(prefix).or_insert(0);
            let x = loop {
                *n += 1;
                let candidate = format!("@{prefix}{n}@");
                if !self.used.contains_key(&candidate) {
                    break candidate;
                }
            };
            let x = self.take(x);
            self.names.insert(rank, x);
        }
    }
}

/// What [`StreamSurvey::plan`] makes of a survey.
struct Plan {
    names: HashMap<u64, Box<str>>,
    fresh: HashMap<Box<str>, VecDeque<Box<str>>>,
    used: XrefIndex<'static, ()>,
    renamed: Rc<HashMap<Box<str>, Box<str>>>,
    /// The renames, to report first.
    repairs: Vec<Repair>,
    expected: u64,
    /// The identifier the record named `@VOID@` takes.
    void: Option<Box<str>>,
    /// The extension tags of known meaning the header declares.
    known: BTreeSet<&'static str>,
    /// What the header points to when it needs a submitter, and whether
    /// that is a stub to write.
    submitter: String,
    stub: bool,
    known_ids: Option<Known>,
}

/// Counts the identifiers a conversion asks for, by prefix
/// ([`StreamSurvey::add`]).
struct Counting<'c>(&'c mut Vec<(Box<str>, usize, Option<StructId>)>);

impl Fresh for Counting<'_> {
    fn fresh(&mut self, prefix: &str) -> Box<str> {
        match self.0.iter_mut().find(|(p, _, _)| &**p == prefix) {
            Some(slot) => slot.1 += 1,
            None => self.0.push((prefix.into(), 1, None)),
        }
        format!("@{prefix}@").into()
    }
}

/// The source line of `record`, as the writer reports it.
fn record_line(record: RecordRef<'_>, version: GedcomVersion) -> u32 {
    let mut flat = Flat::default();
    record.to_flat(&WriteCx::of(record.dataset(), version, true), &mut flat);
    flat.root().map_or(0, Node::line)
}
