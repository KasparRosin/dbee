//! Where a writer puts its text.

use std::convert::Infallible;

/// Where a format's writer puts its text, a piece at a time: a file being exported (the counting
/// file writer of `dbee-transfer`), the clipboard's budgeted text, or a `String`. A write that
/// fails stops the writer, which passes the error on.
pub trait Sink {
    type Error;

    fn push_str(&mut self, s: &str) -> Result<(), Self::Error>;

    /// An ASCII byte (a delimiter, quote or line break).
    fn push_byte(&mut self, b: u8) -> Result<(), Self::Error> {
        let one = [b];
        self.push_str(std::str::from_utf8(&one).unwrap_or_default())
    }
}

impl Sink for String {
    type Error = Infallible;

    fn push_str(&mut self, s: &str) -> Result<(), Infallible> {
        String::push_str(self, s);
        Ok(())
    }

    fn push_byte(&mut self, b: u8) -> Result<(), Infallible> {
        self.push(char::from(b));
        Ok(())
    }
}
