//! Fictitious datasets for the tests that compare writing a dataset whole
//! with writing its records one at a time: generated from a seed, with
//! what a writer must handle across records (inline multimedia links,
//! sources cited in words, notes over 32K, extension tags of known meaning,
//! invalid, repeated and missing identifiers, `@VOID@`, pointers to no
//! record, submissions, addresses, credentials, markup in notes).

/// A small deterministic generator (xorshift).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// What a generated dataset holds besides the plain records: pointers to
/// no record, or what makes [`GedcomWriter`](oxidged::GedcomWriter)
/// repair the dataset as a whole, not both (the identifiers it then makes
/// may be those that only a pointer it repaired away held).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Each test target uses what it needs.
pub enum Kind {
    /// Pointers to no record.
    Dangling,
    /// Notes over 32K, in persons and in a note record, and credentials.
    Whole,
}

/// The GEDCOM 5.5.1 text of the dataset of `seed`, of `kind`.
pub fn dataset(seed: u64, kind: Kind) -> String {
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let dangling = kind == Kind::Dangling;
    let mut t = String::from("0 HEAD\n1 GEDC\n2 VERS 5.5.1\n2 FORM LINEAGE-LINKED\n1 CHAR UTF-8\n");
    let submitter = !dangling || r.chance(60);
    if submitter && r.chance(50) {
        t.push_str("1 SUBM @U1@\n");
    }
    if r.chance(30) {
        t.push_str("1 SOUR Example Program\n2 VERS 1.0\n");
    }
    if r.chance(20) {
        t.push_str("1 PLAC\n2 FORM Town, County, Country\n");
    }
    let n = 3 + r.below(12);
    if submitter {
        t.push_str("0 @U1@ SUBM\n1 NAME Ann Example\n");
    }
    let xref = |r: &mut Rng, prefix: &str, i: u64| -> String {
        match r.below(20) {
            0 => format!("@{}{i}@", prefix.to_lowercase()),
            1 => format!("@{prefix}1@"),
            2 => String::new(),
            3 => "@VOID@".to_string(),
            _ => format!("@{prefix}{i}@"),
        }
    };
    let record = |t: &mut String, x: &str, tag: &str| {
        if x.is_empty() {
            t.push_str(&format!("0 {tag}\n"));
        } else {
            t.push_str(&format!("0 {x} {tag}\n"));
        }
    };
    for i in 1..=n {
        let x = xref(&mut r, "I", i);
        record(&mut t, &x, "INDI");
        t.push_str(&format!("1 NAME Person{i} /Example/\n"));
        if r.chance(50) {
            t.push_str(if r.chance(50) {
                "1 SEX M\n"
            } else {
                "1 SEX F\n"
            });
        }
        if r.chance(30) {
            t.push_str("1 OBJE\n2 FILE C:\\photos\\portrait.jpg\n3 FORM jpg\n2 TITL A portrait\n");
        }
        if r.chance(30) {
            t.push_str("1 SOUR A parish register\n2 PAGE 12\n2 TEXT Some words\n");
        }
        if r.chance(20) {
            t.push_str("1 BIRT\n2 DATE 1 JAN 1900\n2 PLAC Exampletown\n3 _GOV EXAMPLE1\n2 SOUR Another book\n");
        }
        if r.chance(20) {
            t.push_str("1 RESI\n2 DATE 1910\n2 PLAC Exampletown\n2 ADDR 1 Example Street\n3 CITY Exampletown\n");
        }
        if r.chance(15) {
            t.push_str("1 _UID 0123456789ABCDEF0123456789ABCDEF\n");
        }
        if r.chance(15) {
            t.push_str("1 LANG Klingon\n");
        }
        if r.chance(15) {
            t.push_str("1 NOTE A <b>bold</b> note &amp; more\n");
        }
        if r.chance(10) {
            t.push_str("1 CHAN\n2 DATE 1 JAN 2020\n");
        }
        if !dangling && r.chance(5) {
            t.push_str("1 _PASS secret\n");
        }
        if dangling && r.chance(30) {
            t.push_str(&format!("1 FAMS @F{}@\n", r.below(n / 2 + 1) + 1));
        }
        if dangling && r.chance(10) {
            t.push_str(&format!("1 NOTE @N{}@\n", r.below(3) + 1));
        }
        if dangling && r.chance(10) {
            t.push_str("1 ASSO @I1@\n2 RELA Godfather\n");
        }
        if !dangling && r.chance(5) {
            t.push_str(&format!("1 NOTE {}\n", "A long note. ".repeat(2800)));
        }
    }
    for i in 1..=n / 2 {
        let x = xref(&mut r, "F", i);
        record(&mut t, &x, "FAM");
        if dangling {
            t.push_str(&format!("1 HUSB @I{}@\n", r.below(n) + 1));
            if r.chance(50) {
                t.push_str(&format!("1 CHIL @I{}@\n", r.below(n + 3) + 1));
            }
        }
        if r.chance(20) {
            t.push_str("1 OBJE\n2 FILE family.png\n3 FORM png\n");
        }
        if r.chance(20) {
            t.push_str("1 MARR\n2 DATE 1925\n2 ADDR 2 Example Road\n");
        }
    }
    for i in 1..=3 {
        if r.chance(50) {
            t.push_str(&format!("0 @N{i}@ NOTE Shared note {i}\n"));
        }
    }
    if !dangling && r.chance(10) {
        // A 5.5.1 note record over 32K (in 7.x, a note under a shared
        // note is relocated: see `relocates`).
        t.push_str(&format!(
            "0 @N9@ NOTE Long\n1 NOTE {}\n",
            "Long. ".repeat(6000)
        ));
    }
    for i in 1..=2 {
        if r.chance(50) {
            t.push_str(&format!(
                "0 @S{i}@ SOUR\n1 TITL Register {i}\n1 NOTE A source note\n"
            ));
        }
    }
    if r.chance(30) {
        t.push_str("0 @R1@ REPO\n1 NAME Example Archive\n");
    }
    if r.chance(40) {
        t.push_str("0 @M1@ OBJE\n1 FILE /media/c.jpg\n2 FORM jpg\n");
    }
    if r.chance(20) {
        t.push_str("0 @X1@ _CUSTOM\n1 _A b\n");
    }
    if r.chance(10) {
        t.push_str("0 @SN1@ SUBN\n1 FAMF Family file\n");
    }
    t.push_str("0 TRLR\n");
    t
}

/// Whether the 7.x writers relocate a structure of `text` under a
/// `HEAD.SCHMA` declaration: what the streaming writer cannot do.
#[allow(dead_code)] // Each test target uses what it needs.
pub fn relocates(text: &str) -> bool {
    text.contains("0 @N9@ NOTE")
}
