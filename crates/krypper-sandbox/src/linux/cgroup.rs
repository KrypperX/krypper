//! Linux cgroup resource controls and supervisor lifecycle.

use super::process::bounded_host;
use super::recovery::mark_cleanup_uncertain;
use crate::host::host_command;
use crate::{
    CgroupMemoryEventEvidence, CgroupMemoryEventSource as MemoryEventSource, RunLimits,
    SandboxControl, SandboxIsolationEvidence, SandboxResource,
};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(super) fn record_cgroup_limit_events(group: &Path, events: &mut Vec<SandboxResource>) {
    if fs::read_to_string(group.join("pids.events"))
        .is_ok_and(|contents| event_count(&contents, "max").is_some_and(|n| n > 0))
    {
        record_event(events, SandboxResource::Processes);
    }
}

fn event_count(contents: &str, field: &str) -> Option<u64> {
    contents.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let key = fields.next()?;
        let value = fields.next()?;
        (key == field && fields.next().is_none())
            .then(|| value.parse::<u64>().ok())
            .flatten()
    })
}

const MAX_MEMORY_EVENTS_BYTES: u64 = 4096;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct MemoryEventCounters {
    max: Option<u64>,
    oom: Option<u64>,
    oom_kill: Option<u64>,
    oom_group_kill: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MemoryEventSnapshot {
    source: MemoryEventSource,
    counters: MemoryEventCounters,
}

impl MemoryEventSnapshot {
    fn unavailable() -> Self {
        Self {
            source: MemoryEventSource::Unavailable,
            counters: MemoryEventCounters::default(),
        }
    }
}

fn parse_memory_event_counters(contents: &str) -> Option<MemoryEventCounters> {
    if contents.len() as u64 > MAX_MEMORY_EVENTS_BYTES {
        return None;
    }

    let mut counters = MemoryEventCounters::default();
    let mut seen = [false; 4];
    for line in contents.lines() {
        let mut fields = line.split_whitespace();
        let Some(name) = fields.next() else {
            continue;
        };
        let index = match name {
            "max" => 0,
            "oom" => 1,
            "oom_kill" => 2,
            "oom_group_kill" => 3,
            _ => continue,
        };
        let value = fields
            .next()
            .filter(|_| fields.next().is_none())
            .and_then(|value| value.parse::<u64>().ok());
        let slot = match index {
            0 => &mut counters.max,
            1 => &mut counters.oom,
            2 => &mut counters.oom_kill,
            _ => &mut counters.oom_group_kill,
        };
        if seen[index] {
            *slot = None;
        } else {
            *slot = value;
            seen[index] = true;
        }
    }
    Some(counters)
}

fn read_memory_event_source(
    group: &Path,
    source: MemoryEventSource,
) -> Option<MemoryEventCounters> {
    let filename = match source {
        MemoryEventSource::Local => "memory.events.local",
        MemoryEventSource::MemoryEvents => "memory.events",
        MemoryEventSource::Unavailable => return None,
    };
    let mut file = File::open(group.join(filename)).ok()?;
    let mut contents = String::new();
    file.by_ref()
        .take(MAX_MEMORY_EVENTS_BYTES + 1)
        .read_to_string(&mut contents)
        .ok()?;
    parse_memory_event_counters(&contents)
}

fn read_memory_event_snapshot(group: &Path) -> MemoryEventSnapshot {
    if let Some(counters) = read_memory_event_source(group, MemoryEventSource::Local) {
        return MemoryEventSnapshot {
            source: MemoryEventSource::Local,
            counters,
        };
    }
    if let Some(counters) = read_memory_event_source(group, MemoryEventSource::MemoryEvents) {
        return MemoryEventSnapshot {
            source: MemoryEventSource::MemoryEvents,
            counters,
        };
    }
    MemoryEventSnapshot::unavailable()
}

fn memory_event_deltas(
    source: MemoryEventSource,
    before: &MemoryEventCounters,
    after: &MemoryEventCounters,
) -> CgroupMemoryEventEvidence {
    let delta = |before: Option<u64>, after: Option<u64>| {
        before.zip(after).and_then(|(a, b)| b.checked_sub(a))
    };
    CgroupMemoryEventEvidence {
        source,
        max_delta: delta(before.max, after.max),
        oom_delta: delta(before.oom, after.oom),
        oom_kill_delta: delta(before.oom_kill, after.oom_kill),
        oom_group_kill_delta: delta(before.oom_group_kill, after.oom_group_kill),
    }
}

fn memory_event_evidence(group: &Path, before: MemoryEventSnapshot) -> CgroupMemoryEventEvidence {
    if before.source == MemoryEventSource::Unavailable {
        return CgroupMemoryEventEvidence::unavailable();
    }
    let Some(after) = read_memory_event_source(group, before.source) else {
        return CgroupMemoryEventEvidence::unavailable();
    };
    memory_event_deltas(before.source, &before.counters, &after)
}

pub(super) fn cpu_usage_usec(group: &Path) -> io::Result<u64> {
    fs::read_to_string(group.join("cpu.stat"))?
        .lines()
        .find_map(|line| {
            line.strip_prefix("usage_usec ")
                .and_then(|value| value.parse::<u64>().ok())
        })
        .ok_or_else(|| io::Error::other("CPU accounting unavailable"))
}

pub(super) struct Supervisor {
    unit: String,
    group: PathBuf,
    cleaned: bool,
    limits: RunLimits,
    memory_event_baseline: MemoryEventSnapshot,
}
impl Supervisor {
    pub(super) fn create(
        id: Uuid,
        limits: RunLimits,
        evidence: &mut SandboxIsolationEvidence,
    ) -> io::Result<Self> {
        let unit = format!("krypper-test-{}.service", id.simple());
        let memory = format!("MemoryMax={}", limits.memory_bytes);
        let tasks = format!("TasksMax={}", limits.processes);
        let runtime_secs = limits.wall_millis.div_ceil(1_000).saturating_add(15);
        let runtime = format!("RuntimeMaxSec={runtime_secs}");
        let keepalive = runtime_secs.to_string();
        // Only a trusted inert keeper starts here. No workspace code runs until verification.
        let mut command = host_command("/usr/bin/systemd-run");
        append_supervisor_args(
            &mut command,
            &unit,
            &memory,
            &tasks,
            &runtime,
            &keepalive,
            evidence,
        );
        let creation = bounded_host(&mut command);
        let mut supervisor = Self {
            unit,
            group: PathBuf::new(),
            cleaned: false,
            limits,
            memory_event_baseline: MemoryEventSnapshot::unavailable(),
        };
        creation?;
        let group = bounded_host(host_command("/usr/bin/systemctl").args([
            "--user",
            "show",
            &supervisor.unit,
            "--property=ControlGroup",
            "--value",
        ]))?;
        supervisor.group = control_group_path(Path::new(group.trim()))?;
        supervisor.verify()?;
        let membership = fs::read_to_string("/proc/thread-self/cgroup")?;
        let relative = membership
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .ok_or_else(|| io::Error::other("cgroup v2 membership unavailable"))?;
        let current = Path::new("/sys/fs/cgroup").join(relative.trim_start_matches('/'));
        let common = supervisor
            .group
            .ancestors()
            .find(|ancestor| current.starts_with(ancestor))
            .ok_or_else(|| io::Error::other("cgroup attachment ancestry unavailable"))?;
        OpenOptions::new()
            .write(true)
            .open(common.join("cgroup.procs"))
            .map_err(|_| {
                io::Error::other(
                    "caller must run inside the writable delegated user-manager cgroup subtree",
                )
            })?;
        Ok(supervisor)
    }
    pub(super) fn verify(&self) -> io::Result<()> {
        let read = |name| fs::read_to_string(self.group.join(name));
        let memory = read("memory.max")?.trim().parse::<u64>().ok();
        let tasks = read("pids.max")?.trim().parse::<u64>().ok();
        let cpu = read("cpu.max")?;
        let fields = cpu
            .split_whitespace()
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>();
        if memory != Some(self.limits.memory_bytes)
            || tasks != Some(self.limits.processes)
            || read("memory.swap.max")?.trim() != "0"
            || !matches!(fields, Ok(ref v) if v.len() == 2 && v[0] > 0 && v[1] > 0 && v[0] <= v[1])
        {
            return Err(io::Error::other(
                "required hard resource controls unavailable",
            ));
        }
        // Both attach and whole-tree kill must be delegated before launch.
        OpenOptions::new()
            .write(true)
            .open(self.group.join("cgroup.procs"))?;
        OpenOptions::new()
            .write(true)
            .open(self.group.join("cgroup.kill"))?;
        Ok(())
    }
    pub(super) fn clean(&mut self) -> bool {
        if self.cleaned {
            return true;
        }
        if !self.group.as_os_str().is_empty() && self.group.exists() {
            // The manager can still terminate the unit when the caller's cgroup mount is
            // read-only. Success still requires independent empty-tree readback below.
            let _ = fs::write(self.group.join("cgroup.kill"), b"1");
        }
        let _ =
            bounded_host(host_command("/usr/bin/systemctl").args(["--user", "stop", &self.unit]));
        let inactive = bounded_host(host_command("/usr/bin/systemctl").args([
            "--user",
            "show",
            &self.unit,
            "--property=ActiveState",
            "--value",
        ]))
        .is_ok_and(|s| matches!(s.trim(), "inactive" | "failed"));
        let start = Instant::now();
        while self.group.exists() && start.elapsed() < Duration::from_secs(3) {
            if fs::read_to_string(self.group.join("cgroup.events"))
                .is_ok_and(|s| s.lines().any(|l| l == "populated 0"))
            {
                self.cleaned = inactive;
                return self.cleaned;
            }
            thread::sleep(Duration::from_millis(10));
        }
        // A removed cgroup cannot contain live processes. Also require manager acknowledgement.
        self.cleaned = inactive && !self.group.exists();
        self.cleaned
    }

    pub(super) fn unit(&self) -> &str {
        &self.unit
    }

    pub(super) fn group(&self) -> &Path {
        &self.group
    }

    pub(super) fn capture_memory_event_baseline(&mut self) {
        self.memory_event_baseline = read_memory_event_snapshot(&self.group);
    }

    pub(super) fn memory_event_evidence(&self) -> CgroupMemoryEventEvidence {
        memory_event_evidence(&self.group, self.memory_event_baseline)
    }

    #[cfg(test)]
    pub(super) fn test_fixture(group: PathBuf, limits: RunLimits) -> Self {
        let baseline = read_memory_event_snapshot(&group);
        let counters = baseline.counters;
        let memory_event_baseline = MemoryEventSnapshot {
            source: baseline.source,
            counters: MemoryEventCounters {
                max: counters.max.map(|_| 0),
                oom: counters.oom.map(|_| 0),
                oom_kill: counters.oom_kill.map(|_| 0),
                oom_group_kill: counters.oom_group_kill.map(|_| 0),
            },
        };
        Self {
            unit: "unused".into(),
            group,
            cleaned: true,
            limits,
            memory_event_baseline,
        }
    }
}

fn append_supervisor_args(
    command: &mut std::process::Command,
    unit: &str,
    memory: &str,
    tasks: &str,
    runtime: &str,
    keepalive: &str,
    evidence: &mut SandboxIsolationEvidence,
) {
    command.args([
        "--user",
        "--quiet",
        "--collect",
        "--unit",
        unit,
        "-p",
        "Delegate=yes",
    ]);
    command.args(["-p", memory]);
    evidence.request(SandboxControl::MemoryLimit);
    command.args(["-p", "MemorySwapMax=0"]);
    evidence.request(SandboxControl::SwapLimit);
    command.args(["-p", tasks]);
    evidence.request(SandboxControl::ProcessLimit);
    command.args(["-p", "CPUQuota=100%"]);
    evidence.request(SandboxControl::CpuLimit);
    command.args([
        "-p",
        runtime,
        "-p",
        "KillMode=control-group",
        "-p",
        "TimeoutStopSec=1",
        "-p",
        "SendSIGKILL=yes",
        "--",
        "/usr/bin/sleep",
        keepalive,
    ]);
    evidence.request(SandboxControl::WallClockLimit);
    evidence.request(SandboxControl::CgroupCleanup);
}

fn control_group_path(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(io::Error::other("invalid cgroup identity"));
    }
    let relative = path
        .strip_prefix("/")
        .map_err(|_| io::Error::other("invalid cgroup identity"))?;
    Ok(Path::new("/sys/fs/cgroup").join(relative))
}

pub(super) fn record_event(events: &mut Vec<SandboxResource>, resource: SandboxResource) {
    if events.contains(&resource) {
        return;
    }
    events.push(resource);
    events.sort_by_key(|resource| match resource {
        SandboxResource::Processes => 0,
        SandboxResource::Memory => 1,
        SandboxResource::Cpu => 2,
        SandboxResource::FileSize => 3,
    });
}

#[cfg(test)]
mod path_invariant_tests {
    use super::control_group_path;
    use std::path::Path;

    #[test]
    fn control_group_paths_must_be_absolute_and_contained() {
        assert_eq!(
            control_group_path(Path::new("/user.slice/krypper-test.service"))
                .expect("validated absolute cgroup path"),
            Path::new("/sys/fs/cgroup/user.slice/krypper-test.service")
        );
        assert!(control_group_path(Path::new("user.slice/krypper-test.service")).is_err());
        assert!(control_group_path(Path::new("/user.slice/../other.service")).is_err());
    }
}

#[cfg(test)]
mod readback_tests {
    use super::{append_supervisor_args, MemoryEventSnapshot, Supervisor};
    use crate::{
        RunLimits, SandboxBackend, SandboxControl, SandboxEvidenceStatus, SandboxIsolationEvidence,
    };
    use std::mem::ManuallyDrop;
    use std::process::Command;
    use uuid::Uuid;

    #[test]
    fn cgroup_configuration_arguments_have_matching_requested_evidence() {
        let mut command = Command::new("systemd-run");
        let mut evidence = SandboxIsolationEvidence::new(Some(SandboxBackend::Bubblewrap));
        append_supervisor_args(
            &mut command,
            "krypper-test.fixture.service",
            "MemoryMax=1024",
            "TasksMax=4",
            "RuntimeMaxSec=30",
            "30",
            &mut evidence,
        );
        let args = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        for (control, argument) in [
            (SandboxControl::MemoryLimit, "MemoryMax=1024"),
            (SandboxControl::SwapLimit, "MemorySwapMax=0"),
            (SandboxControl::ProcessLimit, "TasksMax=4"),
            (SandboxControl::CpuLimit, "CPUQuota=100%"),
            (SandboxControl::WallClockLimit, "RuntimeMaxSec=30"),
            (SandboxControl::CgroupCleanup, "KillMode=control-group"),
        ] {
            assert!(args.iter().any(|value| value == argument));
            assert!(evidence.controls().iter().any(|record| {
                record.control == control && record.status == SandboxEvidenceStatus::Requested
            }));
        }
        assert!(!evidence
            .controls()
            .iter()
            .any(|record| record.status == SandboxEvidenceStatus::Observed));
    }

    #[test]
    fn cgroup_readback_rejects_missing_and_unlimited_controls() {
        let path = std::env::temp_dir().join(format!("krypper-sandbox-cgroup-{}", Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        let limits = RunLimits::offline_cargo_test();
        let supervisor = ManuallyDrop::new(Supervisor {
            unit: "unused".into(),
            group: path.clone(),
            cleaned: true,
            limits,
            memory_event_baseline: MemoryEventSnapshot::unavailable(),
        });
        assert!(supervisor.verify().is_err());
        for (name, value) in [
            ("memory.max", limits.memory_bytes.to_string()),
            ("memory.swap.max", "0".into()),
            ("pids.max", limits.processes.to_string()),
            ("cpu.max", "100000 100000".into()),
            ("cgroup.procs", "".into()),
            ("cgroup.kill", "".into()),
        ] {
            std::fs::write(path.join(name), value).unwrap();
        }
        assert!(supervisor.verify().is_ok());
        for name in ["memory.max", "pids.max", "cpu.max"] {
            let original = std::fs::read(path.join(name)).unwrap();
            std::fs::write(path.join(name), "max").unwrap();
            assert!(supervisor.verify().is_err(), "{name} must fail closed");
            std::fs::write(path.join(name), original).unwrap();
        }
        std::fs::remove_dir_all(path).unwrap();
    }
}

#[cfg(test)]
mod resource_event_tests {
    use super::{
        event_count, memory_event_deltas, memory_event_evidence, parse_memory_event_counters,
        read_memory_event_snapshot, record_cgroup_limit_events, MemoryEventCounters,
        MemoryEventSource,
    };
    use crate::{CgroupMemoryEventEvidence, SandboxResource};
    use std::fs;
    use uuid::Uuid;

    fn fixture() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("krypper-cgroup-events-{}", Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn event_count_reads_named_fields_without_relying_on_line_order() {
        assert_eq!(event_count("max 2\nlow 0\noom 3\n", "oom"), Some(3));
        assert_eq!(event_count("oom_kill 1\n", "oom"), None);
    }

    #[test]
    fn memory_event_evidence_reports_per_run_deltas_from_the_selected_source() {
        let before =
            parse_memory_event_counters("low 0\nmax 4\noom 1\noom_kill 0\noom_group_kill 0\n")
                .unwrap();
        let after =
            parse_memory_event_counters("max 7\noom 2\noom_kill 1\noom_group_kill 0\nlow 0\n")
                .unwrap();

        assert_eq!(
            memory_event_deltas(MemoryEventSource::Local, &before, &after),
            CgroupMemoryEventEvidence {
                source: MemoryEventSource::Local,
                max_delta: Some(3),
                oom_delta: Some(1),
                oom_kill_delta: Some(1),
                oom_group_kill_delta: Some(0),
            }
        );
    }

    #[test]
    fn unchanged_memory_event_file_counters_do_not_become_run_events() {
        let counters = parse_memory_event_counters("max 0\noom 0\noom_kill 9\n").unwrap();

        assert_eq!(
            memory_event_deltas(MemoryEventSource::MemoryEvents, &counters, &counters),
            CgroupMemoryEventEvidence {
                source: MemoryEventSource::MemoryEvents,
                max_delta: Some(0),
                oom_delta: Some(0),
                oom_kill_delta: Some(0),
                oom_group_kill_delta: None,
            }
        );
    }

    #[test]
    fn memory_event_deltas_never_mix_local_and_memory_event_file_sources() {
        let before = parse_memory_event_counters("max 1\noom 0\n").unwrap();
        let after = parse_memory_event_counters("max 3\noom 1\n").unwrap();

        assert_eq!(
            memory_event_deltas(MemoryEventSource::Local, &before, &after),
            CgroupMemoryEventEvidence {
                source: MemoryEventSource::Local,
                max_delta: Some(2),
                oom_delta: Some(1),
                oom_kill_delta: None,
                oom_group_kill_delta: None,
            }
        );
        assert_eq!(
            memory_event_deltas(MemoryEventSource::MemoryEvents, &before, &after).source,
            MemoryEventSource::MemoryEvents
        );
    }

    #[test]
    fn memory_event_evidence_keeps_partial_and_reset_counters_unknown() {
        let before = parse_memory_event_counters("max 5\noom 1\noom_kill 0\n").unwrap();
        let after = parse_memory_event_counters("max 2\noom 1\noom_kill invalid\n").unwrap();

        assert_eq!(
            memory_event_deltas(MemoryEventSource::Local, &before, &after),
            CgroupMemoryEventEvidence {
                source: MemoryEventSource::Local,
                max_delta: None,
                oom_delta: Some(0),
                oom_kill_delta: None,
                oom_group_kill_delta: None,
            }
        );
    }

    #[test]
    fn memory_events_fallback_is_selected_only_when_local_is_unavailable() {
        let group = fixture();
        fs::write(group.join("memory.events"), "max 3\noom 1\n").unwrap();
        let snapshot = read_memory_event_snapshot(&group);

        assert_eq!(snapshot.source, MemoryEventSource::MemoryEvents);
        assert_eq!(snapshot.counters.max, Some(3));
        fs::remove_dir_all(group).unwrap();
    }

    #[test]
    fn local_memory_event_counters_are_preferred_over_memory_events_file() {
        let group = fixture();
        fs::write(group.join("memory.events.local"), "max 0\noom 0\n").unwrap();
        fs::write(group.join("memory.events"), "max 12\noom 4\n").unwrap();
        let snapshot = read_memory_event_snapshot(&group);

        assert_eq!(snapshot.source, MemoryEventSource::Local);
        assert_eq!(snapshot.counters.max, Some(0));
        assert_eq!(snapshot.counters.oom, Some(0));
        fs::remove_dir_all(group).unwrap();
    }

    #[test]
    fn disappearing_selected_source_does_not_fall_back_or_mix_counters() {
        let group = fixture();
        fs::write(group.join("memory.events.local"), "max 2\noom 0\n").unwrap();
        fs::write(group.join("memory.events"), "max 20\noom 8\n").unwrap();
        let baseline = read_memory_event_snapshot(&group);
        assert_eq!(baseline.source, MemoryEventSource::Local);

        fs::remove_file(group.join("memory.events.local")).unwrap();
        fs::write(group.join("memory.events"), "max 30\noom 10\n").unwrap();

        assert_eq!(
            memory_event_evidence(&group, baseline),
            CgroupMemoryEventEvidence::unavailable(),
            "the end sample must use the source selected by the baseline"
        );
        fs::remove_dir_all(group).unwrap();
    }

    #[test]
    fn counters_that_decrease_or_are_missing_remain_unknown() {
        assert_eq!(
            memory_event_deltas(
                MemoryEventSource::Local,
                &MemoryEventCounters {
                    max: Some(5),
                    oom: Some(1),
                    oom_kill: Some(0),
                    oom_group_kill: None,
                },
                &MemoryEventCounters {
                    max: Some(2),
                    oom: Some(1),
                    oom_kill: Some(1),
                    oom_group_kill: Some(0),
                },
            ),
            CgroupMemoryEventEvidence {
                source: MemoryEventSource::Local,
                max_delta: None,
                oom_delta: Some(0),
                oom_kill_delta: Some(1),
                oom_group_kill_delta: None,
            }
        );
    }

    #[test]
    fn process_limit_events_keep_their_existing_meaning() {
        let group = fixture();
        fs::write(group.join("memory.events.local"), "max 0\noom 0\n").unwrap();
        fs::write(group.join("pids.events"), "max 1\n").unwrap();

        let mut events = Vec::new();
        record_cgroup_limit_events(&group, &mut events);

        assert_eq!(events, [SandboxResource::Processes]);
        fs::remove_dir_all(group).unwrap();
    }

    #[test]
    fn oversized_event_files_are_rejected_as_unavailable() {
        let oversized = "x".repeat(4097);
        assert!(parse_memory_event_counters(&oversized).is_none());
    }

    #[test]
    fn duplicate_memory_event_fields_are_unknown() {
        let parsed = parse_memory_event_counters("max 2\nmax 3\noom 0\n").unwrap();
        assert_eq!(parsed.max, None);
        assert_eq!(parsed.oom, Some(0));
    }

    #[test]
    fn absent_memory_event_counters_are_explicitly_unavailable() {
        let group = fixture();
        let snapshot = read_memory_event_snapshot(&group);
        assert_eq!(snapshot.source, MemoryEventSource::Unavailable);
        assert_eq!(
            memory_event_evidence(&group, snapshot),
            CgroupMemoryEventEvidence::unavailable()
        );
        fs::remove_dir_all(group).unwrap();
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        if !self.clean() {
            mark_cleanup_uncertain();
        }
    }
}
