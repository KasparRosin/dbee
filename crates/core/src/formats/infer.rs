//! The kind of values a file's column holds, for the types an import into a new table suggests:
//! the narrowest kind every value of the column fits, read as [`ReadAs`] says.

use super::convert::{ReadAs, date_time, number};
use super::read::RawValue;

/// The kind of a column's values, narrowest first within each family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Whole numbers that fit 64 bits.
    Integer,
    /// Numbers.
    Decimal,
    /// `true` and `false` (JSON's, or the words).
    Bool,
    /// Dates without a time.
    Date,
    /// Dates, some with a time.
    Timestamp,
    /// Dates with a time, some with a zone (`Z` or an offset after the time).
    TimestampZone,
    /// A JSON file's values, an object or an array among them (the rest JSON's strings, numbers
    /// and `true`/`false`).
    Json,
    /// Anything else, and a column with no value but NULL.
    Text,
}

/// What [`Infer`] found of one column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColumnGuess {
    pub kind: Kind,
    /// The longest value, in characters, as the file holds it.
    pub max_chars: usize,
    /// The values that were not NULL, and those that were.
    pub values: u64,
    pub nulls: u64,
    /// What its numbers ask of a number type (for [`Kind::Decimal`]).
    pub digits: Digits,
}

/// What a column's numbers ask of a number type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Digits {
    /// The most digits before the point, leading zeros not counted.
    pub whole: usize,
    /// The most digits after the point, trailing zeros not counted.
    pub fraction: usize,
    /// A number is written with an exponent (`1e308`), or is a word (`NaN`, `Infinity`).
    pub float: bool,
    /// A number is a word (`NaN`, `Infinity`).
    pub word: bool,
    /// A number a double does not keep as written: more digits than a double keeps, or past its
    /// range.
    pub past_double: bool,
}

impl Digits {
    /// Takes in a number with a point and no grouping, as [`number`] gives it or JSON writes it.
    fn add(&mut self, n: &str) {
        let unsigned = n.strip_prefix(['-', '+']).unwrap_or(n);
        if !unsigned.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
            (self.float, self.word) = (true, true);
            return;
        }
        match unsigned.split_once(['e', 'E']) {
            Some(_) => self.float = true,
            None => {
                let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
                self.whole = self.whole.max(whole.trim_start_matches('0').len());
                self.fraction = self.fraction.max(fraction.trim_end_matches('0').len());
            }
        }
        if !self.past_double {
            self.past_double = !kept_by_double(n);
        }
    }
}

/// `n` read as a double and written back as briefly as it reads the same has the same digits at
/// the same place: a double keeps it as written.
fn kept_by_double(n: &str) -> bool {
    let written = significant(n);
    n.parse::<f64>().is_ok_and(|f| f.is_finite() && written.is_some() && written == significant(&format!("{f:e}")))
}

/// The significant digits of a number written with digits, a point and an exponent, and the power
/// of ten of the first of them (`-0.0120e3` → `("12", 1)`); zero is `("", 0)`.
fn significant(n: &str) -> Option<(String, i64)> {
    let unsigned = n.strip_prefix(['-', '+']).unwrap_or(n);
    let (mantissa, exponent) = unsigned.split_once(['e', 'E']).unwrap_or((unsigned, "0"));
    let exponent: i64 = exponent.parse().ok()?;
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let all = format!("{whole}{fraction}");
    let from_first = all.trim_start_matches('0');
    let digits = from_first.trim_end_matches('0');
    if digits.is_empty() {
        return Some((String::new(), 0));
    }
    let len = |s: &str| i64::try_from(s.len()).unwrap_or(i64::MAX);
    let leading = len(&all).saturating_sub(len(from_first));
    Some((digits.to_owned(), len(whole).saturating_sub(leading).saturating_sub(1).saturating_add(exponent)))
}

/// One column's values seen one at a time ([`Infer::add`]); [`Infer::guess`] says what they are.
#[derive(Clone, Debug)]
pub struct Infer {
    read_as: ReadAs,
    integer: bool,
    decimal: bool,
    boolean: bool,
    date: bool,
    timestamp: bool,
    /// A timestamp seen has a zone after its time.
    zoned: bool,
    /// An object or an array seen (only a JSON file has them).
    json: bool,
    digits: Digits,
    max_chars: usize,
    values: u64,
    nulls: u64,
}

impl Infer {
    pub fn new(read_as: ReadAs) -> Infer {
        Infer {
            read_as,
            integer: true,
            decimal: true,
            boolean: true,
            date: true,
            timestamp: true,
            zoned: false,
            json: false,
            digits: Digits::default(),
            max_chars: 0,
            values: 0,
            nulls: 0,
        }
    }

    pub fn add(&mut self, value: &RawValue) {
        let text = match value {
            RawValue::Null => {
                self.nulls = self.nulls.saturating_add(1);
                return;
            }
            RawValue::Text(t) | RawValue::Number(t) | RawValue::Json(t) => t.as_str(),
            RawValue::Bool(b) => {
                if *b {
                    "true"
                } else {
                    "false"
                }
            }
        };
        self.values = self.values.saturating_add(1);
        self.max_chars = self.max_chars.max(text.chars().count());
        let is_json = matches!(value, RawValue::Json(_));
        let n = match value {
            RawValue::Number(n) => Some(n.clone()),
            RawValue::Text(t) if written_as_text(t) => None,
            RawValue::Text(t) => number(t, self.read_as.decimal).ok(),
            _ => None,
        };
        self.decimal &= n.is_some();
        if self.decimal
            && let Some(n) = n.as_deref()
        {
            self.digits.add(n);
        }
        self.integer &= n.as_deref().is_some_and(|n| n.parse::<i64>().is_ok());
        self.boolean &= matches!(value, RawValue::Bool(_)) || ["true", "false"].iter().any(|w| text.trim().eq_ignore_ascii_case(w));
        let iso = match value {
            RawValue::Text(t) => date_time(t, self.read_as.dates).ok().filter(|d| is_iso_date(d)),
            _ => None,
        };
        self.timestamp &= iso.is_some();
        self.zoned |= iso.as_deref().is_some_and(has_zone);
        self.date &= iso.as_deref().is_some_and(|d| d.trim().len() == 10);
        self.json |= is_json;
    }

    pub fn guess(&self) -> ColumnGuess {
        let kind = if self.values == 0 {
            Kind::Text
        } else if self.integer {
            Kind::Integer
        } else if self.decimal {
            Kind::Decimal
        } else if self.boolean {
            Kind::Bool
        } else if self.date {
            Kind::Date
        } else if self.timestamp && self.zoned {
            Kind::TimestampZone
        } else if self.timestamp {
            Kind::Timestamp
        } else if self.json {
            Kind::Json
        } else {
            Kind::Text
        };
        ColumnGuess { kind, max_chars: self.max_chars, values: self.values, nulls: self.nulls, digits: self.digits }
    }
}

/// A number a number column would not keep as written: a `0` before another digit (`007`, a
/// postal code, an account number) or a `+` (`+3725551234`, a phone number). Its column is text.
fn written_as_text(text: &str) -> bool {
    let t = text.trim();
    let unsigned = t.strip_prefix('-').unwrap_or(t);
    t.starts_with('+') || (unsigned.starts_with('0') && unsigned.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
}

/// An ISO date and time ([`is_iso_date`]) whose time (`HH:MM`, seconds and a fraction optional)
/// ends in a zone and nothing else: `Z`, or an offset (`+05:30`, `-0500`, `+05`), one space before
/// it allowed.
fn has_zone(text: &str) -> bool {
    let b = text.trim().as_bytes().get(11..).unwrap_or_default();
    let digits = |b: &[u8], n: usize| b.len() >= n && b.iter().take(n).all(u8::is_ascii_digit);
    if !(digits(b, 2) && b.get(2) == Some(&b':') && digits(b.get(3..).unwrap_or_default(), 2)) {
        return false;
    }
    let mut at = 5;
    if b.get(at) == Some(&b':') && digits(b.get(at + 1..).unwrap_or_default(), 2) {
        at += 3;
        if b.get(at) == Some(&b'.') {
            at += 1;
            while b.get(at).is_some_and(u8::is_ascii_digit) {
                at += 1;
            }
        }
    }
    let mut zone = b.get(at..).unwrap_or_default();
    if let Some(rest) = zone.strip_prefix(b" ") {
        zone = rest;
    }
    match zone {
        [b'Z' | b'z'] => true,
        [b'+' | b'-', h1, h2, rest @ ..] if h1.is_ascii_digit() && h2.is_ascii_digit() => match rest {
            [] => true,
            [b':', m1, m2] | [m1, m2] => m1.is_ascii_digit() && m2.is_ascii_digit(),
            _ => false,
        },
        _ => false,
    }
}

/// `YYYY-MM-DD` at the start of `text`, nothing or a time after it.
fn is_iso_date(text: &str) -> bool {
    let b = text.trim().as_bytes();
    let digits = |r: std::ops::Range<usize>| b.get(r).is_some_and(|s| s.iter().all(u8::is_ascii_digit));
    digits(0..4)
        && b.get(4) == Some(&b'-')
        && digits(5..7)
        && b.get(7) == Some(&b'-')
        && digits(8..10)
        && b.get(10).is_none_or(|c| matches!(*c, b' ' | b'T'))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::formats::convert::{DateOrder, Decimal};

    fn guess(values: &[RawValue], read_as: ReadAs) -> Kind {
        let mut i = Infer::new(read_as);
        for v in values {
            i.add(v);
        }
        i.guess().kind
    }

    fn texts(values: &[&str]) -> Vec<RawValue> {
        values.iter().map(|v| if v.is_empty() { RawValue::Null } else { RawValue::Text((*v).to_owned()) }).collect()
    }

    #[test]
    fn infer_classes_per_column() {
        let comma = ReadAs { decimal: Decimal::Comma, dates: DateOrder::Dmy };
        let point = ReadAs::default();
        assert_eq!(guess(&texts(&["1", "", "-42", "1.234"]), comma), Kind::Integer, "a point groups thousands");
        assert_eq!(guess(&texts(&["1", "3,50"]), comma), Kind::Decimal);
        assert_eq!(guess(&texts(&["1", "3,50"]), point), Kind::Text);
        assert_eq!(guess(&texts(&["99999999999999999999"]), point), Kind::Decimal, "past 64 bits");
        assert_eq!(guess(&texts(&["true", "FALSE"]), point), Kind::Bool);
        assert_eq!(guess(&[RawValue::Bool(true), RawValue::Null], point), Kind::Bool);
        assert_eq!(guess(&texts(&["01.03.2026", "28.02.2026"]), comma), Kind::Date);
        assert_eq!(guess(&texts(&["01.03.2026", "28.02.2026 13:45"]), comma), Kind::Timestamp);
        // A time with `Z` or an offset after it: the instant is kept only with its zone.
        let iso = ReadAs { decimal: Decimal::Point, dates: DateOrder::Ymd };
        assert_eq!(guess(&texts(&["2026-03-01T10:00:00Z", "2026-03-01T10:00:00-05:00"]), iso), Kind::TimestampZone);
        assert_eq!(guess(&texts(&["2026-03-01 10:00:00", "2026-03-01T10:00:00+0530"]), iso), Kind::TimestampZone);
        assert_eq!(guess(&texts(&["2026-03-01 10:00:00", "2026-03-02"]), iso), Kind::Timestamp);
        // A `+` or `-` that is not an offset right after the time is no zone.
        for v in ["2024-01-02 10:00 - note", "2024-01-02 - 2024-01-05", "2024-01-02T10:00:00 -", "2024-01-02 10:00-x", "2024-01-02 Z"] {
            assert_ne!(guess(&texts(&[v]), iso), Kind::TimestampZone, "{v}");
        }
        for v in ["2026-03-01 10:00:00 +05:00", "2026-03-01T10:00:00.5-05", "2026-03-01T10:00z", "2026-03-01 10:00:00.123456+0530"] {
            assert_eq!(guess(&texts(&[v]), iso), Kind::TimestampZone, "{v}");
        }
        assert_eq!(guess(&texts(&["31.02.2026"]), comma), Kind::Text, "no such day");
        assert_eq!(guess(&texts(&["2026-03-01"]), point), Kind::Date);
        assert_eq!(guess(&[RawValue::Json("{\"a\": 1}".into()), RawValue::Json("[]".into())], point), Kind::Json);
        assert_eq!(guess(&[RawValue::Number("12345678901234567890.5".into())], point), Kind::Decimal);
        assert_eq!(guess(&texts(&["Ann", "1"]), point), Kind::Text);
        assert_eq!(guess(&texts(&["", ""]), point), Kind::Text, "only NULLs");
        let mut i = Infer::new(point);
        for v in texts(&["héllo", "", "a"]) {
            i.add(&v);
        }
        assert_eq!(i.guess(), ColumnGuess { kind: Kind::Text, max_chars: 5, values: 2, nulls: 1, digits: Digits::default() });
    }

    /// A JSON file's column with an object or an array in it is JSON, whatever else it holds: its
    /// strings, numbers and `true`/`false` are JSON values of the column, not text.
    #[test]
    fn a_column_with_an_object_or_an_array_is_json() {
        let point = ReadAs::default();
        let doc = [RawValue::Json("{\"a\": 1}".into()), RawValue::Text("text".into()), RawValue::Null, RawValue::Json("[]".into())];
        assert_eq!(guess(&doc, point), Kind::Json);
        assert_eq!(guess(&[RawValue::Number("1".into()), RawValue::Json("[1]".into()), RawValue::Bool(true)], point), Kind::Json);
        assert_eq!(guess(&texts(&["{\"a\": 1}", "[]"]), point), Kind::Text, "a CSV's text is text");
    }

    /// A number written with a leading zero or a plus sign (a postal code, an account number, a
    /// phone number) is text: a number column would drop the zeros and the sign.
    #[test]
    fn leading_zeros_and_a_plus_keep_a_column_text() {
        let point = ReadAs::default();
        assert_eq!(guess(&texts(&["007", "123"]), point), Kind::Text);
        assert_eq!(guess(&texts(&["+3725551234"]), point), Kind::Text);
        assert_eq!(guess(&texts(&["-01.5"]), point), Kind::Text);
        assert_eq!(guess(&texts(&["0", "0.5", "-0.25", "10"]), point), Kind::Decimal);
        assert_eq!(guess(&texts(&["0", "10", "-3"]), point), Kind::Integer);
    }

    proptest! {
        #[test]
        fn infer_never_panics(values in prop::collection::vec(".{0,20}", 0..10)) {
            let mut i = Infer::new(ReadAs { decimal: Decimal::Comma, dates: DateOrder::Mdy });
            for v in values {
                i.add(&RawValue::Text(v));
            }
            let _ = i.guess();
        }
    }
}
