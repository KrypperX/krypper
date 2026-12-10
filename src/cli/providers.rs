//! Offline provider directory command; never reads account state.

use crate::frontend::provider_directory::{self, ProviderConnectionMethod};
use std::ffi::OsString;
use std::io::{self, Write};

pub(super) const USAGE: &str = "usage: krypper providers [--provider ID] [--json]";

pub(super) fn run(args: &[OsString], out: &mut dyn Write, err: &mut dyn Write) -> io::Result<i32> {
    if super::help::contains_help_before_terminator(args) {
        writeln!(out, "{USAGE}")?;
        writeln!(
            out,
            "Browse the shipped provider catalog without reading credentials or connecting."
        )?;
        writeln!(
            out,
            "Listed providers may not have a built-in connection. No account is checked."
        )?;
        return Ok(0);
    }

    let mut args = args.iter();
    let mut filter = None;
    let mut json = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--json") if !json => json = true,
            Some("--provider") if filter.is_none() => {
                filter = args
                    .next()
                    .and_then(|value| value.to_str())
                    .filter(|value| !value.is_empty() && !value.starts_with('-'));
                if filter.is_none() {
                    return super::help::usage_error(
                        err,
                        Some("providers"),
                        "--provider needs an ID",
                    );
                }
            }
            _ => {
                return super::help::usage_error(
                    err,
                    Some("providers"),
                    "unrecognized or duplicate option",
                )
            }
        }
    }

    let mut entries = provider_directory::browse()?;
    if let Some(filter) = filter {
        entries.retain(|entry| entry.matches(filter));
        if entries.is_empty() {
            return super::help::usage_error(
                err,
                Some("providers"),
                "provider is not in the shipped directory",
            );
        }
    }
    if json {
        serde_json::to_writer(&mut *out, &entries)?;
        writeln!(out)?;
    } else {
        writeln!(out, "Provider ID\tConnection\tCatalog models\tName")?;
        for entry in entries {
            let methods = entry
                .connection_methods
                .iter()
                .map(|method| match method {
                    ProviderConnectionMethod::ApiKey => "API key",
                    ProviderConnectionMethod::LocalRuntime => "local runtime",
                })
                .collect::<Vec<_>>()
                .join(", ");
            let connection = if methods.is_empty() {
                "catalog only"
            } else {
                &methods
            };
            writeln!(
                out,
                "{}\t{connection}\t{}\t{}",
                entry.id, entry.catalog_model_count, entry.label
            )?;
        }
        writeln!(
            out,
            "Account configuration and live compatibility not checked."
        )?;
    }
    Ok(0)
}
