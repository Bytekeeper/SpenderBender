//! The program logic. It prints nothing and knows nothing of HTTP: the command line
//! (crates/spenben) and the server (crates/server) only translate to and from these calls.

pub mod db;
pub mod export;
pub mod import;
pub mod invoices;
mod learn;
pub mod link;
pub mod receipts;
pub mod report;
pub mod settings;
pub mod sorting;
pub mod statements;
pub mod store;

pub use store::Dirs;
