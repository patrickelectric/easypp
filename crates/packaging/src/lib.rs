//! CMake export and native installation share the same package metadata.

#[cfg(target_os = "linux")]
mod bundle;
mod export;
pub mod install;
mod package;

#[cfg(target_os = "linux")]
pub use bundle::{Format as PackageFormat, run as package};
pub use export::write as export_cmake;
