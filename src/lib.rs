// what makes things up must never reach anybody else
#[cfg(all(feature = "debug-screen", not(debug_assertions)))]
compile_error!("the debug screen is only for debug builds");

mod activities;
pub mod command;
pub mod git;
pub mod github;
pub mod jj;
pub mod query;
pub mod repository;
#[cfg(test)]
mod sandbox;
pub mod settings;
pub mod ui;
pub mod undo;
pub mod update;
pub mod vcs;
