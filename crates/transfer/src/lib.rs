//! dbee's export and import with its own code (layer L4, arch §1.1): handed an open connection,
//! it streams rows from it into a file in one of `dbee_core::formats`.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
