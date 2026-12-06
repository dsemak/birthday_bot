//! Birthday Bot: a Telegram bot that reminds group and private chats about
//! birthdays.

/// Includes a test fixture from `testdata/` as `&'static str`.
///
/// Defined before the module declarations so every module sees it.
#[cfg(test)]
macro_rules! testdata {
    ($path:literal) => {
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/", $path))
    };
}

/// Includes a test fixture from `testdata/` as `&'static [u8; N]`.
#[cfg(test)]
macro_rules! testdata_bytes {
    ($path:literal) => {
        include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/", $path))
    };
}

mod app;
mod auth;
mod cli;
mod clock;
mod config;
mod dialog;
mod domain;
mod error;
mod handlers;
mod i18n;
mod logging;
mod ops;
mod rate_limit;
mod schedule;
mod services;
mod storage;
mod telegram;

use std::process::ExitCode;

use clap::Parser;

use crate::cli::Cli;

fn main() -> ExitCode {
    cli::execute(&Cli::parse())
}
