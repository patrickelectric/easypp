//! End-to-end tests: each one creates a project in a temporary folder and
//! drives the real `easypp` binary. They need clang (with its sanitizer
//! runtimes); `export_cmake_builds` also needs cmake and ninja.
//!
//! `cargo test` also builds and tests every example.
//! See the CI workflow for the additional dependencies.

#![cfg(all(target_os = "linux", not(miri)))] // Native hosts have their own smoke suite.

mod beginner;
mod build_selection;
mod conan;
mod cuda;
mod dependency_managers;
mod desktop;
mod doctor;
mod documentation;
mod easybuild;
mod editor_tools;
mod examples;
mod experiments;
mod generators;
mod grammar;
mod hpc;
mod incremental;
mod install;
mod libraries;
mod modules;
mod package;
mod platforms;
mod reframe;
mod reports;
mod schema;
mod slurm;
mod soap;
mod support;
mod test_runner;
mod writers;
mod zig;
