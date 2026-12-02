# Krypper — Repository and code review guidance

Consult [DEVELOPMENT.md](DEVELOPMENT.md), [CONTRIBUTING.md](CONTRIBUTING.md), and relevant technical contracts. Review current behavior rather than assuming proposed features are implemented.

## Code review guidelines

Apply to changed source, runtime, interfaces, tests, dependencies, documentation, build configuration and release artifacts.

### Shared review standard

- Prioritize consequential, introduced, actionable defects. Inspect affected callers, contracts, tests and surrounding context. Report a concrete failure scenario, location, violated contract and impact; suggest a focused correction.
- Use P0 for critical widespread harm, P1 for high-impact defects, P2 for material but limited defects, and P3 for minor actionable defects. Prioritize P0/P1; report lower priorities only when useful and supported. Avoid cosmetic preferences, duplicates, speculation and unrelated pre-existing issues.
- Distinguish missing or unknown evidence from demonstrated failure or success. Do not claim tests ran unless observed; do not treat review completion as approval, proof of correctness or permission to merge.
- Respect documented, authorized exceptions. Review guidance does not create new merge gates, approvals, execution permissions or scheduling rules. Existing authorization, required CI and repository protections remain authoritative.
- Protect credentials, user data and non-public material in findings. Owner-authorized agents and review services may access material within their granted scope for their assigned work; do not publish restricted information or transfer it to unauthorized destinations. Public product code, technical documentation and permitted technical provenance may be published normally.
- Preserve applicable third-party licenses and required attribution.

### Product-specific review rules

- **Correctness and reliability:** Flag introduced bugs, regressions, invalid state transitions, races, resource leaks and incorrect error handling. Check cancellation, interruption, retries, recovery and partial failures where affected; never silently convert failed or unknown outcomes to success.
- **Architecture:** Preserve Core, Brain, Harness, Tools and interface responsibilities, provider-independent contracts and existing state ownership. Flag competing runtimes, duplicate implementations, circular dependencies and alternative permission authorities. Extend suitable existing components rather than creating parallel ones.
- **Security:** Flag authorization bypass, privilege escalation, workspace escapes, unsafe paths, sandbox weaknesses, unapproved effects, sensitive logging, credential exposure and unintended transfers. Enforce authority locally at effect boundaries; models, skills, plugins, hooks and untrusted inputs must not elevate it. Fail closed where required controls cannot be established. Distinguish explicitly authorized, documented Full Access from a sandbox escape; flag bypasses of its required confirmation or scope.
- **Platform compatibility:** Review Linux, macOS and Windows against their actual current contracts. Preserve typed unavailable outcomes where support is absent; flag unconfined fallbacks. Compilation alone is not runtime verification. Require relevant evidence for changed platform-support claims.
- **Maintainability:** Flag oversized or complex files when mixed responsibilities, coupling or navigation materially harms maintainability. Prefer cohesive modules, focused functions, clear ownership, narrow interfaces and meaningful comments. Avoid duplicate logic, speculative abstractions and unrelated refactoring. Preserve compatibility facades where needed; no arbitrary line-count limits.
- **Verification:** Flag missing or weakened tests for consequential changes, including relevant normal, denial, failure, cancellation, recovery and regression paths. Separate offline fixtures, mocks, host-level sandbox tests, live providers and platform evidence. Skipped, ignored, stale, unrelated and unexecuted checks are not passes. Required CI and independent review must apply to the relevant PR head.
- **Version and release integrity:** Flag unintended inconsistencies among Cargo manifests, lockfiles, package metadata, CLI version output, changelogs and release artifacts. Check dependency compatibility, security, licensing and reproducibility; preserve the declared MSRV. Do not require a version bump on every PR absent existing policy.
- **Documentation:** Flag material mismatches with implemented behavior and unsupported claims of readiness, safety, compatibility or completeness. Distinguish implemented, experimental, unavailable and proposed capabilities.

Review changes proportionately to risk; do not expand the PR scope or expose non-public material in public artifacts.
