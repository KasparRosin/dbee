//! What a file looks like, guessed from its first lines: a CSV file's delimiter, and for any file
//! the decimal mark of its numbers and the order of its dates. The import page shows each guess,
//! and the user can change it.

use super::convert::{DateOrder, Decimal, date_orders};
use super::csv::Delimiter;

/// What [`sniff_csv`] and [`sniff_values`] found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sniffed {
    pub delimiter: Delimiter,
    pub decimal: Decimal,
    pub dates: DateOrder,
    /// Dates were found that every order the guess was made between reads as real dates (every
    /// day 12 or less): the order is a guess.
    pub dates_ambiguous: bool,
}

/// The most lines of a sample [`sniff_csv`] looks at.
pub const SNIFF_LINES: usize = 200;

/// A CSV file's delimiter, decimal mark and date order from `sample`, its first lines (a line cut
/// at the sample's end is left out).
///
/// The delimiter is the one of comma, semicolon and tab that splits the most lines outside quotes
/// into the same number of fields (more than one); with none, a comma. The marks and dates are then
/// read from the fields ([`sniff_values`]).
pub fn sniff_csv(sample: &str) -> Sniffed {
    let lines: Vec<&str> = sample.lines().take(SNIFF_LINES).collect();
    let complete = if sample.ends_with('\n') || lines.len() <= 1 { lines.len() } else { lines.len() - 1 };
    let lines = lines.get(..complete).unwrap_or_default();
    let mut best: Option<(usize, Delimiter)> = None;
    for d in Delimiter::ALL {
        let counts: Vec<usize> = lines.iter().map(|l| fields_in(l, d.byte())).collect();
        // The field count most lines have, and how many have it.
        let Some(first) = counts.first().copied() else { continue };
        let same = counts.iter().filter(|n| **n == first).count();
        if first > 1 && best.is_none_or(|(n, _)| same > n) {
            best = Some((same, d));
        }
    }
    let delimiter = best.map(|(_, d)| d).unwrap_or_default();
    let fields: Vec<&str> = lines.iter().skip(1).flat_map(|l| split(l, delimiter.byte())).collect();
    Sniffed { delimiter, ..sniff_values(fields.into_iter()) }
}

/// The fields of one line split at `d` outside quotes, their quotes left on.
fn split(line: &str, d: u8) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    for (i, b) in line.bytes().enumerate() {
        match b {
            b'"' => quoted = !quoted,
            b if b == d && !quoted => {
                out.push(line.get(start..i).unwrap_or_default());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(line.get(start..).unwrap_or_default());
    out
}

fn fields_in(line: &str, d: u8) -> usize {
    split(line, d).len()
}

/// The decimal mark and date order of `values` (a file's fields, or a JSON file's strings).
///
/// A decimal comma when more values read as numbers with a comma as the mark (`12,50`,
/// `1.234,50`) than with a point (`12.50`, `1,234.50`); a value both read alike (`1.234`) counts
/// for neither. Dates (`01.02.2026`, `2/1/2026`, `2026-02-01`): the first order of year first, day
/// first and month first that reads every one as a real date; when several do, the guess prefers
/// day first for dates with dots or a file with a decimal comma, else month first, and is
/// ambiguous.
pub fn sniff_values<'a>(values: impl Iterator<Item = &'a str> + Clone) -> Sniffed {
    let (mut comma, mut point) = (0usize, 0usize);
    let mut dots = false;
    for v in values.clone() {
        let v = v.trim().trim_matches('"');
        let as_comma = super::convert::number(v, Decimal::Comma);
        let as_point = super::convert::number(v, Decimal::Point);
        match (as_comma, as_point) {
            (Ok(c), Ok(p)) if c == p => {}
            (Ok(_), Err(_)) => comma += 1,
            (Err(_), Ok(_)) => point += 1,
            // Both read, differently (`1,234`): no vote.
            _ => {}
        }
        dots |= v.as_bytes().get(2) == Some(&b'.') || v.as_bytes().get(1) == Some(&b'.');
    }
    let decimal = if comma > point { Decimal::Comma } else { Decimal::Point };
    let ([ymd, dmy, mdy], any) = date_orders(values.map(|v| v.trim().trim_matches('"')));
    let (dates, dates_ambiguous) = match (any, ymd, dmy, mdy) {
        (false, ..) => (DateOrder::Ymd, false),
        (true, true, _, _) => (DateOrder::Ymd, false),
        (true, false, true, true) => (if dots || decimal == Decimal::Comma { DateOrder::Dmy } else { DateOrder::Mdy }, true),
        (true, false, true, false) => (DateOrder::Dmy, false),
        (true, false, false, true) => (DateOrder::Mdy, false),
        // No order reads them all: the most usual for the file.
        (true, false, false, false) => (if dots || decimal == Decimal::Comma { DateOrder::Dmy } else { DateOrder::Ymd }, false),
    };
    Sniffed { delimiter: Delimiter::default(), decimal, dates, dates_ambiguous }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn sniff_semicolon_decimal_comma_day_first() {
        let sample =
            "id;product;price;valid_from;note\n1;Coffee;3,50;01.03.2026;\"house; blend\"\n2;Tea;12,00;15.03.2026;\n3;Cake;1.234,50;28.02.2026;x\n";
        assert_eq!(
            sniff_csv(sample),
            Sniffed { delimiter: Delimiter::Semicolon, decimal: Decimal::Comma, dates: DateOrder::Dmy, dates_ambiguous: false }
        );
        let sample = "id,price,day\n1,3.50,2026-03-01\n2,1234.5,2026-03-15\n";
        assert_eq!(
            sniff_csv(sample),
            Sniffed { delimiter: Delimiter::Comma, decimal: Decimal::Point, dates: DateOrder::Ymd, dates_ambiguous: false }
        );
        let sample = "a\tb\n1\t03/15/2026\n2\t12/31/2026\n";
        assert_eq!(sniff_csv(sample), Sniffed { delimiter: Delimiter::Tab, decimal: Decimal::Point, dates: DateOrder::Mdy, dates_ambiguous: false });
        // The last line cut by the sample's end is left out; one column: a comma.
        assert_eq!(sniff_csv("a;b\n1;2\n3;4\n5").delimiter, Delimiter::Semicolon);
        assert_eq!(sniff_csv("name\nAnn\nBo\n").delimiter, Delimiter::Comma);
        assert_eq!(sniff_csv(""), Sniffed::default());
    }

    #[test]
    fn dates_ambiguous_is_reported() {
        let s = sniff_values(["01.02.2026", "03.04.2026"].into_iter());
        assert_eq!((s.dates, s.dates_ambiguous), (DateOrder::Dmy, true), "dots: day first, a guess");
        let s = sniff_values(["01/02/2026", "03/04/2026"].into_iter());
        assert_eq!((s.dates, s.dates_ambiguous), (DateOrder::Mdy, true), "slashes and a point: month first, a guess");
        let s = sniff_values(["01/02/2026", "3,5"].into_iter());
        assert_eq!((s.dates, s.dates_ambiguous, s.decimal), (DateOrder::Dmy, true, Decimal::Comma));
        let s = sniff_values(["01/02/2026", "13/02/2026"].into_iter());
        assert_eq!((s.dates, s.dates_ambiguous), (DateOrder::Dmy, false), "one day past 12 settles it");
        let s = sniff_values(["2026-02-01", "text"].into_iter());
        assert_eq!((s.dates, s.dates_ambiguous), (DateOrder::Ymd, false));
        let s = sniff_values(["no", "dates"].into_iter());
        assert_eq!((s.dates, s.dates_ambiguous, s.decimal), (DateOrder::Ymd, false, Decimal::Point));
    }

    proptest! {
        #[test]
        fn sniffers_never_panic(sample in ".{0,200}", lines in prop::collection::vec("[0-9a-z,;\t\".:/ -]{0,30}", 0..10)) {
            let _ = sniff_csv(&sample);
            let _ = sniff_csv(&lines.join("\n"));
            let _ = sniff_values(lines.iter().map(String::as_str));
        }
    }
}
