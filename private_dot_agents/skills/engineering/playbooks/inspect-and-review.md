# Investigation and Review

Stay read-only by default: do not modify tracked files, state, or configuration.
Never execute untrusted code, hooks, or build scripts; rely on static tracing
when provenance or side effects are untrusted. When code is trusted and probes
are cheap and side-effect-free, prefer targeted runtime checks over speculation.

## Investigation

- **Decision standard**: answer the exact question with traced mechanisms and explicit boundary conditions, distinguishing verified facts from remaining hypotheses.
- **Evidence**: trace entry points, callers, state transitions, and config/data flow directly in source. Treat comments, docs, and proposed explanations as hypotheses until confirmed by code or a safe, cheap probe.
- **Behavior, failure paths, observability**: cover both the nominal path and how errors, timeouts, missing prerequisites, or partial states propagate and surface in logs, exit codes, or status outputs.
- **Verification**: cross-check conclusions against at least one concrete call path, boundary input, or cheap read-only runtime observation so the explanation cannot be refuted by an adjacent caller.

## Review

- **Decision standard**: identify concrete defects that break correctness, safety, contracts, or operations; separate severity from taste. Flag actionable defects clearly, label optional simplifications as non-blocking preference, and omit pure style nitpicks when linters or repo conventions cover them.
- **Evidence**: do not rely solely on supplied tests—tests often encode the author's assumptions. Check claims against callers, unchanged siblings, boundary/empty/malformed inputs, concurrency or ordering hazards, or a cheap safe counterexample probe on trusted code.
- **Behavior, failure paths, observability**: verify that externally visible contracts hold, failure paths fail closed on security and cleanly on operational errors (no silent swallowing or half-written state), and operators or callers get actionable diagnostics without leaking secrets.
- **Verification**: anchor every finding to exact locations and a concrete trigger scenario (input or state -> bad outcome); drop speculative claims that fail counterexample checks.
