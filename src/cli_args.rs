//! Shared `clap` argument builders and parsers used across subcommands.
use anyhow::{Result, ensure};
use clap::{Arg, ArgMatches};

use crate::workspace::Workspace;

pub(crate) fn number(name: &'static str, value: &'static str, help: &'static str) -> Arg<'static> {
    Arg::new(name)
        .long(name)
        .value_name("N")
        .default_value(value)
        .help(help)
}

/// `--base REF`: compare with the merge base of a ref and `HEAD`, as for a
/// branch review, instead of with `HEAD` alone.
pub(crate) fn base_arg() -> Arg<'static> {
    Arg::new("base").long("base").value_name("REF").help(
        "Compare with the merge base of REF and HEAD: the branch's commits and the working tree",
    )
}

pub(crate) fn budget() -> Arg<'static> {
    Arg::new("budget")
        .long("budget")
        .value_name("N")
        .help("Context token ceiling (default 2400, conservatively budgeted by UTF-8 byte)")
}

pub(crate) fn read_num(matches: &ArgMatches, name: &str, minimum: usize) -> Result<usize> {
    let value = matches.value_of_t::<usize>(name)?;
    ensure!(
        value >= minimum,
        "--{name} expects a number of at least {minimum}"
    );
    Ok(value)
}

pub(crate) fn context_budget(workspace: &Workspace, matches: &ArgMatches) -> Result<usize> {
    if matches.is_present("budget") {
        read_num(matches, "budget", 128)
    } else {
        Ok(workspace.settings()?.context_budget)
    }
}
