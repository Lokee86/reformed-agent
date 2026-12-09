//! Reformed's native Reliquary host. Core owns storage, processing and recall policy.

pub(crate) mod capture;
mod commands;
mod direct;
mod history;
mod profile;
pub(crate) mod turn;

pub use commands::{archive, archive_tree, control, identity, status};
pub(crate) use profile::selected_at;
pub use profile::{enabled_at, enroll, Caller};

#[cfg(test)]
mod tests;
