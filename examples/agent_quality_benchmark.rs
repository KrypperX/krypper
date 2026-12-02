#[path = "../tests/agent_quality/mod.rs"]
mod agent_quality;

use agent_quality::harness::{
    self, fixture_request, merge_runs, ArmKind, ArmResult, HarnessProvenance, MeasurementScope,
    Spec, EXIT_GATE, EXIT_OK, EXIT_USAGE,
};
use agent_quality::support::{git, git_bytes, run_command, SupportError, TempRoot};
use ring::digest;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::{fmt, fs, io};
use uuid::Uuid;

const FIXTURE_FILES: &[&str] = &[
    "examples/agent_quality_fixture.rs",
    "tests/agent_quality/fixture.rs",
    "tests/agent_quality/harness.rs",
    "tests/agent_quality/mod.rs",
    "tests/agent_quality/support.rs",
];

#[derive(Debug)]
enum BenchmarkError {
    InvalidSha,
    UnresolvedSha,
    NoRuns,
    Usage,
    BundleMismatch,
    CreateFixtureDirectory(io::Error),
    WriteFixture(io::Error),
    ReadResults(io::Error),
    WriteRequest(io::Error),
    WriteReport(io::Error),
    ParseResults(serde_json::Error),
    EncodeRequest(serde_json::Error),
    Support(SupportError),
    Harness(harness::HarnessError),
}

impl fmt::Display for BenchmarkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSha => {
                formatter.write_str("spec SHAs must be full 40-character commit hashes")
            }
            Self::UnresolvedSha => formatter.write_str("git did not resolve a commit SHA"),
            Self::NoRuns => formatter.write_str("no fixture runs recorded"),
            Self::Usage => {
                formatter.write_str("usage: agent_quality_benchmark --spec <path> --out <path>")
            }
            Self::BundleMismatch => {
                formatter.write_str("pinned fixture bundle differed between arms")
            }
            Self::CreateFixtureDirectory(error) => {
                write!(formatter, "create pinned fixture directory: {error}")
            }
            Self::WriteFixture(error) => write!(formatter, "write pinned fixture file: {error}"),
            Self::ReadResults(error) => write!(formatter, "read fixture results: {error}"),
            Self::WriteRequest(error) => write!(formatter, "write fixture request: {error}"),
            Self::WriteReport(error) => write!(formatter, "write report: {error}"),
            Self::ParseResults(error) => write!(formatter, "parse fixture results: {error}"),
            Self::EncodeRequest(error) => write!(formatter, "encode fixture request: {error}"),
            Self::Support(error) => error.fmt(formatter),
            Self::Harness(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for BenchmarkError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CreateFixtureDirectory(error)
            | Self::WriteFixture(error)
            | Self::ReadResults(error)
            | Self::WriteRequest(error)
            | Self::WriteReport(error) => Some(error),
            Self::ParseResults(error) | Self::EncodeRequest(error) => Some(error),
            Self::Support(error) => Some(error),
            Self::Harness(error) => Some(error),
            Self::InvalidSha
            | Self::UnresolvedSha
            | Self::NoRuns
            | Self::Usage
            | Self::BundleMismatch => None,
        }
    }
}

impl From<SupportError> for BenchmarkError {
    fn from(error: SupportError) -> Self {
        Self::Support(error)
    }
}

struct Worktree {
    repo: PathBuf,
    path: PathBuf,
}

impl Drop for Worktree {
    fn drop(&mut self) {
        let path = self.path.to_string_lossy();
        let _ = git(
            &self.repo,
            &["worktree", "remove", "--force", path.as_ref()],
        );
    }
}

fn canonical_sha(repo: &Path, sha: &str) -> Result<String, BenchmarkError> {
    if !harness::is_full_sha(sha) {
        return Err(BenchmarkError::InvalidSha);
    }
    let revision = format!("{sha}^{{commit}}");
    let resolved = git(repo, &["rev-parse", "--verify", &revision])?;
    if !harness::is_full_sha(&resolved) {
        return Err(BenchmarkError::UnresolvedSha);
    }
    Ok(resolved)
}

fn tool_version() -> Result<String, BenchmarkError> {
    let rustc = run_command(Command::new("rustc").arg("--version"))?;
    let cargo = run_command(Command::new("cargo").arg("--version"))?;
    Ok(format!("{rustc} | {cargo}"))
}

fn write_pinned_fixture_bundle(
    repo: &Path,
    fixture_revision: &str,
    worktree: &Path,
) -> Result<String, BenchmarkError> {
    let revision = canonical_sha(repo, fixture_revision)?;
    let mut context = digest::Context::new(&digest::SHA256);
    for path in FIXTURE_FILES {
        let object = format!("{revision}:{path}");
        let bytes = git_bytes(repo, &["show", &object])?;
        context.update(path.as_bytes());
        context.update(&[0]);
        context.update(&bytes);
        let target = worktree.join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(BenchmarkError::CreateFixtureDirectory)?;
        }
        fs::write(&target, &bytes).map_err(BenchmarkError::WriteFixture)?;
    }
    Ok(context
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn parse_fixture_results(path: &Path) -> Result<Vec<harness::FixtureResult>, BenchmarkError> {
    let bytes = fs::read(path).map_err(BenchmarkError::ReadResults)?;
    serde_json::from_slice(&bytes).map_err(BenchmarkError::ParseResults)
}

fn execute_arm(
    repo: &Path,
    root: &Path,
    spec: &Spec,
    arm: ArmKind,
    tool_version: &str,
) -> Result<(ArmResult, String), BenchmarkError> {
    let arm_spec = match arm {
        ArmKind::Baseline => &spec.baseline,
        ArmKind::Candidate => &spec.candidate,
    };
    let sha = canonical_sha(repo, &arm_spec.sha)?;
    let worktree_path = root.join(format!("{arm:?}-{}", Uuid::new_v4()));
    let worktree_arg = worktree_path.to_string_lossy();
    git(
        repo,
        &["worktree", "add", "--detach", worktree_arg.as_ref(), &sha],
    )?;
    let worktree = Worktree {
        repo: repo.to_path_buf(),
        path: worktree_path,
    };
    let fixture_digest = write_pinned_fixture_bundle(repo, &spec.fixture_revision, &worktree.path)?;

    let mut arm_result = None;
    for run in 0..spec.repeat_runs {
        let request = fixture_request(
            arm,
            arm_spec,
            tool_version,
            &spec.fixture_revision,
            run,
            &spec.fixtures,
        );
        let request_path = root.join(format!("{arm:?}-{run}-request.json"));
        let output_path = root.join(format!("{arm:?}-{run}-fixtures.json"));
        let request_bytes =
            serde_json::to_vec_pretty(&request).map_err(BenchmarkError::EncodeRequest)?;
        fs::write(&request_path, request_bytes).map_err(BenchmarkError::WriteRequest)?;

        let config_arg = request_path.to_string_lossy();
        let output_arg = output_path.to_string_lossy();
        run_command(
            Command::new("cargo")
                .args([
                    "run",
                    "--quiet",
                    "--offline",
                    "--locked",
                    "--example",
                    "agent_quality_fixture",
                    "--",
                    "--config",
                    config_arg.as_ref(),
                    "--out",
                    output_arg.as_ref(),
                ])
                .current_dir(&worktree.path)
                .env("CARGO_NET_OFFLINE", "true")
                .env("CARGO_TERM_COLOR", "never"),
        )?;

        let fixtures = parse_fixture_results(&output_path)?;
        let run_result = harness::arm_result(&request, fixtures);
        match &mut arm_result {
            Some(existing) => merge_runs(existing, run_result).map_err(BenchmarkError::Harness)?,
            None => arm_result = Some(run_result),
        }
    }

    Ok((arm_result.ok_or(BenchmarkError::NoRuns)?, fixture_digest))
}

fn main() -> ExitCode {
    let result = (|| -> Result<i32, BenchmarkError> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.len() != 4 {
            return Err(BenchmarkError::Usage);
        }
        let spec_path =
            PathBuf::from(harness::option_value(&args, "--spec").map_err(BenchmarkError::Harness)?);
        let out_path =
            PathBuf::from(harness::option_value(&args, "--out").map_err(BenchmarkError::Harness)?);
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let spec = Spec::load(&spec_path).map_err(BenchmarkError::Harness)?;
        let tool_version = tool_version()?;
        let root = TempRoot::new("benchmark")?;
        let (baseline, baseline_digest) =
            execute_arm(&repo, root.path(), &spec, ArmKind::Baseline, &tool_version)?;
        let (candidate, candidate_digest) =
            execute_arm(&repo, root.path(), &spec, ArmKind::Candidate, &tool_version)?;
        if baseline_digest != candidate_digest {
            return Err(BenchmarkError::BundleMismatch);
        }
        let provenance = HarnessProvenance {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            sha: git(&repo, &["rev-parse", "HEAD"])?,
            tool_version,
            fixture_revision: spec.fixture_revision.clone(),
            fixture_digest: baseline_digest,
            scope: MeasurementScope::ScriptedFixtures,
            repeat_runs: spec.repeat_runs,
            offline: true,
            provider_calls: 0,
        };
        let (report, exit_code) = harness::build_report(&spec, provenance, baseline, candidate)
            .map_err(BenchmarkError::Harness)?;
        let bytes = harness::encode_report(&report).map_err(BenchmarkError::Harness)?;
        fs::write(&out_path, bytes).map_err(BenchmarkError::WriteReport)?;
        println!("{}", out_path.display());
        Ok(exit_code)
    })();

    match result {
        Ok(EXIT_OK) => ExitCode::SUCCESS,
        Ok(EXIT_GATE) => ExitCode::from(EXIT_GATE as u8),
        Ok(_) => ExitCode::from(EXIT_USAGE as u8),
        Err(error) => {
            eprintln!("agent_quality_benchmark: {error}");
            ExitCode::from(EXIT_USAGE as u8)
        }
    }
}
