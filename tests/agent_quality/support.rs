// Shared by several test and example targets; each target uses a subset.
#![allow(dead_code)]

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use tempfile::Builder;

#[derive(Debug)]
pub enum SupportError {
    CreateRoot(io::Error),
    RunCommand(io::Error),
    RunGit(io::Error),
    CommandFailed {
        status: ExitStatus,
        stderr: String,
    },
    GitFailed {
        args: String,
        status: ExitStatus,
        stderr: String,
    },
}

impl fmt::Display for SupportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateRoot(error) => write!(formatter, "create fixture root: {error}"),
            Self::RunCommand(error) => write!(formatter, "run command: {error}"),
            Self::RunGit(error) => write!(formatter, "run git: {error}"),
            Self::CommandFailed { stderr, .. } => write!(formatter, "command failed: {stderr}"),
            Self::GitFailed { args, stderr, .. } => {
                write!(formatter, "git {args} failed: {stderr}")
            }
        }
    }
}

impl std::error::Error for SupportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CreateRoot(error) | Self::RunCommand(error) | Self::RunGit(error) => Some(error),
            Self::CommandFailed { .. } | Self::GitFailed { .. } => None,
        }
    }
}

pub struct TempRoot {
    path: PathBuf,
    _directory: tempfile::TempDir,
}

impl TempRoot {
    pub fn new(label: &str) -> Result<Self, SupportError> {
        let directory = Builder::new()
            .prefix(&format!("krypper-aqb-{label}-"))
            .tempdir()
            .map_err(SupportError::CreateRoot)?;
        let path = directory.path().to_path_buf();
        Ok(Self {
            path,
            _directory: directory,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

pub fn run_command(command: &mut Command) -> Result<String, SupportError> {
    let output = command.output().map_err(SupportError::RunCommand)?;
    if !output.status.success() {
        return Err(SupportError::CommandFailed {
            status: output.status,
            stderr: trimmed_text(&output.stderr),
        });
    }
    Ok(trimmed_text(&output.stdout))
}

pub fn git(repo: &Path, args: &[&str]) -> Result<String, SupportError> {
    git_output(repo, args).map(|output| trimmed_text(&output.stdout))
}

pub fn git_bytes(repo: &Path, args: &[&str]) -> Result<Vec<u8>, SupportError> {
    git_output(repo, args).map(|output| output.stdout)
}

fn git_output(repo: &Path, args: &[&str]) -> Result<Output, SupportError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(SupportError::RunGit)?;
    if !output.status.success() {
        return Err(SupportError::GitFailed {
            args: args.join(" "),
            status: output.status,
            stderr: trimmed_text(&output.stderr),
        });
    }
    Ok(output)
}

fn trimmed_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}
