# DRM Monorepo Codebase & Engineering Standards

Normative sources: [docs/architecture.md](docs/architecture.md), [docs/spatial_architecture.md](docs/spatial_architecture.md), [docs/ui-architecture.md](docs/ui-architecture.md), [work-plan.md](work-plan.md), [AGENTS.md](AGENTS.md).

Precedence: architecture docs > work-plan > this document. This document defines codebase organization and engineering practice; it never overrides architecture.

---

## 1. Repository Layout

```text
drm/
├── .github/
│   ├── workflows/                  # ci.yml · sanitizers.yml · audit.yml · release.yml (§5.2)
│   ├── ISSUE_TEMPLATE/             # bug_report.yml, feature_request.yml
│   └── PULL_REQUEST_TEMPLATE.md
│
├── .cargo/config.toml              # target flags, sccache, cross-compilation profiles
├── Cargo.toml                      # virtual workspace; [workspace.dependencies], [workspace.lints]
├── Cargo.lock                      # committed; reproducible builds on every platform
├── rust-toolchain.toml             # pinned toolchain + components
├── deny.toml                       # cargo-deny: licenses, bans, advisories, sources
├── rustfmt.toml                    # max_width = 100
├── pnpm-workspace.yaml             # frontend workspace + version catalogs
├── package.json                    # workspace scripts (fmt, lint, build, test-all)
├── tsconfig.base.json              # shared strict TS compiler options
├── .editorconfig                   # universal whitespace, indentation, encoding rules
├── .clang-format                   # C11 / C++20 formatting specification
├── pyproject.toml                  # ruff, mypy --strict, pytest
├── .gitignore                      # build caches, generated artifacts, runtime state
├── .gitattributes                  # LF normalization, binary markers
├── LICENSE-MIT                     # dual license: MIT OR Apache-2.0 (§7.2)
├── LICENSE-APACHE
├── README.md                       # entry point and quickstart
├── CONTRIBUTING.md                 # environment, workflow, review rules
├── SECURITY.md                     # vulnerability reporting policy (§7.2)
├── CHANGELOG.md                    # Keep-a-Changelog format (§6.5)
├── CODEOWNERS                      # subsystem ownership (§7.1)
├── AGENTS.md                       # directives; normative for all agents
├── work-plan.md                    # 24-month program schedule (Phases 1–34)
├── codebase.md                     # this document
│
├── crates/                         # Rust workspace members; layering in §2.1
│   ├── drm-types/                  # primitives, handles, status codes; zero dependencies
│   ├── drm-core/                   # SHM backends, channels, rings, hazard pools, epochs, precommit, trace lanes
│   │   └── src/{shm,channel,hazard,ring,alloc,trace}/  # shm/{segment,lock,process}=POSIX, shm/windows=Win32
│   ├── drm-ffi/                    # canonical C ABI exports; drm.h single source of truth
│   ├── drm-router/                 # boundary router: framing (UDP/TCP/serial), priority lanes, traffic shaping
│   ├── drm-spatial/                # spatial-temporal engine (Phase 33)
│   │   └── src/{types,transform,geodetic,forest,conventions,clock,cache,plan,history,query,historical,handle,writer,grid,proximity,tolerance,tf2}.rs/
│   ├── drm-workspace/              # parser, WorkspaceModel, verify, codegen, topology, orchestrator, watch, deploy
│   │   └── src/{parser,model,verify,codegen,topology,orchestrator,watch,deploy,spatial}/  # spatial/{mod,bvh}.rs
│   ├── drm-record/                 # record/replay; recorder-owned buffers; no disk I/O on borrows
│   ├── drm-diag/                   # out-of-band diagnostics aggregation daemon
│   ├── drm-trace/                  # non-blocking best-effort event tracing
│   ├── drm-rpc/                    # request/response and actions over correlated topic pairs
│   ├── drm-cli/                    # `drm` executable + `drm studio --stdio` host
│   ├── drm-extension-host/         # WASM extension host process (wasmtime resource budgets)
│   └── xtask/                      # all repository automation (§5.1); README.md = command registry
│
├── bindings/                       # first-party bindings over drm-ffi (C++ includes ROS 2 bridge/RMW adapters)
│   ├── c/                          # drm.h distribution + pure C11 ABI conformance suite
│   │   ├── include/drm/drm.h
│   │   └── tests/
│   ├── cpp/                        # C++ bindings, ros2-bridge, ros2-rmw                        # C++20 header-only RAII (drm::Borrow<T>) + Catch2 tests
│   │   ├── include/drm/drm.hpp
│   │   └── tests/
│   ├── rust/crates/drm/            # safe Rust SDK; borrow guards (root workspace member)
│   └── python/                     # PyO3 native module + pure facade; maturin build
│       ├── drm/                     # pure facade: Context/Topic/Copy, ContractError
│       ├── native/                  # PyO3 crate `drm-python` (workspace member)
│       ├── tests/
│       └── pyproject.toml
│
├── packages/                       # shared TypeScript packages (§2.3)
│   ├── studio-protocol/            # generated TS types + JSON-RPC schema (codegen output)
│   ├── studio-extension-api/       # stable public API surface for Studio extensions
│   └── drm-visual-schemas/         # drm.visual.* vocabulary; never merged into core
│
├── apps/studio/                    # DRM Studio: React 19 + TS + Vite + Tailwind + Radix
│   ├── electron/                   # main process, window lifecycle, stdio RPC bridge
│   ├── src/
│   │   ├── activities/             # Workspace, Nodes, Topics, System, Graph, Run, Settings
│   │   ├── components/             # Inspector, Problems, resizable panels
│   │   ├── panels/                 # built-in visualization panels
│   │   ├── rpc/                    # typed JSON-RPC client (studio-protocol)
│   │   └── stores/                 # Zustand UI state only — zero DRM logic
│   ├── vite.config.ts
│   └── electron-builder.json5
│
├── examples/                       # CI-executed workspace + node per binding language
│
├── tests/                          # whole-system harness (§4); per-crate tests live inside crates
│   ├── platform/                   # OS platform conformance: SHM create/open/cleanup, locks, identity
│   ├── conformance/                # 4-language cross-process ABI and interop matrix
│   ├── fixtures/                   # manifests, .drm schemas, golden/ byte vectors
│   ├── fuzz/                       # cargo-fuzz targets: schema, framing, hazard protocol
│   ├── stress/                     # chaos: kill -9 races, PID reuse, pool exhaustion
│   └── soak/                       # long-duration stability (rotation + ledger)
│
├── docs/
│   ├── README.md                   # documentation index
│   ├── architecture.md             # normative core specification
│   ├── spatial_architecture.md     # normative spatial specification
│   ├── ui-architecture.md          # normative Studio specification
│   ├── work-plan/                  # milestone execution documents (weekly plans reference ../algorithms/)
│   ├── algorithms/                 # canonical algorithm pseudocode, grouped per subsystem (runtime/toolchain/router/bindings/ops/studio/spatial/program)
│   ├── spec/                       # derived component specs: grammar, diagnostics, ABI policy, capability tables (non-normative; §2.4)
│   ├── req/                        # requirement registry (§6.2)
│   └── adr/                        # decision records (§6.3)
│
└── references/                     # read-only; strictly clean-room; never edited, never copied
```

Artifact rules:
- Generated bindings are never committed to this repo and never hand-edited (§3.1 R6).
- Runtime deployment state (`.drm/deploy/`, `studio.local.json`) is machine-local and git-ignored.
- `references/` is local-only and git-ignored, outside the workspace graph; it is never committed, and any reference copy reaching the repo is rejected at review (AGENTS R2/R3).

---

## 2. Codebase Structure

### 2.1 Crate Layers
| Layer | Crates | May depend on | Must not depend on |
|---|---|---|---|
| types | `drm-types`, `drm-cdr` | nothing (`drm-cdr` is a zero-dependency leaf codec) | — |
| runtime | `drm-core`, `drm-ffi`, `drm-router`, `drm-spatial`, `drm-rpc` | types; lower runtime layers | toolchain, ops, facades |
| toolchain | `drm-workspace` | types | runtime, ops, facades |
| ops | `drm-record`, `drm-diag`, `drm-trace` | core, types | each other, toolchain, facades |
| facade | `drm-cli`, `drm-extension-host`, `xtask` | any lower layer | — |
| bindings | `bindings/{c,cpp,rust,python}` | ffi (rust also core) | toolchain, ops, facades |

### 2.2 Structural Rules
1. `drm-types` has zero dependencies.
2. `drm-core` has no networking, disk, or compiler dependencies (architecture MVP boundary).
3. `drm-workspace` never depends on `drm-core` — toolchain and runtime evolve independently.
4. Ops crates never depend on each other; composition happens only in `drm-cli`.
5. Every new crate declares its layer and a CODEOWNERS entry in its creation PR.
6. Enforcement is mechanical, not cultural: `xtask check-layering` (cargo-metadata graph) + `cargo-deny` bans, blocking in CI (§5.2).

### 2.3 Frontend Package Rules
1. `packages/*` are consumed by apps; packages never import apps.
2. `studio-protocol` is generated output (§3.1 R6); hand edits are rejected by `xtask gen-check`.
3. `studio-extension-api` is the only permitted extension surface; internals, stores, and Electron APIs are never exposed (ui-arch).
4. `drm-visual-schemas` stays out of DRM core, permanently.

### 2.4 Directory Conventions
1. Per-crate unit/property tests live inside each crate; `tests/` holds only whole-system suites (§4.1).
2. `examples/` contains one buildable, CI-executed workspace per binding language.
3. All automation lives in `xtask/` (§5.1); no one-off shell scripts.
4. Documentation set: normative specs (architecture docs), canonical algorithms, execution plan (work-plan), derived component specs (`docs/spec/`, non-normative; architecture wins conflicts), requirement registry (§6.2), decision records (§6.3). Algorithm coverage must include every non-deferred normative architecture path. Coverage closure is governed by `docs/spec/coverage-policy.md` (`I-QAL8`/`I-QAL9`), the public-surface freeze prep by `docs/spec/api-inventory.md` (`REQ-QAL-021`), the freeze execution by `docs/spec/api-freeze.md` (`REQ-QAL-023`), and pilot packaging by `docs/spec/packaging.md` (`REQ-QAL-026`).

---

## 3. Coding Standards

### 3.1 Universal Rules (all languages)
| # | Rule |
|---|---|
| R1 | **Architecture-first** (AGENTS R1): no implementation edit without architecture alignment; architecture-affecting PRs carry the arch edit and the REQ registry diff (§6.2) in the same PR. |
| R2 | **Traceability**: every public function, error branch, and test cites ≥1 registry ID: `// REQ: REQ-CORE-042 (Hazard slot acquisition and ABA generation check)`. Enforced by `xtask audit-traceability`; untraceable code is rejected at review. |
| R3 | **Comments**: terse, rationale-only (AGENTS R7). Mandatory: `// SAFETY:` on every unsafe block; `// REQ:` citations. Prohibited: code narration, history comments. |
| R4 | **Errors**: one status taxonomy in `drm-types`, mirrored 1:1 by stable fixed-width `int32_t` C codes with explicit values. Data paths return errors — never panic, `unwrap`, or `expect`. Init/teardown may `expect` with an invariant-stating message. |
| R5 | **Data-path discipline**: steady-state publish/consume performs no allocation, no logging, no blocking locks, no unbounded syscalls. Atomics carry explicitly documented acquire/release ordering. Diagnostics flow only through the observability plane (`drm-trace`, channel counters, `drm-diag`). |
| R6 | **Generated code**: never hand-edited. Emitted with a `@generated` banner naming the generator version; CI regenerates and fails on diff; unchanged outputs preserve timestamps to avoid rebuild cascades. |
| R7 | **Naming**: crates `drm-*`; modules/fields `snake_case`; types `UpperCamel`; topics `domain/name` (kebab); REQ IDs `REQ-<AREA>-<NNN>` with areas `CORE \| TOOL \| ROUTE \| SPATIAL \| BIND \| STUDIO \| OPS \| QAL`. |
| R8 | **Platform isolation**: OS-specific code exists only in `drm-core::shm` backends and router transport adapters; no scattered `#[cfg(windows)]`; backend traits frozen in W1 (work-plan risk register). |
| R9 | **API surface**: `missing_docs` denied; public items document their REQ contract; internals are `pub(crate)` or `#[doc(hidden)]`. |
| R10 | **Files**: UTF-8, LF, final newline; code ≤100 columns; enforced by `.editorconfig` and formatters. |
| R11 | **Shared atomics**: shared-memory layouts use explicit fixed-width atomic fields, never aggregate or packed atomics. Activation proves required atomics lock-free. Protocol docs name linearization points and crash states. |

### 3.2 Rust (`crates/*`, `bindings/rust`, `bindings/python/native`)
- Edition 2024; toolchain pinned via `rust-toolchain.toml`; formatting via rustfmt (`max_width = 100`).
- Lints via `[workspace.lints]`: all crates deny warnings; runtime crates additionally deny `clippy::unwrap_used`, `clippy::expect_used`, `clippy::panic`, `clippy::pedantic`. Init/teardown exceptions use narrow module-level allows with an invariant comment (R4).
- `unsafe_op_in_unsafe_fn` denied globally; `#![forbid(unsafe_code)]` in toolchain, ops, and facade crates; `unsafe` is confined to `drm-core`/`drm-ffi` plus the thin `drm-ffi` call boundary in bindings (`drm` SDK, `drm-python` native core).
- Zero-allocation data path proven by a counting `GlobalAlloc` test harness plus `xtask audit-zero-alloc` (linker/symbol audit; MCU gates are preventive first — no heap implementation linked, malloc-family symbols are link errors, RTOS dynamic allocation disabled — with the linker-section audit as a secondary assertion, never review).
- Errors: typed enums via `thiserror`, mapping 1:1 to the status taxonomy (R4).
- Fail-stop FFI: expected conditions return `Status`; a Rust panic in `drm-core`/`drm-ffi` is an internal invariant violation that terminates the node process (`extern "C"` non-unwinding boundary; release profile `panic = "abort"`; no `catch_unwind`; no `Internal` status — OS/environment failures map to precise codes).
- API stability: `cargo-semver-checks` on every public crate (§6.4).

### 3.3 C and C++ (`bindings/c`, `bindings/cpp`)
- Standards: C11 (freestanding-safe subset on MCU targets); ISO C++20.
- Flags: GCC/Clang `-Wall -Wextra -Wpedantic -Wconversion -Wshadow -Werror`; MSVC `/W4 /WX`.
- MCU subset (`bindings/c` on RTOS/bare-metal): no heap, no recursion, statically bounded loops, `stdint.h` fixed-width types only, no stdio on the data path.
- MCU spatial subset (`bindings/c/mcu/drm_spatial.{h,c}`): fixed-size rigid transforms and pre-calculated static constants emitted at build (`emit_mcu_constants`); the ingest path resolves camera coordinates from a dynamic edge with one straight-line multiply (I-S13).
- ABI: opaque relocatable handles `{slot, generation, sequence}`; zero raw cross-process pointers; no exceptions across the C ABI boundary.
- C++: strict RAII — `drm::Borrow<T>` releases hazard slots on every scope exit, including exceptions; clang-tidy (`bugprone-*`, `cert-*`) runs on public headers.

### 3.4 Python (`bindings/python`)
- Python 3.10+; `ruff check` + `ruff format`; `mypy --strict`; pytest.
- Owned reads only (`latest()`, `next()`, `.numpy()`); no buffer protocol, `memoryview`, or NumPy view ever exposes DRM shared memory; the internal acquire→copy→release completes before control returns to Python (hazard-free after every call). PyO3 classes are `Send + Sync`; per-`Topic` native locks serialize endpoint calls; free-threaded CPython builds supported and tested (Phase 22).
- The generated API exposes only manifest-declared topics; violations raise `ContractError`.

### 3.5 TypeScript and React (`apps/studio`, `packages/*`)
- Node 22 LTS, pnpm, Vite; TS strict + `exactOptionalPropertyTypes`; ESLint flat config + Prettier; renderer import boundaries enforced (no Electron main, no Node built-ins).
- State separation (ui-arch): TanStack Query (workspace semantics) / Zustand (presentation) / DataStore (binary streams); high-rate telemetry never enters React global state.
- Zero DRM logic in the UI: validation, manifests, and mutations execute in the Rust engine over JSON-RPC; the renderer receives domain capabilities, never machine access.

### 3.6 Config and Documentation Files
- TOML: `taplo` fmt + check. YAML: `yamllint`. Markdown: `markdownlint` enforcing the terse house style. All three run in CI (§5.2).

---

## 4. Testing Standards

### 4.1 Levels
| Level | Location | Tooling | Scope | Cadence |
|---|---|---|---|---|
| Unit | per-crate `#[cfg(test)]`, crate `tests/` | built-in | module invariants | every PR |
| Platform | `tests/platform/` | multi-process harness | SHM create/open/cleanup, locks, process identity, fork | every PR (Linux/Windows) |
| Property | per-crate | proptest | encode→decode round-trips, ring/pool algebra | every PR |
| Compile-fail | binding crates, schema fixtures | trybuild | forbidden borrow lifetimes, contract violations | every PR |
| Fuzz | `tests/fuzz` | cargo-fuzz | schema parser, framing, hazard protocol | PR smoke + nightly |
| Sanitizer | core crates | ASan/TSan/Miri | memory and races; Miri on lock-free modules (OS SHM excluded) | PR (core) + nightly |
| Conformance | `tests/conformance` | matrix harness (`xtask test --cross-os`) | 4-language ABI + interop; cross-OS subset (green or scheduled) | every PR |
| Stress/chaos | `tests/stress` | harness | kill -9 at every borrow stage, PID reuse, pool exhaustion | nightly |
| Soak | `tests/soak` | harness (`xtask soak`) | long-duration zero corruption/deadlock; daily 24 h rotating topologies, parallel runs, memory-boundedness, three-consecutive-clean gate | daily + W8 gate |
| Fault injection | `xtask fault` | campaign harness (`xtask/src/fault.rs`) | publisher-crash, exhaustion-burst, subscriber-kill, serial-bomb, link-storm green; deterministic replay digest | W8 gate |
| Perf invariants | crate `benches/` | criterion + in-bench assertions (`REQ-QAL-012`) | zero-allocation + bounded-time p99 ceilings for runtime/router/codec/transport paths; a violation fails the bench | every PR (bench job) |
| Qualification | `xtask qualify` | gate packet harness (`xtask/src/qualify.rs`) | traceability (I-QAL1) + fault/soak (I-QAL2) + repro (I-QAL3) + conformance closure (I-QAL4) + docs CI + perf invariants (I-QAL5) | W8 gate |
| Golden vectors | `tests/fixtures/golden/` | all bindings | byte-identical layouts C/C++/Rust/Python | every PR |
| Examples | `examples/` | CI jobs | sample workspace builds and runs headless | every PR |

### 4.2 Testing Rules
1. Tests cite REQ IDs in name or doc comment; the registry maps REQ → implementation → test → result (§6.2).
2. **Regression permanence**: once a phase's suite is green, it becomes a permanent blocking CI gate (work-plan).
3. Golden vectors are the single shared fixture set; bindings never maintain private layout expectations.
4. **Flaky policy**: quarantine label; repaired or deleted within one week; quarantine count is a tracked metric.
5. Zero-alloc audits run per release of each runtime phase; enforcement is tooling, never review alone.

---

## 5. Tooling and CI

### 5.1 xtask Commands
| Command | Purpose |
|---|---|
| `xtask fmt` | rustfmt, clang-format, ruff, prettier, taplo, markdownlint —i |
| `xtask lint` | clippy `-D warnings`, mypy, eslint, yamllint, markdownlint |
| `xtask test` | unit + property + doc tests, all languages |
| `xtask check-layering` | crate dependency-layer verification (§2.2 R6) |
| `xtask gen-check` | strict generation check (§3.1 R6): the default subject is the mandatory fixture `tests/integration/primitive` (≥1 topic, ≥1 node, artifacts present — absence, emptiness or missing output each fail). An explicitly named `--workspace` may be legitimately empty, but declared content must ship its artifacts |
| `xtask audit-zero-alloc` | data-path allocation audit (§3.2) |
| `xtask audit-traceability` | REQ citation coverage (§3.1 R2) |
| `xtask docs` | build docs + execute examples headless |

Extension commands are registered in `xtask/README.md` and covered by ADR 0003: `golden-gen`, `soak` (`--duration <h>` | `--iterations <n>`, `--topology`, `--parallel <n>`, `--memory-bound <mb>`, `--report <path>`, `--ledger`, `--dashboard`), `fault` (`--campaign`, `--seed`, `--steps`, `--list`, `--dry-run`, `--json`), `qualify` (`--check`, `--json <path>`), `freeze` (`--check`, `--json <path>`), `pilot` (`--check`, `--json <path>`), `package` (`--check`, `--dry-run`, `--json <path>`), `release` (`--check`, `--json <path>`), `closeout` (`--check`, `--json <path>`), `test --stress`, `test --two-host`, `test --cross-os`, `bench --report-regressions`, `abi-check --against`, `publish`, `sbom`, `audit syscall`. Registered flags extend §5.1 commands (`audit-traceability --registry/--citations/--matrix`, `fmt --check`). No command runs outside this registry.

`xtask` is the single automation entry point — cross-platform by construction (Windows is a first-class platform, Phase 31), no external runner binaries required.

### 5.2 Workflows
| Workflow | Trigger | Contents |
|---|---|---|
| `ci.yml` | every PR / push | Matrix: Linux x86_64 + aarch64, Windows x86_64. `xtask lint`, `xtask test`, conformance, `check-layering`, memory-budget verifier (`budget` job), perf-invariant benches (`bench` job), qualification gate packet (`qualify` job), semver-checks, frontend lint/build |
| `sanitizers.yml` | PR (core paths) + nightly | ASan/TSan full matrix; Miri where applicable; scheduled Windows MSVC ASan |
| `windows-nightly.yml` | nightly | Windows conformance manifest (`cargo xtask test --cross-os`, green ×3; `--full` run ×2, run 2 green): SHM/identity/`LockFileEx` locks, publisher/consumer lifecycle parity (in-place `Init` reinit, restart epochs), publisher crash matrix (kill/restart ×50), reader-kill reclamation, link-cut isolation, bounded serial codec, socket transports, router framing/lanes/shaping, serial route integration, toolchain verify/budget/determinism, bindings golden/FFI rows (scheduled on `PORT_BOARD`), full cross-OS interop matrix (`--transport udp`/`tcp`/`serial`; 24 gate-blocking same-language core cells, mixed-language remainder tracked) |
| `soak-nightly.yml` | daily | 24 h soak over rotating topologies (`cargo xtask soak --duration 24`); records the run in the I-QAL2 ledger and uploads the dashboard artifact; a non-clean run opens a triage issue |
| `audit.yml` | nightly + release | cargo-deny, advisories, `audit-zero-alloc`, `audit-traceability`, `gen-check`, docs/examples execution, benchmark regression report |
| `release.yml` | tag `v*` | crates.io publish, Python wheels (maturin), Studio artifacts, SBOM, ABI compatibility check vs previous release |

Required checks: all `ci.yml` jobs. `audit.yml` runs nightly and on release; failures auto-file issues. Advisory scanning runs within `audit.yml` (codebase §7.2).

### 5.3 Caching and Build Performance
- sccache (Rust) and ccache (C/C++) keyed per toolchain; pnpm store cache; incremental Rust compilation disabled in CI.
- Layer separation keeps the `drm-workspace` subtree parallel to the `drm-core` subtree.
- Codegen fingerprints plus timestamp preservation make regeneration a no-op for unchanged inputs (§3.1 R6).

---

## 6. Change Management

### 6.1 Versioning and Release
1. All `drm-*` crates share one lockstep version (0.x until API freeze); `Cargo.lock` committed.
2. `drm.h` carries an ABI version with a one-way compatibility suite against previously supported versions (Phase 7 gate): older applications always run against newer libraries; newer applications run against older libraries only when they use no newer symbols (link-time), and node contract fingerprints record the required ABI.
3. Releases flow only through `release.yml` (§5.2) — never ad-hoc publishing.
4. v1.0 release candidate: `cargo xtask release --check` (`xtask/src/release.rs`, `REQ-QAL-028`) folds the completed Phase 34 packet into an RC tagged with the stamped deployment identity and requires the drafted release notes; a red gate line is only cleared by a fix or by a recorded waiver carrying a rationale and the review quorum (`REQ-QAL-029`).
5. v1.0 release + program close-out: `cargo xtask closeout --check` (`xtask/src/closeout.rs`, `REQ-QAL-030`/`REQ-QAL-031`/`REQ-QAL-032`) builds and publishes the release across every declared-supported target, grooms the post-1.0 backlog, and completes the program retrospective; `GATE_STATUS(M24W4) = PASS` (`REQ-QAL-033`).

### 6.2 Requirement Registry
- Location: `docs/req/` — `registry.csv` (`id, area, statement, source_ref, phase, test, status`); `README.md` defines the column schema. No separate per-area statement files; `area` groups rows.
- Column semantics: `source_ref` = architecture anchor + owning algorithm doc; `phase` = work-plan phase (1–34) whose gate verifies the requirement, resolved during Phase-1 extraction (never guessed); `test` = planned verification owner (algorithm Test Matrix anchor until the test exists, then the crate/`tests` path).
- Sync rule: the registry changes in the same PR as its architecture statement or implementation (work-plan risk register).
- Terminal gate: 100% REQ → implementation → test → passing result by Phase 34.

### 6.3 Decision Records
- `docs/adr/NNNN-<slug>.md` records any decision altering structure, layering, public API, or toolchain. Format: MADR 4.0.0 (`docs/standards.md`).
- Accepted ADRs are immutable; supersession creates a new record.
- ADRs capture rationale and context only; the architecture docs remain normative and win conflicts.

### 6.4 Deprecation and Breaking Changes
- Public crates: `cargo-semver-checks` blocks accidental breaking changes in CI.
- Public-surface freeze prep: the inventory and freeze-candidate list live in `docs/spec/api-inventory.md`, re-resolved mechanically by `xtask/src/inventory.rs` (`REQ-QAL-021`); a renamed or removed listed symbol fails `cargo xtask qualify`.
- Public-surface freeze execution: `cargo xtask freeze` (`xtask/src/freeze.rs`, `REQ-QAL-023`) locks the crate/binding versions and re-resolves every freeze candidate append-only; the freeze note is `docs/spec/api-freeze.md`. Pilot bundles are verified by `cargo xtask package` (`xtask/src/packaging.rs`, `REQ-QAL-026`) per `docs/spec/packaging.md`; the pilot environment and rollback drill are `cargo xtask pilot` (`xtask/src/pilot.rs`, `REQ-QAL-024`/`REQ-QAL-025`).
- Deprecation: ≥1 minor release with changelog notice plus `#[deprecated]` / schema `deprecated:` annotation; removal only at a major or ABI-version bump.

### 6.5 Changelog and Commits
- Root `CHANGELOG.md`, Keep-a-Changelog format, updated in the same PR as any user-visible change.
- Commits follow Conventional Commits (`feat(core): ...`), scope = crate or area name; release notes are generated from them.

---

## 7. Governance

### 7.1 Ownership
| Role | Subsystems | CODEOWNERS paths |
|---|---|---|
| E1 | Runtime core, epochs, precommit, Windows port, trace/RPC runtime | `crates/drm-core`, `crates/drm-ffi`, `crates/drm-trace`, `crates/drm-rpc` |
| E2 | Toolchain, schema grammar, codegen, verify, spatial compiler, architecture standards | `crates/drm-workspace`, `crates/drm-spatial`, `docs/architecture.md`, `docs/spatial_architecture.md`, `docs/spec/*`, `codebase.md`, `work-plan.md` |
| E3 | Boundary router, transports, serial/embedded integration | `crates/drm-router` |
| E4 | Bindings, CI, fuzz/property/sanitizer infrastructure, benchmarks, frontend build | `bindings/*`, `tests/*`, `examples/*`, `.github/`, `xtask`, `apps/studio` |

Rotating test lead per wave owns the exit gate (work-plan). Two approvals required for `drm-core` and `drm-workspace` changes.

### 7.2 Licensing and Security
- Dual license: `MIT OR Apache-2.0`, matching the Rust ecosystem convention; `deny.toml` allow-list enforces third-party compatibility (MIT, Apache-2.0, Apache-2.0 WITH LLVM-exception, BSD-2-Clause, BSD-3-Clause, ISC, Zlib, Unicode-3.0) — keep `deny.toml` and this list in lockstep.
- Vulnerability reports follow `SECURITY.md`; advisory scanning runs within `audit.yml` (nightly + release).
