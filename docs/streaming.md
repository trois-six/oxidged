---
type: "Feature Reference"
title: "Streaming"
description: "Reading and writing one record at a time in bounded memory: the stream parser, the visitor, the stream writer and its survey, and exports written record by record."
tags: [oxidged, streaming, visitor]
generated: { by: human:maintainer, at: 2026-11-30T22:10:48Z }
---

# Streaming

> Part of the [oxidged documentation](index.md).
> See also: [Reading](reading.md) · [Writing](writing.md) · [Producer Profiles](profiles.md)

```rust,no_run
use oxidged::model::RecordRef;
use oxidged::{Dataset, GedcomStreamParser};

fn main() -> Result<(), oxidged::GedcomError> {
    let file = std::io::BufReader::new(std::fs::File::open("huge.ged")?);
    let mut kept = Dataset::default();
    for record in GedcomStreamParser::new(file)? {
        let record = record?;
        if let RecordRef::Individual(person) = record.record() {
            println!("{}", person.full_name().unwrap_or_default());
        }
        // Keep the records of interest, without reading the whole file.
        if matches!(record.record(), RecordRef::Header(_) | RecordRef::Family(_)) {
            kept.extend([record]);
        }
    }
    Ok(())
}
```

The streaming parser reads any encoding and any line terminator the
in-memory reader reads, with the same rules and types, decoding on the fly:
memory stays bounded by the largest record. Each record comes as a dataset
of its own, which keeps the record's text and rows; `record.record()` is its
view. `parser.nodes()` yields the records as lossless
structures instead; for a whole file as structures, nothing interpreted,
use `oxidged::tree::Tree` (in memory) or `oxidged::tree::TreeReader`
(streaming). The `gedcom.ged` of a GEDZIP archive is streamed the same way,
from `GedzipReader::open_gedcom` in a `BufReader` ([GEDZIP](gedzip.md)).

`GedcomStreamWriter` writes the other way: a header, then each record as
it is given (from a `GedcomStreamParser`, or a dataset), repaired and
converted for the target version as `GedcomWriter` does, in memory bounded
by one record and the identifiers written:

```rust,no_run
use oxidged::model::{Header, RecordRef};
use oxidged::{GedcomStreamParser, GedcomStreamWriter, GedcomVersion, WriterConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input = std::io::BufReader::new(std::fs::File::open("huge.ged")?);
    let output = std::io::BufWriter::new(std::fs::File::create("huge-7.ged")?);
    let mut records = GedcomStreamParser::new(input)?;
    let head = records.next().ok_or("empty file")??;
    let default = Header::default();
    let header = match head.record() {
        RecordRef::Header(h) => h.header(),
        _ => &default,
    };
    let config = WriterConfig { version: Some(GedcomVersion::V7_0), ..WriterConfig::default() };
    let mut writer = GedcomStreamWriter::new(output, config, header, &head)?;
    for record in records {
        let record = record?;
        writer.write_record(record.record())?;
    }
    let (_, report) = writer.finish()?;
    eprintln!("{} repairs", report.repairs.len());
    Ok(())
}
```

Knowing one record at a time, it writes what `GedcomWriter` writes of the
same records but where the records to come would change it (a later
record named as an earlier one, the records a conversion adds, the
extension tags a 7.x header declares); its documentation lists each case.

## Surveyed: what the in-memory writer writes

A `StreamSurvey` tells the writer, before the first record, what the
records to come change: their tags and identifiers, in the order the
writer will be given them. A program that knows its records' identifiers
(a database's) declares them, `survey.declare(tag, xref)`, and writes each
record once; one that does not looks at each record first,
`survey.add(record)` (its tag, its identifier and those of its pointers,
without writing it), then writes them. Given then the records of a
dataset in the order `Dataset::records` yields them to the writer that
`GedcomStreamWriter::surveyed` starts, the output is the bytes
`GedcomWriter::write` writes of that dataset, and the report the same
repairs, in the same order:

```rust
use oxidged::{Dataset, GedcomStreamWriter, GedcomVersion, GedcomWriter, StreamSurvey, WriterConfig};

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let data = Dataset::parse(
    "0 HEAD\n1 GEDC\n2 VERS 5.5.1\n0 @I1@ INDI\n1 NAME Ann /Example/\n\
     1 SOUR A parish register\n0 @S1@ SOUR\n1 TITL Register\n0 @R1@ REPO\n0 TRLR\n",
);
let config = WriterConfig { version: Some(GedcomVersion::V7_0), ..WriterConfig::default() };
let mut survey = StreamSurvey::new(&config, &data);
// The records' identifiers, in the order the records are written.
survey.declare("INDI", Some("@I1@"));
survey.declare("SOUR", Some("@S1@"));
survey.declare("REPO", Some("@R1@"));
let mut writer = GedcomStreamWriter::surveyed(Vec::new(), &data, survey)?;
for record in data.records().skip(1) {
    writer.write_record(record)?;
}
let (bytes, report) = writer.finish()?;

let mut whole = Vec::new();
assert_eq!(report, GedcomWriter::with_config(config).write(&mut whole, &data)?);
assert_eq!(bytes, whole);
// The source record of the citation in words goes after the sources.
let text = String::from_utf8(bytes)?;
assert!(text.find("0 @S2@ SOUR").unwrap() < text.find("0 @R1@ REPO").unwrap());
# Ok(())
# }
```

The records need not come from one dataset: the dataset given to
`StreamSurvey::new` and `surveyed` brings the header and the records'
version (a dataset holding the header alone will do), and each record may
come from a dataset of its own, a page of a database read a few records
at a time, or a `StreamedRecord`, as long as the writer is given the
records the survey was told of, in the same order (`finish` fails
otherwise).

The survey keeps, for each identifier, the type of the record it names:
about 100 bytes each, and no record. With it, the writer renames repeated
and invalid identifiers, names the records without one, repairs the
pointers to no record or to a record of another type, and points the
header to the first submitter, all as `GedcomWriter` does. Declared, the
survey knows only the records' identifiers: a pointer to an identifier no
record declared names no record, and is repaired as `GedcomWriter`
repairs a pointer to no record; but an identifier the writer makes (a
record's without one, a stub submitter's, a moved note's, a record's a
conversion adds) may be that one, which `GedcomWriter` avoids. Looked at,
the pointers' identifiers are known too.

The records `GedcomWriter` places after the records of their type — the
multimedia records of inline `OBJE` and the source records of `SOUR`
citations in words a conversion to 7.x takes out of others, the `NOTE`
records moved out of a 5.5.1 record over 32K — are held back until a
record of a later type comes. Converting 5.5.1 records to 7.x, the writer
writes the header last, so that its `HEAD.SCHMA` declares the extension
tags of known meaning the records used: what it writes before goes to the
writer once `finish` wrote the header, one more sequential copy of the
output. Records and output held back are kept in memory up to 8 MiB each,
beyond that in a temporary file of the system's temporary directory
(with about 48 bytes in memory for each record), removed once written.
The writer's memory is then that of one record, the survey's identifiers
and what is held back.

What stays apart from `GedcomWriter`, the cases its documentation lists:
a structure the 7.x repair relocates under a `HEAD.SCHMA` declaration
(a note under a shared note) becomes a plain extension structure; the
notes moved out of a 5.5.1 source, repository, multimedia or extension
record over 32K are written after the records of its type; a dataset
whose producer's conventions are interpreted when it is written in 7.x
is written without that interpretation; converting to 7.x, the records a
conversion adds are named after the records without an identifier and
the records renamed, where `GedcomWriter` names them first (they differ
when a multimedia or source record has no identifier, or an invalid one
such as `@m1@`); and when `GedcomWriter` repairs a dataset as a whole (it
leaves credentials out, its header needs a repair, a 5.5.1 record is over
32K) and a repair takes out the only pointer holding an identifier, the
identifiers it then makes may be that one, which the streaming writer
leaves alone.

## Exports written record by record

`profile::Exporter` writes an export for an importer record by record too,
when the folds of its profile change each record reading that record
alone ([Producer Profiles](profiles.md)): `Exporter::streams(version)`
says whether records of `version` stream, `Exporter::survey` gives the
survey (`None` when they do not: the caller then writes the dataset with
`Exporter::write`), and `Exporter::stream` the `ExportStream` that
writes them, with the bytes and the `ExportReport` of `Exporter::write`:

```rust
use oxidged::profile::Exporter;
use oxidged::Dataset;

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let data = Dataset::parse(
    "0 HEAD\n1 GEDC\n2 VERS 5.5.1\n0 @I1@ INDI\n1 NAME Ann /Example/\n0 TRLR\n",
);
let exporter = Exporter::named("generic-551").unwrap();
if let Some(mut survey) = exporter.survey(&data) {
    survey.declare("INDI", Some("@I1@"));
    let mut stream = exporter.stream(Vec::new(), &data, survey)?;
    for record in data.records().skip(1) {
        stream.write_record(record)?;
    }
    let (bytes, report) = stream.finish()?;
    assert!(report.is_lossless());
    assert!(String::from_utf8(bytes)?.ends_with("0 TRLR\n"));
} else {
    let report = exporter.write(Vec::new(), &data)?;
    # let _ = report;
}
# Ok(())
# }
```

Each record is folded as the whole export folds it, written as the text
the export reads back, at the same lines, and read back alone; the folds
of an export that streams change no tag, identifier or pointer, so that
the survey is told the records as given (declared, or looked at). The
export's header is written first: no export that streams converts its
records. The importer's limits (individuals,
depth, names, children, size) are counted as the records pass. The
records stream for the profiles `generic-551`, `geni`, `familysearch`,
`geneatique` and `wikitree` (5.5.1 records) and `generic-70` and
`macfamilytree` (7.0 records), unless the options leave records out
(`omit_private`, `omit_media`); the others read or change other records
than the one they fold (Geneanet's associations and inline sources and
media, Ancestry's source records and home person first, webtrees'
identifiers, the preferred photos of PAF, Heredis, TNG and Reunion…), or
need the conformance repair of the whole dataset first (the extensions
written as notes or events).

A `Visitor` receives the records of a stream by their type and says
whether to go on (`ControlFlow`); `GedcomStreamParser::visit` stops at the
first break, leaving the rest unread:

```rust
use std::ops::ControlFlow;
use oxidged::model::{Individual, View};
use oxidged::stream::{GedcomStreamParser, StreamedRecord, Visitor};

struct FirstNamed;

impl Visitor for FirstNamed {
    type Break = String;
    fn individual(&mut self, i: View<'_, Individual>, _: &StreamedRecord) -> ControlFlow<String> {
        i.full_name().map_or(ControlFlow::Continue(()), ControlFlow::Break)
    }
}

let file: &[u8] = b"0 HEAD\n0 @I1@ INDI\n0 @I2@ INDI\n1 NAME Ann /Example/\n0 TRLR\n";
let mut parser = GedcomStreamParser::new(file).unwrap();
assert_eq!(parser.visit(&mut FirstNamed).unwrap(), ControlFlow::Break("Ann Example".into()));
```

---

A `StreamedRecord` gives its `record()`, its `dataset()`, its `line()` and
`version()`, and `into_parts()`; a `Dataset` collects and extends from
streamed records (`FromIterator`, `Extend`). The parser also gives the
`encoding()`, `version()` and `declared_version()` of the stream.
