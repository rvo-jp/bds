mod admin;
mod archive;
pub mod bundle;
pub mod config;
pub mod discord;
mod installation;
pub mod operations;
pub mod releases;
pub mod setup;
mod snapshots;
pub mod startup;
pub mod supervisor;
pub mod util;

mod identity;

mod model;
mod state;

mod signals;

mod systemd;

mod cli;
pub use cli::run;

#[cfg(test)]
mod tests;

mod network;
