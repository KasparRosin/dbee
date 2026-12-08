//! A file's value converted to the text a column of its type takes: a decimal comma made a point,
//! a date in the file's order made ISO (`2026-02-01`). Only number and date-time columns are
//! converted; every other value goes to the server as the file holds it, and the server stores it
//! by its own rules (the preview shows what it stored).

use std::fmt;

use super::read::RawValue;
use crate::cell::TypeClass;

/// The decimal mark of a file's numbers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Decimal {
    /// `12.50`, thousands as `,` or a space: `1,234.50`.
    #[default]
    Point,
    /// `12,50`, thousands as `.` or a space: `1.234,50`.
    Comma,
}

/// The order of the day, month and year in a file's dates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DateOrder {
    /// `2026-02-01`.
    #[default]
    Ymd,
    /// `01.02.2026`: the first of February.
    Dmy,
    /// `02/01/2026`: the first of February.
    Mdy,
}

/// How a file's numbers and dates are read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadAs {
    pub decimal: Decimal,
    pub dates: DateOrder,
}

/// Why a value cannot go into its column, in words for the import page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConvertError(pub String);

impl fmt::Display for ConvertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConvertError {}

/// The most of a value a message quotes.
const QUOTED: usize = 40;

/// `v` for a message: in quotes, cut after [`QUOTED`] characters.
fn quoted(v: &str) -> String {
    match v.char_indices().nth(QUOTED) {
        Some((end, _)) => format!("\"{}…\"", v.get(..end).unwrap_or_default()),
        None => format!("{v:?}"),
    }
}

/// `value` as a column of `class` takes it: `None` for NULL. A number column's text is a number
/// with a point (`1.234,50` → `1234.50` with a decimal comma), a date-time column's date part in
/// ISO order (`01.02.2026` → `2026-02-01` day first, a time after it kept). A JSON `true`/`false`
/// is `true`/`false`; a number from JSON is kept exactly as written. A true/false column takes
/// JSON's `true`/`false` and the words `true`/`false` (any case) as `1`/`0`, which every engine
/// reads as true and false (MySQL's `TINYINT(1)` and SQLite's numbers take no word). Anything else
/// is the file's text.
pub fn convert(value: &RawValue, class: TypeClass, read_as: ReadAs) -> Result<Option<String>, ConvertError> {
    let one_or_zero = |b: bool| Ok(Some(if b { "1" } else { "0" }.to_owned()));
    let text = match value {
        RawValue::Null => return Ok(None),
        // JSON's own numbers already have a point and no grouping.
        RawValue::Number(n) => return Ok(Some(n.clone())),
        RawValue::Bool(b) if class == TypeClass::Bool => return one_or_zero(*b),
        RawValue::Bool(b) => return Ok(Some(if *b { "true" } else { "false" }.to_owned())),
        RawValue::Json(j) => return Ok(Some(j.clone())),
        RawValue::Text(t) => t,
    };
    match class {
        TypeClass::Bool if text.trim().eq_ignore_ascii_case("true") => one_or_zero(true),
        TypeClass::Bool if text.trim().eq_ignore_ascii_case("false") => one_or_zero(false),
        TypeClass::Number => number(text, read_as.decimal).map(Some),
        TypeClass::DateTime => date_time(text, read_as.dates).map(Some),
        _ => Ok(Some(text.clone())),
    }
}

/// [`convert`] for a value of a file, `json_file` when it is a JSON or JSON Lines file: there a
/// JSON string going into a JSON column is that string as JSON (`"123"`, quoted and escaped), not
/// the JSON its characters spell, so the column gets back the value dbee's export wrote (a JSON
/// column's string is written as a JSON string). JSON `null` is SQL NULL, as in every column. A
/// CSV file's text is the column's JSON as written.
pub fn convert_from(value: &RawValue, class: TypeClass, read_as: ReadAs, json_file: bool) -> Result<Option<String>, ConvertError> {
    match value {
        RawValue::Text(t) if json_file && class == TypeClass::Json => Ok(Some(super::json::string(t))),
        _ => convert(value, class, read_as),
    }
}

/// The words a number column takes as they are (the float values Postgres and SQLite know).
const NUMBER_WORDS: &[&str] = &["NaN", "Infinity", "-Infinity", "inf", "-inf"];

/// `text` as a number with a point and no grouping: an optional sign, digits grouped by threes with
/// the mark that is not the decimal one (or a space), the decimal mark and digits, an exponent.
pub fn number(text: &str, decimal: Decimal) -> Result<String, ConvertError> {
    let t = text.trim();
    if NUMBER_WORDS.iter().any(|w| t.eq_ignore_ascii_case(w)) {
        return Ok(t.to_owned());
    }
    let bad = || ConvertError(format!("{} is not a number", quoted(text)));
    let (mark, group) = match decimal {
        Decimal::Point => ('.', ','),
        Decimal::Comma => (',', '.'),
    };
    let (sign, rest) = match t.strip_prefix(['-', '+']) {
        Some(rest) => (t.get(..1).unwrap_or_default(), rest),
        None => ("", t),
    };
    let (mantissa, exponent) = match rest.find(['e', 'E']) {
        Some(at) => (rest.get(..at).unwrap_or_default(), Some(rest.get(at + 1..).unwrap_or_default())),
        None => (rest, None),
    };
    let (whole, fraction) = match mantissa.split_once(mark) {
        Some((w, f)) => (w, Some(f)),
        None => (mantissa, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    // Grouping: by the other mark or a space (also a no-break one), groups of three after the first.
    let separators = [group, ' ', '\u{a0}', '\u{202f}'];
    let whole_digits: String = if whole.contains(separators) {
        let mut parts = whole.split(separators);
        let first = parts.next().unwrap_or_default();
        if !digits(first) || first.len() > 3 {
            return Err(bad());
        }
        let mut all = first.to_owned();
        for part in parts {
            if part.len() != 3 || !digits(part) {
                return Err(bad());
            }
            all.push_str(part);
        }
        // One kind of separator only.
        let used: Vec<char> = whole.chars().filter(|c| separators.contains(c)).collect();
        if used.windows(2).any(|w| w.first() != w.get(1)) {
            return Err(bad());
        }
        all
    } else {
        whole.to_owned()
    };
    let whole_ok = digits(&whole_digits) || (whole_digits.is_empty() && fraction.is_some_and(digits));
    if !whole_ok || fraction.is_some_and(|f| !digits(f)) {
        return Err(bad());
    }
    let mut out = format!("{sign}{whole_digits}");
    if let Some(f) = fraction {
        if whole_digits.is_empty() {
            out.push('0');
        }
        out.push('.');
        out.push_str(f);
    }
    if let Some(e) = exponent {
        let digits_of = e.strip_prefix(['-', '+']).unwrap_or(e);
        if !digits(digits_of) {
            return Err(bad());
        }
        out.push('e');
        out.push_str(e);
    }
    Ok(out)
}

/// A date in a file, found at the start of a value: its year, month and day as written, and the
/// bytes it takes.
fn date_at(text: &str, order: DateOrder) -> Option<(u32, u32, u32, usize)> {
    let ([(a, al), (m, ml), (c, cl)], i) = date_parts(text)?;
    let (y, mo, d) = match order {
        DateOrder::Ymd if al == 4 && ml <= 2 && cl <= 2 => (a, m, c),
        DateOrder::Dmy if al <= 2 && ml <= 2 && cl == 4 => (c, m, a),
        DateOrder::Mdy if al <= 2 && ml <= 2 && cl == 4 => (c, a, m),
        _ => return None,
    };
    Some((y, mo, d, i))
}

/// Three numbers of one to four digits at the start of `text`, separated by the same one of `.`,
/// `/` and `-`, with nothing or a time (after a space or `T`) after them: each number with its
/// count of digits, and the bytes they take.
fn date_parts(text: &str) -> Option<([(u32, usize); 3], usize)> {
    let b = text.as_bytes();
    // Up to three numbers separated by one of `.`, `/` and `-`, the same twice.
    let mut parts: Vec<(u32, usize)> = Vec::with_capacity(3);
    let mut i = 0usize;
    let mut sep: Option<u8> = None;
    for k in 0..3 {
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) && i - start < 4 {
            i += 1;
        }
        let len = i - start;
        if len == 0 {
            return None;
        }
        let n = text.get(start..i)?.parse::<u32>().ok()?;
        parts.push((n, len));
        if k < 2 {
            let s = *b.get(i)?;
            if !matches!(s, b'.' | b'/' | b'-') || sep.is_some_and(|x| x != s) {
                return None;
            }
            sep = Some(s);
            i += 1;
        }
    }
    // What follows the date: nothing, or a time after a space or `T`.
    if b.get(i).is_some_and(|c| !matches!(*c, b' ' | b'T')) {
        return None;
    }
    Some((parts.try_into().ok()?, i))
}

/// The days of month `m` of year `y`; 0 for a month that is not one.
fn days_in(y: u32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400) => 29,
        2 => 28,
        _ => 0,
    }
}

/// `text` with a date at its start in `order` written as ISO `YYYY-MM-DD`, what follows it (a
/// time) kept; a date with its year first (`2026/02/01`) is read so in every order. A value with
/// no date at its start goes as it is (a time, or text the server reads by its own rules). A date
/// that does not exist (`31.02.2026`) is refused, and so are three numbers where a date would be
/// that the order does not read (`05/06/26`, `01.02.2026` year first): the server would read
/// them in its own order.
pub fn date_time(text: &str, order: DateOrder) -> Result<String, ConvertError> {
    let t = text.trim();
    let Some((y, m, d, len)) = date_at(t, order).or_else(|| date_at(t, DateOrder::Ymd)) else {
        if date_parts(t).is_some() {
            let words = match order {
                DateOrder::Ymd => "year first, as 2026-02-01",
                DateOrder::Dmy => "day first, as 01.02.2026",
                DateOrder::Mdy => "month first, as 02/01/2026",
            };
            return Err(ConvertError(format!("{} is not a date in the order chosen under DATES ({words})", quoted(text))));
        }
        return Ok(text.to_owned());
    };
    if m == 0 || d == 0 || d > days_in(y, m) {
        return Err(ConvertError(format!("{} is not a date: no day {d} in month {m} of {y}", quoted(text))));
    }
    Ok(format!("{y:04}-{m:02}-{d:02}{}", t.get(len..).unwrap_or_default()))
}

/// The dates at the start of `values`, read in each order: whether each order reads them all as
/// real dates, and whether any was found.
pub(crate) fn date_orders<'a>(values: impl Iterator<Item = &'a str>) -> ([bool; 3], bool) {
    let orders = [DateOrder::Ymd, DateOrder::Dmy, DateOrder::Mdy];
    let mut fits = [true; 3];
    let mut any = false;
    for v in values {
        let v = v.trim();
        let read: Vec<Option<bool>> = orders.iter().map(|o| date_at(v, *o).map(|(y, m, d, _)| m >= 1 && d >= 1 && d <= days_in(y, m))).collect();
        if read.iter().all(Option::is_none) {
            continue;
        }
        any = true;
        for (fit, r) in fits.iter_mut().zip(read) {
            *fit &= r == Some(true);
        }
    }
    (fits, any)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn text(s: &str) -> RawValue {
        RawValue::Text(s.to_owned())
    }

    #[test]
    fn convert_12_50_and_1_234_50() {
        let comma = ReadAs { decimal: Decimal::Comma, dates: DateOrder::Dmy };
        let point = ReadAs::default();
        let n = |v: &str, r| convert(&text(v), TypeClass::Number, r);
        assert_eq!(n("12,50", comma), Ok(Some("12.50".into())));
        assert_eq!(n("1.234,50", comma), Ok(Some("1234.50".into())));
        assert_eq!(n("-1 234 567,5", comma), Ok(Some("-1234567.5".into())));
        assert_eq!(n("1.234", comma), Ok(Some("1234".into())), "a point groups thousands");
        assert_eq!(n(",5", comma), Ok(Some("0.5".into())));
        assert_eq!(n("1,234.50", point), Ok(Some("1234.50".into())));
        assert_eq!(n("12.50", point), Ok(Some("12.50".into())));
        assert_eq!(n("+3e-2", point), Ok(Some("+3e-2".into())));
        assert_eq!(n("1.5E10", point), Ok(Some("1.5e10".into())));
        assert_eq!(n(" 42 ", point), Ok(Some("42".into())));
        assert_eq!(n("NaN", point), Ok(Some("NaN".into())));
        for bad in ["12,50", "1,23.5", "abc", "", "1.2.3", "1e", "--1", "1,2345.0", "12 34"] {
            assert!(n(bad, point).is_err(), "{bad}");
        }
        assert_eq!(n("12.5", comma), Err(ConvertError("\"12.5\" is not a number".into())), "a point after a group that is not three digits");
        assert_eq!(n("1.234.5", comma).unwrap_err().to_string(), "\"1.234.5\" is not a number");
        // Only number and date-time columns are converted; NULL stays NULL.
        assert_eq!(convert(&text("12,50"), TypeClass::Text, comma), Ok(Some("12,50".into())));
        assert_eq!(convert(&RawValue::Null, TypeClass::Number, comma), Ok(None));
        // JSON's numbers and booleans as written.
        let exact = RawValue::Number("12345678901234567890.123456789".into());
        assert_eq!(convert(&exact, TypeClass::Number, comma), Ok(Some("12345678901234567890.123456789".into())));
        assert_eq!(convert(&RawValue::Bool(true), TypeClass::Bool, point), Ok(Some("1".into())));
        assert_eq!(convert(&RawValue::Text(" False".into()), TypeClass::Bool, point), Ok(Some("0".into())));
        assert_eq!(convert(&RawValue::Bool(false), TypeClass::Text, point), Ok(Some("false".into())));
        assert_eq!(convert(&RawValue::Json("{\"a\": 1}".into()), TypeClass::Json, point), Ok(Some("{\"a\": 1}".into())));
    }

    #[test]
    fn convert_01_02_2026_day_first() {
        let d = |v: &str, dates| convert(&text(v), TypeClass::DateTime, ReadAs { decimal: Decimal::Point, dates });
        assert_eq!(d("01.02.2026", DateOrder::Dmy), Ok(Some("2026-02-01".into())));
        assert_eq!(d("1/2/2026", DateOrder::Dmy), Ok(Some("2026-02-01".into())));
        assert_eq!(d("01.02.2026", DateOrder::Mdy), Ok(Some("2026-01-02".into())));
        assert_eq!(d("2026-02-01", DateOrder::Ymd), Ok(Some("2026-02-01".into())));
        assert_eq!(d("01.02.2026 13:45:10", DateOrder::Dmy), Ok(Some("2026-02-01 13:45:10".into())));
        assert_eq!(d("29.02.2024", DateOrder::Dmy), Ok(Some("2024-02-29".into())));
        // A year first is read so in every order; a time, or numbers not shaped as a date, go as
        // they are, for the server to read.
        assert_eq!(d("13:45", DateOrder::Dmy), Ok(Some("13:45".into())));
        assert_eq!(d("2026-02-01", DateOrder::Dmy), Ok(Some("2026-02-01".into())));
        assert_eq!(d("01.02-2026", DateOrder::Dmy), Ok(Some("01.02-2026".into())));
    }

    /// Three numbers where a date would be that the chosen order does not read are refused, not
    /// sent for the server to read in its own order; a date with its year first is read so in
    /// every order.
    #[test]
    fn a_date_the_order_does_not_read_is_refused() {
        for (v, order) in
            [("05/06/26", DateOrder::Dmy), ("01.02.2026", DateOrder::Ymd), ("13/01/2026 10:00", DateOrder::Ymd), ("1.2.3", DateOrder::Mdy)]
        {
            let e = date_time(v, order).unwrap_err();
            assert!(e.0.contains("is not a date in the order chosen under DATES"), "{v}: {e}");
        }
        assert_eq!(date_time("2026/02/01", DateOrder::Dmy), Ok("2026-02-01".into()));
        assert_eq!(date_time("2026.02.01 10:00", DateOrder::Mdy), Ok("2026-02-01 10:00".into()));
        assert_eq!(date_time("13:45", DateOrder::Dmy), Ok("13:45".into()), "a time");
        assert_eq!(date_time("2026-02", DateOrder::Dmy), Ok("2026-02".into()), "two numbers");
    }

    #[test]
    fn convert_31_02_2026_refused() {
        let d = |v: &str, dates| date_time(v, dates);
        assert_eq!(d("31.02.2026", DateOrder::Dmy), Err(ConvertError("\"31.02.2026\" is not a date: no day 31 in month 2 of 2026".into())));
        assert!(d("29.02.2025", DateOrder::Dmy).is_err());
        assert!(d("01.13.2026", DateOrder::Dmy).is_err());
        assert!(d("13/01/2026", DateOrder::Mdy).is_err());
        assert!(d("2026-00-10", DateOrder::Ymd).is_err());
        assert!(d("00.01.2026", DateOrder::Dmy).is_err());
    }

    proptest! {
        #[test]
        fn converters_never_panic(v in ".{0,30}", comma in any::<bool>(), order in 0usize..3) {
            let dates = [DateOrder::Ymd, DateOrder::Dmy, DateOrder::Mdy][order];
            let read_as = ReadAs { decimal: if comma { Decimal::Comma } else { Decimal::Point }, dates };
            for class in [TypeClass::Number, TypeClass::DateTime, TypeClass::Text] {
                let _ = convert(&RawValue::Text(v.clone()), class, read_as);
            }
            let _ = date_orders(std::iter::once(v.as_str()));
        }

        /// A number written with either mark converts to the same text.
        #[test]
        fn both_marks_give_the_same_number(whole in 0u64..10_000_000, fraction in 0u32..1000) {
            let point = format!("{whole}.{fraction:03}");
            let comma = format!("{whole},{fraction:03}");
            prop_assert_eq!(number(&point, Decimal::Point).unwrap(), number(&comma, Decimal::Comma).unwrap());
        }
    }
}
