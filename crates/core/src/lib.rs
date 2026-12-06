//! dbee core (layer L0): cells, result sets, the schema model, grid text, copy formats, the file formats and the in-memory sort of a result.
//!
//! Plain values with serde shapes (camelCase); no database, no UI, and no file or network of its own: the file
//! readers read whatever `std::io::Read` they are given.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod cell;
pub mod copy;
pub mod display;
pub mod formats;
pub mod json;
pub mod schema;
pub mod sort;

pub use cell::{Cell, Column, DatabaseAfter, ResultSet, TypeClass};
pub use copy::CopyFormat;
pub use schema::{
    Catalog, ColumnDefault, ColumnInfo, FkAction, ForeignKey, ForeignKeyActions, Generated, IndexInfo, IndexPart, Operators, RelKind, SchemaInfo,
    TableInfo, TableRef, TableStructure, TriggerEvent, TriggerInfo, TriggerTiming, TypeOperators,
};
