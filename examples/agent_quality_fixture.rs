#[path = "../tests/agent_quality/mod.rs"]
mod agent_quality;

use agent_quality::fixture;
use agent_quality::harness::{self, FixtureRequest};
use std::process::ExitCode;
use std::{fmt, fs, io};

#[derive(Debug)]
enum FixtureCommandError {
    Usage,
    Option(harness::HarnessError),
    ReadRequest(io::Error),
    ParseRequest(serde_json::Error),
    Run(fixture::FixtureError),
    EncodeResults(serde_json::Error),
    WriteResults(io::Error),
}

impl fmt::Display for FixtureCommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage => {
                formatter.write_str("usage: agent_quality_fixture --config <path> --out <path>")
            }
            Self::Option(error) => error.fmt(formatter),
            Self::ReadRequest(error) => write!(formatter, "read request: {error}"),
            Self::ParseRequest(error) => write!(formatter, "parse request: {error}"),
            Self::Run(error) => error.fmt(formatter),
            Self::EncodeResults(error) => write!(formatter, "encode fixture results: {error}"),
            Self::WriteResults(error) => write!(formatter, "write fixture results: {error}"),
        }
    }
}

impl std::error::Error for FixtureCommandError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Usage => None,
            Self::Run(error) => Some(error),
            Self::Option(error) => Some(error),
            Self::ReadRequest(error) | Self::WriteResults(error) => Some(error),
            Self::ParseRequest(error) | Self::EncodeResults(error) => Some(error),
        }
    }
}

fn run(args: &[String]) -> Result<(), FixtureCommandError> {
    if args.len() != 4 {
        return Err(FixtureCommandError::Usage);
    }
    let config_path =
        harness::option_value(args, "--config").map_err(FixtureCommandError::Option)?;
    let out_path = harness::option_value(args, "--out").map_err(FixtureCommandError::Option)?;
    let bytes = fs::read(&config_path).map_err(FixtureCommandError::ReadRequest)?;
    let request: FixtureRequest =
        serde_json::from_slice(&bytes).map_err(FixtureCommandError::ParseRequest)?;
    let results = fixture::run(&request).map_err(FixtureCommandError::Run)?;
    let mut output =
        serde_json::to_vec_pretty(&results).map_err(FixtureCommandError::EncodeResults)?;
    output.push(b'\n');
    fs::write(&out_path, output).map_err(FixtureCommandError::WriteResults)?;
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("agent_quality_fixture: {error}");
            ExitCode::FAILURE
        }
    }
}
