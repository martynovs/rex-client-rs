//! Fail-closed Rex JSON-schema compiler, validator, and conservative drift checker.

mod compiler;

mod schema;

mod semantic;

mod snapshot;

pub use compiler::{Generated, generate};
pub use schema::validate;
pub use snapshot::{Drift, Manifest, Method, Snapshot, compare};
