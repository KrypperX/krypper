# Workspace promotion research (#546)

## Scope and evidence

This is a source-level design recommendation against Product commit
`8765097e0ce0a6942c3ace615ef086ad8cd329b8`. No sandbox, OverlayFS, or promotion
host fixture was run for this note. Product source and documentation define the
current contracts; upstream documentation describes candidate kernel and
Bubblewrap behavior. Neither establishes that promotion or OverlayFS works on a
particular supported host.

## Recommendation

Keep the disposable bounded-copy workspace as the execution staging area. Add
promotion as a separate, bounded trusted export and apply operation: a trusted
runner reports a validated change set, and `TaskSession` authorizes and applies
it through `Tools/workspace-safety`. The runner must never receive a writable
descriptor or mount of the authorized host workspace. The current bounded
profile is explicitly draft-only and discards its copy on exit; there is no
promotion implementation today. [Current profile contract](offline-cargo-profile.md#draft-disposable-bounded-workspace-profile),
[runner setup](../src/bin/rejentt-sandbox-runner.rs#L74-L105),
[Tools registry effects](../src/tools/registry.rs#L500-L540)

The existing copy path best preserves the Product boundary: the workspace
source is pinned and read-only, and writes go to a fresh size-limited tmpfs.
Under the recommended promotion design, only trusted Tools after TaskSession
authorization would change the host workspace.
OverlayFS is a possible later staging backend, but needs extra host contracts
and an export design. A writable host bind would let payload code mutate the
workspace without going through Tools and should be rejected. [Product mount
construction](../crates/rejentt-sandbox/src/sandbox.rs#L233-L260),
[Bubblewrap bind semantics](https://github.com/containers/bubblewrap/blob/v0.11.0/bwrap.xml)

## Current Product behavior and limits

The bounded profile pins the captured workspace as a read-only FD bind at
`/run/rejentt-workspace-source` and mounts a separate 256 MiB tmpfs at
`/workspace`. The trusted runner copies into that tmpfs before acknowledging
setup or starting the payload. Its copy limits are 32 MiB per file, 128 MiB
total copied data, 8,192 entries, and depth 32. It verifies source identities
and metadata during the copy, rejects mount crossings and special files,
preserves symlink entries, and keeps only regular-file data plus executable
bits; directory modes become `0700`. The code explicitly says this checked copy
is neither a filesystem transaction nor an atomic source snapshot. When the
sandbox exits, its workspace changes are discarded. [Mount sizes and paths](../crates/rejentt-sandbox/src/runner_contract.rs#L13-L24),
[bounded copy contract and limits](../crates/rejentt-sandbox/src/bounded_workspace.rs#L12-L49),
[copy and metadata policy](../crates/rejentt-sandbox/src/bounded_workspace.rs#L221-L313),
[source link-count check and per-path copy](../crates/rejentt-sandbox/src/bounded_workspace.rs#L80-L101),
[draft profile behavior](offline-cargo-profile.md#draft-disposable-bounded-workspace-profile)

Regular files are created anew per path in the tmpfs, so source hard-link
identity is not preserved. The source's link count is part of the snapshot
stamp, but this is a consistency check, not hard-link reconstruction. A v1
promoter should reject changed source paths with multiple links and reject
payload-created hard-link relationships, or define and disclose explicit
normalization to independent files. [Snapshot stamp](../crates/rejentt-sandbox/src/bounded_workspace.rs#L80-L101),
[exclusive per-path file creation](../crates/rejentt-sandbox/src/bounded_workspace.rs#L285-L313)

Workspace mutation is already owned by TaskSession and Tools. The registry
classifies `create_directory`, `create_file`, `replace_text`, and `apply_patch`
as workspace mutations requiring existing task authorization. The current
workspace-safety APIs are path-relative, reject symlink traversal for mutation,
protect `.git` and `.rejentt`, and limit text files to 1 MiB. They do not expose
delete, rename, symlink creation, binary replacement, or arbitrary mode changes
as TaskSession workspace operations. [Registry](../src/tools/registry.rs#L508-L535),
[path protection](../src/tools/workspace_safety/paths.rs#L114-L129),
[file size limit](../src/tools/workspace_safety/types.rs#L8-L13),
[TaskSession mutation methods](../src/core/lifecycle/session/workspace.rs#L225-L400)

The bounded copy's sanitized staging metadata must not become host metadata.
Promotion should pass file contents and normalized relative paths through
workspace-safety, which chooses its existing create and replace behavior. Any
change requiring unsupported semantics—such as a binary file, deletion,
symlink, executable bit on a newly created file, or special file—must be
rejected or reported unsupported, never silently omitted.

## Candidate approaches

| Approach | How it stages writes | Main constraints | Assessment |
| --- | --- | --- | --- |
| OverlayFS / Bubblewrap overlay | Reads merge from a lower tree; writes and deletions land in an upper tree. OverlayFS copies lower objects up on write and represents lower-file removals with whiteouts or opaque directories. [Kernel OverlayFS docs](https://docs.kernel.org/filesystems/overlayfs.html) | Bubblewrap added `--overlay`, `--tmp-overlay`, `--ro-overlay`, and `--overlay-src` in 0.11.0; Product's fixed contract is Bubblewrap 0.10.0 or a compatible build for its existing options. Overlay options are unavailable in setuid Bubblewrap. An exportable upper requires explicit `--overlay`, not `--tmp-overlay`: the latter stores writes in a hidden backing location inaccessible to the host and child, while the child still sees its writes through the merged mount. Those hidden writes cannot be exported afterward. The work directory must be empty and on the upper's filesystem; the upper filesystem needs OverlayFS-compatible xattrs and `d_type`. Bwrap's overlay options take host paths, while Product currently pins the lower with an FD bind. [Bubblewrap 0.11.0 release](https://github.com/containers/bubblewrap/releases/tag/v0.11.0), [Bubblewrap 0.11.0 overlay options](https://github.com/containers/bubblewrap/blob/v0.11.0/bwrap.xml), [Product host contract](offline-cargo-profile.md#required-host-capabilities), [Product pinned bind](../crates/rejentt-sandbox/src/sandbox.rs#L233-L251) | Potentially reduces eager copying, but requires a new Bubblewrap and kernel capability contract, pinned-lower handling, a bounded upper exporter that understands OverlayFS metadata, and new host evidence. Keep as a later alternative only if copy cost justifies it. |
| Existing bounded copy plus trusted diff export | Copies the pinned, read-only lower into an empty tmpfs; the payload writes only to the copy. A trusted component compares the final copy against a baseline manifest and submits bounded changes to TaskSession/Tools. | No diff export or promotion exists now. The exporter needs its own limits and must treat the payload's files and paths as untrusted. TaskSession mutation APIs support a narrower set of changes than the sandbox can create. The revision fence serializes managed writes against process runs that hold a shared lease; it does not observe direct host writes, and current file/list/search reads do not acquire a shared lease. [Copy contract](../crates/rejentt-sandbox/src/bounded_workspace.rs#L20-L49), [revision fence](../src/core/task.rs#L738-L740), [TaskSession writes](../src/core/lifecycle/session/workspace.rs#L225-L400), [unleased TaskSession reads](../src/core/lifecycle/session/workspace.rs#L135-L212) | Recommended. It reuses the already pinned source, tmpfs quota, and trusted Tools effect boundary. Add a snapshot-time baseline manifest and a bounded post-run exporter; do not treat a payload-generated patch as trusted or authorized. |
| Writable host bind | Binds the authorized workspace directly into the sandbox read-write; payload writes immediately affect host files. Bubblewrap's `--bind` mounts a host path into the sandbox. [Bubblewrap bind option](https://github.com/containers/bubblewrap/blob/v0.11.0/bwrap.xml) | No staging or diff gate. Payload filesystem syscalls bypass TaskSession/Tools path rules, protected metadata checks, quotas, revision tracking, and per-operation outcomes. There is no bounded multi-file recovery boundary. | Reject. It violates the required effect authority and turns sandbox execution into direct workspace write access. |

### OverlayFS and namespace details

The Product launch contract requires the Bubblewrap-created user, mount,
PID/network/IPC/UTS/cgroup namespaces but also passes
`--disable-userns --assert-userns-disabled`; nested user namespace creation by
payload code is not available. That is distinct from Bubblewrap creating the
initial user namespace needed for rootless setup. Linux `user_namespaces(7)`
lists OverlayFS as mountable by a process with `CAP_SYS_ADMIN` in the user
namespace that owns its mount namespace, since Linux 5.11. This makes a
trusted setup-time overlay mount a candidate without enabling nested namespaces
for the payload, but does not prove that a host kernel, policy, filesystem, or
Bubblewrap build will permit it. [Product namespace command](../crates/rejentt-sandbox/src/sandbox.rs#L145-L195),
[Linux user namespace mount permissions](https://man7.org/linux/man-pages/man7/user_namespaces.7.html)

OverlayFS requires the work directory and upper directory to share a
filesystem; a writable upper filesystem must support the relevant extended
attributes and valid `d_type` values. Deleting lower entries writes whiteout or
opaque-directory markers into the upper. Those kernel markers are not normal
workspace files and must not be copied directly into Product. A semantic diff
against the merged tree or a tested, narrowly scoped upper decoder would be
needed. Linux also says changing the underlying trees while an overlay is
mounted produces undefined behavior. [Linux kernel OverlayFS documentation](https://docs.kernel.org/filesystems/overlayfs.html)

Bubblewrap's documented overlay arguments use paths rather than FD arguments.
Passing the captured workspace pathname directly would weaken Product's
descriptor-pinned root against path replacement. A candidate must preserve the
captured root through a trusted descriptor-based mount step before overlay
setup, or use another reviewed arrangement. It must also keep the lower
unchanged while mounted: TaskSession's in-process revision fence blocks
Product-managed writes during a process run, but it does not observe direct
host writes. [Bubblewrap path arguments](https://github.com/containers/bubblewrap/blob/v0.11.0/bwrap.xml),
[workspace revision fence limits](../src/core/task.rs#L738-L740),
[process read lease](../src/core/lifecycle/session.rs#L832-L843)

## Promotion seam and rollout

1. **Keep the current execution contract.** Until a separate promotion change
   is implemented and verified, successful sandbox execution still means only
   that the disposable workspace was used; changes are not promoted. Do not
   enable or advertise the draft profile through default CLI/provider flows.
   If staging or export cannot establish its contract, report that promotion
   was unavailable and leave changes unpromoted; never fall back to a writable
   host bind.
   [Draft-only status](offline-cargo-profile.md#draft-disposable-bounded-workspace-profile),
   [fixture-only gate](real-sandbox-fixtures.md#draft-only-disposable-workspace-profile)

2. **Capture a baseline and export a bounded semantic change set.** At snapshot
   time, a trusted component should retain a manifest of normalized relative
   paths, entry types, content digests, and only the metadata needed to detect
   conflicts. The current runner replaces itself with the payload, and the
   workspace tmpfs lives in Bubblewrap's mount namespace; after Bubblewrap exits
   and that namespace is torn down, the current host process cannot read the
   final copy. A promotion design must add a trusted exporter that retains
   access to the staging mount while it proves the payload tree is quiescent.
   The bounded runner's outer `CgroupSupervisor.clean` runs only after execution
   returns: it kills the whole run cgroup, stops the transient systemd unit, and
   confirms that the cgroup is empty. That check cannot run before diffing while
   the in-namespace tmpfs must stay available, because it would also kill the
   runner and tear down the mount namespace. Nor does the separate Full Access
   process-group/pipe cleanup flag prove that the bounded payload tree is
   quiescent. [Bounded run cleanup order](../crates/rejentt-sandbox/src/linux/contained_run.rs#L243-L253),
   [whole-cgroup cleanup](../crates/rejentt-sandbox/src/linux/cgroup.rs#L267-L295),
   [Full Access cleanup limitation](process-execution-safety.md#L288-L293)

   The promotion design must therefore provide a separate payload-only
   quiescence boundary while a trusted exporter retains the stage, such as a
   separately killable payload child group or a host-owned staging backing
   retained through a pinned descriptor. The exact split is not implemented or
   host-verified. If it cannot prove all payload descendants stopped before
   reading the stage, discard the staged copy and do not export. Only then
   compare the final copy with the baseline and send a size-limited change set
   over a separate bounded channel to the host. The host buffers only this
   bounded artifact and acknowledges receipt; it does not apply the changes
   yet. Only after that acknowledgement may the exporter exit and allow mount
   teardown. The host must then confirm the existing outer cgroup cleanup before
   TaskSession authorizes Tools to apply the buffered change set. If cleanup is
   unconfirmed, leave the workspace unchanged. Keep exporter IPC separate from
   payload output, and enforce independent bounds on changed paths, depth,
   per-file bytes, and total exported bytes.

   The current copy manifest checks source metadata during copying but does not
   retain content hashes or implement a post-run diff.
   [Runner payload exec](../src/bin/rejentt-sandbox-runner.rs#L185-L201),
   [mount namespace and tmpfs setup](../crates/rejentt-sandbox/src/sandbox.rs#L180-L260),
   [current snapshot manifest](../crates/rejentt-sandbox/src/bounded_workspace.rs#L80-L128),
   [copy completion](../crates/rejentt-sandbox/src/bounded_workspace.rs#L190-L218)

3. **Apply only through TaskSession and Tools.** Add one explicit registered
   mutation operation whose request/authorization is bound to the exact change
   set and captured workspace identity/revision. TaskSession remains the only
   authorization and lifecycle gate. After the process returns and outer
   cleanup is confirmed, release the process run's shared read lease before
   trying to acquire the batch's exclusive write lease. Then compare the
   captured root identity/revision and every target under that exclusive lease;
   reject the whole set if the revision changed while the read lease was
   released. Keep the exclusive lease through all per-file commits and
   readbacks. Call internal workspace-safety operations under the held lease;
   calling public per-file TaskSession methods would reacquire it, and releasing
   it between files would allow leased operations to interleave.

   The exclusive lease will hide intermediate commits from workspace readers
   only after those readers participate in the same fence. The current
   `read_workspace_file`, `list_workspace_directory`, and workspace search
   methods do not acquire a shared lease, so add one to all TaskSession
   workspace read APIs and registered read Tools before relying on the batch
   fence to protect their observations. The fence still cannot block direct
   host writes, which remain an explicit race limitation. It also cannot hide
   per-file commits from host readers or other Product processes that do not
   participate in this in-process fence; a journal does not make the batch
   atomically visible. A conservative first version can support only
   new directories, new UTF-8 files up to 1 MiB, and eligible UTF-8 file
   updates up to 1 MiB. It should reject deletes, renames, binaries, symlinks,
   unsupported modes, hard-link topology changes and all `.git`/`.rejentt`
   paths. Add later mutation types only with their own reviewed Tools contracts.
   [TaskSession and Tools
   separation](../src/core/lifecycle/session/workspace.rs#L225-L400),
   [protected paths](../src/tools/workspace_safety/paths.rs#L114-L129)

4. **Detect stale bases and direct-host races.** Bind export to the captured
   root identity and TaskSession revision. Before applying, compare each
   changed path against its captured base state; reject the whole plan before
   the first write if a target was removed, replaced, or edited. The shared
   revision fence protects only Product-managed operations. Since direct host
   writes bypass it, strong conflict guarantees also require a caller-owned
   quiescence/cooperative-lock contract; content checks alone cannot exclude a
   non-cooperating write racing the apply. [Revision fence implementation](../src/core/task.rs#L738-L840),
   [captured workspace identity](../src/tools/workspace_safety/types.rs#L157-L175)

5. **Journal the batch and report its real outcome.** Persist a host-owned
   operation record outside the workspace (which is itself protected
   metadata), including operation ID, root identity, base revision, bounded
   path list, before/after digests, and per-file intent/commit/verification
   states. Persist intent before the first mutation and each result after its
   per-file commit. On restart, compare current targets to recorded before and
   after states; if neither matches, report `unknown` and require recovery
   instead of replaying blindly. Retain before-images if rollback is offered.
   Report `partial` when some paths committed, `unknown` when commit or cleanup
   cannot be verified, and success only after every requested path is read
   back. If a journal cannot be written or reconciled, fail closed. These are
   proposed outcomes, not current Product result variants.

TaskSession's existing workspace revision fence increments before managed
mutation attempts and serializes managed writers against process reads. The
existing file replacement helper stages one file, syncs and checks it, renames
it, and verifies readback; it can report a committed-but-unverified result.
Neither this per-file helper nor the Linux `rename(2)` operation makes a list
of file replacements atomic. `rename(2)` describes atomic replacement of one
destination path, and Product invokes one committer for one file at a time; a
failure or crash after item *k* can leave the first *k* items committed. A
journal supports diagnosis and recovery, not an all-or-nothing filesystem
transaction. [TaskSession revision behavior](../src/core/task.rs#L827-L837),
[per-file replacement](../src/tools/workspace_safety/replace.rs#L231-L365),
[Product unknown outcome](../src/tools/workspace_safety/types.rs#L16-L31),
[`rename(2)` atomicity](https://man7.org/linux/man-pages/man2/rename.2.html),
[`std::fs::rename`](https://doc.rust-lang.org/std/fs/fn.rename.html)

## Host evidence limits and open requirements

Product documents the fixed host contract as a non-root Linux user service,
cgroup v2 delegation, an accessible user systemd manager, and Bubblewrap 0.10.0
or a compatible build accepting the exact options in use, including
`--ro-bind-fd`. It also requires nested user namespaces to be disabled. A
version string alone does not establish option compatibility. Bubblewrap
0.10.0 added FD binds; Bubblewrap 0.11.0 added its overlay options. An overlay
profile therefore needs a separately checked minimum/feature contract and
readiness probe for the exact overlay command, plus a verified non-setuid
Bubblewrap build. [Product host requirements](offline-cargo-profile.md#required-host-capabilities),
[Bubblewrap 0.10.0 release](https://github.com/containers/bubblewrap/releases/tag/v0.10.0),
[Bubblewrap 0.11.0 release](https://github.com/containers/bubblewrap/releases/tag/v0.11.0)

The repository describes bounded-copy execution as draft-only, gated by an
ignored host fixture and exact opt-ins; the fixture recipe requires Linux
rootless user/network namespaces, supported Landlock, sized tmpfs mounts, and
the pinned descriptor path. It tests disposable copy behavior, not promotion
or OverlayFS. Ordinary CI and source-level command construction do not prove
host enforcement. This note did not run that fixture or probe any host. Current
support is therefore unknown for OverlayFS availability, OverlayFS upper
filesystem features, Bwrap 0.11 overlay option support, non-setuid installation,
path-pinning setup, promotion durability, and concurrent external writers.
No OverlayFS or promotion runtime success is claimed. [Fixture evidence limits](real-sandbox-fixtures.md#what-is-still-unproven),
[draft bounded-copy host requirements and scope](real-sandbox-fixtures.md#draft-only-disposable-workspace-profile)
