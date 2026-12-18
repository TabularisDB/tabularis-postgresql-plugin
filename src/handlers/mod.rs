//! Handler modules — each covers a logical domain of the RPC API.

pub mod blob;
pub mod connection;
pub mod copy;
#[cfg(test)]
mod copy_tests;
pub mod crud;
pub mod ddl;
pub mod metadata;
pub mod query;
pub mod read_only;
pub mod routines;

pub mod database_import;
pub mod database_operations;
pub mod sessions;
pub mod users;
