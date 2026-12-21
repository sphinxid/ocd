//! SQLite storage compatible with the upstream opencode database (`core/src/database`).

pub mod artifact;
pub mod blob_files;
pub mod blob_migration;
pub mod codemode_repl;
pub mod db;
pub mod failure;
pub mod instruction_state;
pub mod kv;
pub mod migrate;
pub mod projector;
pub mod session;
pub mod space;
pub mod stored;

pub use db::Database;
