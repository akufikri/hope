# Contributing to Hope

Hope welcomes focused bug fixes, documentation improvements, tests, protocol
clarifications, and well-scoped features. For large architecture, scheduler,
governor, protocol, or security-model changes, open or reference an issue first
and agree on scope with the maintainer before substantial implementation.

## Choosing a contribution

- Explain the concrete problem and keep related corrections together.
- Report what you verified and any coverage you could not run. Do not present
  source-only reasoning as runtime evidence.
- Justify the review and maintenance cost of a change. Prefer extending existing
  crates, protocol methods, fixtures, and conventions before adding new layers.
- Keep cosmetic polish with useful fixes where practical; collect unrelated
  cosmetic suggestions in an issue rather than mixing them into a behavior
  change.
- Finish or consolidate open work before starting a large series of pull
  requests. Link overlapping issues or PRs as soon as the overlap is known.

## Reporting issues

Every change should be tracked in a GitHub Issue before work starts. Write
issues in **English, completely and in detail**, using the relevant sections:

- **Context / goal:** the concrete problem, desired outcome, and affected user
  or workflow.
- **Scope:** components, dependencies, and boundaries.
- **Requirements:** actionable checklist of required behavior.
- **Acceptance criteria:** observable checks that prove completion.
- **Verification / test plan:** focused tests, commands, edge cases, or e2e
  harness checks needed.
- **Risks / notes:** tradeoffs, constraints, compatibility concerns.
- **Out of scope:** what this issue intentionally does not cover.
- **References:** source files, related issues/PRs, or external references.

For bug reports include the observed result, shortest reproduction, tested
version/commit, environment, expected behavior, and the smallest useful
sanitized output. Mark missing information clearly (`NOT_ENOUGH_INFO`) rather
than guessing. One issue per underlying problem; add related symptoms to the
existing issue.

Security reports must **not** be opened as public issues. Follow
[`SECURITY.md`](SECURITY.md) and use GitHub private vulnerability reporting
through the Security tab.

## Branch and pull request workflow

Development changes must use a new branch from up-to-date `main` and merge back
through a pull request. Direct pushes to `main` are not part of the workflow.

```bash
git switch main
git pull --ff-only
git switch -c <type>/<issue-number>-<short-slug>
```

Examples: `feat/12-cache-wiring`, `fix/18-cancel-race`, `docs/20-contributing`,
`refactor/25-governor-admission`.

- Reference the issue in commits and in the PR body (`Closes #N` or `Refs #N`).
- Keep the PR scoped to the issue. Split unrelated work into separate
  branches/PRs.
- Delete the branch after merge; keep the issue/PR trail readable.
- Do not overwrite unrelated working-tree changes.

## Pull request ownership and readiness

AI-assisted contributions are welcome. Every PR must have a human owner who
takes responsibility for the complete change, including code, tests,
documentation, and claims produced with AI assistance. The PR author is the
owner unless another human is named in the PR and explicitly accepts ownership.

Before requesting review, the human owner must:

- Review the final diff and relevant existing code; be able to explain the
  problem, chosen approach, fit with the repository, and meaningful edge cases.
- Provide evidence that the change works: summarize what was checked, observed
  results, and gaps in the PR body. Use focused tests, representative CLI
  output, or e2e harness output. Never report an unrun check as passing.
- Keep the PR description concise and current: problem, observable outcome,
  approach, verification evidence, and risk/limitations.

PR titles must use a conventional commit subject, for example:

```text
feat: wire BLAKE3 cache into Gradle execution
fix: reject stale proposals after re-planning
docs: add contributor guide
refactor: simplify governor reservation release
```

Accepted types include `feat`, `fix`, `docs`, `refactor`, `perf`, `test`,
`build`, `ci`, `chore`, and `revert`. Draft PRs may request early feedback.
Maintainers review the final diff, scope, and evidence before merging; passing
checks or automated review does not replace human ownership.

## Development setup and checks

Requirements: macOS arm64 (primary verified environment), Rust stable with
Cargo (`rustc 1.100.1` / `cargo 1.100.1` used for this checkout), Blood compiler
`0.0.23` on `PATH`, Python 3 and `jq` for the e2e harnesses, plus `git` and
`gh` for the PR workflow.

Rust workspace:

```bash
cd core/rust
cargo build
cargo test
```

Targeted crate runs are listed in [`core/rust/README.md`](core/rust/README.md)
(for example `cargo test -p hope-governor`, `cargo test -p hope-coordinator --test engine`).

Blood workspace:

```bash
cd core/blood
blood check
blood test --engine native
blood build hope_policy.main -o policy/hope-policy
blood build hope_cli.main -o cli/hope
```

End-to-end harnesses from the repository root:

```bash
./tests/e2e_core.sh   # builds Rust workspace, drives coordinator + socket IPC
./tests/e2e_full.sh   # real coordinator + real Blood policy worker + Blood CLI
```

Run checks that cover your change. Tests run unprivileged and use `tempfile`
directories; no root, no network, and no real Android SDK/JDK/Gradle are
required. Test fixtures live in `fixtures/`; tests copy fixtures into temporary
directories so fixtures are never mutated. For protocol or handle/AST changes,
update both the Rust and Blood sides together (see `protocol/ipc-v1.md` and
`protocol/policy-worker-v1.md`).

## Code and design expectations

- Preserve security boundaries: no TCP listener, 0700 runtime directories and
  0600 socket/journal files, peer euid checks, frame size limits and fail-closed
  parsing, argv-only process spawning, PID-reuse guards, and log redaction. Do
  not weaken checks for convenience.
- Keep unimplemented capabilities honest: no fake data, mock proof, placeholder
  behavior, or CLI output claiming unimplemented features work. Unsupported
  commands must say so and exit 2.
- The Rust coordinator remains the authoritative owner of reservations,
  processes, state, and the socket. Blood proposes admissions from immutable
  snapshot generations and does not bypass that boundary.
- Prefer extending existing patterns and helpers over duplicate
  implementations. Delete dead code and stale comments when changing behavior.
- Fail closed when identity, capacity, or protocol validity cannot be
  verified — never fabricate zero values or unknown telemetry.
- Do not claim security, performance, or reliability guarantees without
  measured evidence. Planner and scheduler constants are provisional heuristics
  until benchmarked.
- Avoid unnecessary dependencies. The Rust core intentionally has no async
  runtime and no framework; keep dependencies minimal and pinned in the
  workspace `Cargo.toml`.
- For IPC/protocol changes, update `protocol/`, both Rust and Blood
  implementations, fixtures, and both e2e harnesses together.

## Documentation and repository hygiene

- Keep design docs in sync when behavior changes (CORE, SPEC, CLI-SPEC,
  IPC-PROTOCOL, SECURITY, etc.). Note that `docs/` is currently ignored by git
  in this repository state (`.gitignore` has `docs/*`), so doc changes there
  are not committed unless deliberately force-added.
- Update `README.md` when user-visible setup, CLI, or behavior changes. Update
  `SECURITY.md` for security-policy or reporting changes.
- Keep links and images valid; use relative links for repository files.
- Never commit secrets or artifacts: keystore/signing secrets, API tokens, password
  fields, scanner parameters, local databases/keys/logs, build outputs
  (`core/rust/target/`, `core/blood/**/target/`, `fixtures/**/build/`,
  `fixtures/**/.gradle/`, `__pycache__/`, `*.pyc`, `*.profraw`), or local
  `docs/` material. Signing secrets are never accepted as CLI arguments.
- All issue and PR information must be written in English, complete and detailed.

## Dependencies and licensing

- Avoid adding a dependency when the standard library or an existing project
  dependency is sufficient.
- Review new dependency licenses and preserve third-party notices where present.
- Hope is licensed under the Apache License, Version 2.0; see
  [`LICENSE`](LICENSE). The design documents list Apache-2.0 as the proposed
  license with legal review still pending. Contributing code means agreeing it
  may be distributed under the project license.
- A DCO or CLA is not currently required; that decision is pending legal review
  per the open-source strategy, so no sign-off is enforced at this time.

## Review and maintainer process

- Maintainers triage issues, confirm scope, and review the final diff, tests,
  documentation, and claims.
- Scope changes that materially expand a proposal need an explicit decision in
  the linked issue/PR before integration.
- Review comments are about the work; address actionable feedback or explain
  disagreement with evidence.
- If a change overlaps an existing fix or PR, maintainers may ask for rebase,
  narrowing, or closure when superseded.
- Unresolved security, privacy, protocol, or scope-fit issues can block merge;
  do not bypass protected-main rules.

## References

- [`README.md`](README.md) — project overview, architecture, CLI, verification, limits
- [`SECURITY.md`](SECURITY.md) — vulnerability reporting and supported versions
- [`core/rust/README.md`](core/rust/README.md) — Rust crates, IPC, governor, supervisor, cache, limits
- [`core/blood/README.md`](core/blood/README.md) — planner, scheduler, policy worker, CLI
- [`adapters/README.md`](adapters/README.md) — adapter contract and fixtures
- [`protocol/ipc-v1.md`](protocol/ipc-v1.md) and [`protocol/policy-worker-v1.md`](protocol/policy-worker-v1.md) — wire contracts
