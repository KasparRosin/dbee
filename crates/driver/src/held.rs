//! What a result held in memory needs, beside each value's shown text, to write the value as the
//! SQL literal of its own type, for an engine whose values each keep a type of their own whatever
//! their column declares (SQLite): [`HeldLiterals`].
//!
//! A held cell costs one byte more (its [`Stored`] class). A value whose shown text cannot give
//! its literal costs its literal as well, with its place: a real whose shown digits do not read
//! back as the same number, and text that is not UTF-8 or holds a NUL. The drivers count both
//! against the result's byte cap ([`HeldLiterals::cell_cost`]).

use dbee_sql::Dialect;

/// A value's storage class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stored {
    Null,
    Integer,
    Real,
    Text,
    Blob,
}

/// For each held cell, row by row, its [`Stored`] class, and the literal of each value whose shown
/// text cannot give it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeldLiterals {
    width: usize,
    classes: Vec<Stored>,
    /// (cell index, literal), by index.
    exact: Vec<(u32, String)>,
}

/// Why a held value has no literal.
const NOT_HELD: &str = "the result holds no storage class for this value";

impl HeldLiterals {
    /// None yet, for rows of `width` cells.
    pub fn new(width: usize) -> HeldLiterals {
        HeldLiterals { width, ..HeldLiterals::default() }
    }

    /// What a cell adds: its class, and its `exact` literal with its place when it has one.
    pub fn cell_cost(exact: Option<&str>) -> usize {
        size_of::<Stored>().saturating_add(exact.map_or(0, |e| size_of::<(u32, String)>().saturating_add(e.len())))
    }

    /// What these hold, as [`HeldLiterals::cell_cost`] counts it.
    pub fn cost(&self) -> usize {
        self.exact.iter().fold(self.classes.len().saturating_mul(size_of::<Stored>()), |sum, (_, e)| {
            sum.saturating_add(size_of::<(u32, String)>()).saturating_add(e.len())
        })
    }

    /// Adds one row's cells, each its class and the literal its shown text cannot give. A row of
    /// another width, or a place past `u32`, is not added: its values then have no literal.
    pub fn push_row(&mut self, cells: Vec<(Stored, Option<String>)>) {
        if cells.len() != self.width {
            return;
        }
        let Some(end) = self.classes.len().checked_add(cells.len()).and_then(|end| u32::try_from(end).ok()) else { return };
        let start = end.saturating_sub(u32::try_from(cells.len()).unwrap_or(u32::MAX));
        for (i, (class, exact)) in cells.into_iter().enumerate() {
            self.classes.push(class);
            if let Some(exact) = exact {
                self.exact.push((start.saturating_add(u32::try_from(i).unwrap_or(u32::MAX)), exact));
            }
        }
    }

    /// The rows held.
    pub fn rows(&self) -> usize {
        self.classes.len().checked_div(self.width).unwrap_or(0)
    }

    /// The literal of the value at `row`, `column` whose shown text is `shown`; `None` for NULL.
    /// An integer is its decimal and a blob its `X'…'`, as shown; a real its exact literal or its
    /// shown text; text its exact literal or the dialect's string literal of the shown text.
    pub fn literal(&self, row: usize, column: usize, shown: Option<&str>) -> Result<Option<String>, String> {
        let at = row.checked_mul(self.width).and_then(|i| i.checked_add(column)).filter(|_| column < self.width);
        let class = at.and_then(|at| self.classes.get(at)).ok_or(NOT_HELD)?;
        let exact = at
            .and_then(|at| u32::try_from(at).ok())
            .and_then(|at| self.exact.binary_search_by_key(&at, |(i, _)| *i).ok())
            .and_then(|i| self.exact.get(i))
            .map(|(_, e)| e.clone());
        let shown = || shown.map(str::to_owned).ok_or_else(|| NOT_HELD.to_owned());
        Ok(match class {
            Stored::Null => None,
            Stored::Integer | Stored::Blob => Some(shown()?),
            Stored::Real => Some(match exact {
                Some(e) => e,
                None => shown()?,
            }),
            Stored::Text => Some(match exact {
                Some(e) => e,
                None => Dialect::Sqlite.literal(&shown()?).map_err(|e| e.to_string())?,
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_class_gives_its_literal() {
        let mut h = HeldLiterals::new(3);
        h.push_row(vec![(Stored::Integer, None), (Stored::Real, Some("0.30000000000000004".into())), (Stored::Text, None)]);
        h.push_row(vec![(Stored::Blob, None), (Stored::Null, None), (Stored::Text, Some("CAST(X'FF' AS TEXT)".into()))]);
        h.push_row(vec![(Stored::Null, None)]);
        assert_eq!(h.rows(), 2);
        assert_eq!(h.literal(0, 0, Some("42")).unwrap().as_deref(), Some("42"));
        assert_eq!(h.literal(0, 1, Some("0.3")).unwrap().as_deref(), Some("0.30000000000000004"));
        assert_eq!(h.literal(0, 2, Some("it's")).unwrap().as_deref(), Some("'it''s'"));
        assert_eq!(h.literal(1, 0, Some("X'00'")).unwrap().as_deref(), Some("X'00'"));
        assert_eq!(h.literal(1, 1, None).unwrap(), None);
        assert_eq!(h.literal(1, 2, Some("\u{FFFD}")).unwrap().as_deref(), Some("CAST(X'FF' AS TEXT)"));
        assert!(h.literal(2, 0, None).is_err());
        assert!(h.literal(0, 3, Some("x")).is_err());
        assert!(h.literal(usize::MAX, usize::MAX, Some("x")).is_err());
        assert_eq!(h.cost(), 6 + 2 * size_of::<(u32, String)>() + 19 + 19);
    }
}
