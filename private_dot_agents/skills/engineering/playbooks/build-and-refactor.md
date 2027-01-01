# Design, Refactor, and Implementation

## Design

Stay read-only unless implementation is also requested.

- **Decision standard**: choose the simplest boundary that satisfies hard constraints and invariants; prefer subtraction over new abstractions, config knobs, or dependencies. Treat user-suggested mechanisms as hypotheses unless explicitly required as constraints.
- **Evidence**: inspect existing seams, data ownership, and failure history first. When a consequential choice hinges on an uncertain runtime, API, or performance property, test it with a cheap, safe disposable probe before locking the design.
- **Behavior, failure paths, observability**: define one clear owner per state or resource, nominal inputs and outputs, degraded and partial-failure behavior (fail-closed on security, explicit recovery or clean error on operational faults), and how operators or callers observe health and failures.
- **Verification**: state concrete acceptance checks and falsifiable invariants that an implementer or reviewer can test directly.

## Behavior-preserving refactor

- **Decision standard**: achieve net structural simplification (fewer moving parts, clearer ownership, less duplication) while keeping externally observable behavior invariant. Never smuggle behavioral changes into a refactor.
- **Evidence**: enumerate public entry points, callers, serialization formats, and side-effect ordering before editing; add a targeted characterization check first when coverage around subtle behavior is thin and execution is permitted.
- **Behavior, failure paths, observability**: preserve nominal outputs, edge-case handling, error types and exit codes, cleanup guarantees, and user- or operator-facing logs and metrics.
- **Verification**: run targeted checks across touched contracts and error paths (or trace caller equivalence statically when gates run centrally) to confirm behavior did not drift.

## Implementation

- **Decision standard**: deliver the requested outcome completely at the right boundary—never substitute an easier outcome, leave silent stubs, or add speculative hooks for unrequested future needs.
- **Evidence**: verify library and API contracts, repo conventions, and data shapes in code (or with a quick safe probe) rather than guessing; reuse existing mechanisms before introducing new ones.
- **Behavior, failure paths, observability**: implement nominal behavior alongside boundary inputs, explicit failure handling (timeouts, missing optional resources, permission errors, rollback and cleanup), and concise diagnostics that aid debugging without leaking sensitive data.
- **Verification**: run targeted tests or runtime checks proportional to changed behavior and failure paths, respecting caller scope when an orchestrator runs repository-wide gates centrally.
