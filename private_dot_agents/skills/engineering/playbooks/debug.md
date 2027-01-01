# Debug

## Decision standard

Explain the failure through a verified causal chain and fix the root cause at
the owning boundary—never mask symptoms by weakening assertions, swallowing
errors, adding blind retries, or substituting an easier outcome.

## Evidence and isolation

- Capture the exact failure signal first (error output, stack trace, state diff, or failing input). Do not execute untrusted code or destructive reproducers.
- Treat proposed causes—including the user's or your first guess—as hypotheses. Design the cheapest safe experiment or minimal reproducer that falsifies competing hypotheses before editing production code.
- Check recent diffs, boundary assumptions, and invariant mismatches between producer and consumer.

## Fix: behavior, failure paths, observability

- Restore intended behavior with the smallest coherent change; prefer deleting broken indirection or special cases over layering guards.
- Audit sibling call sites and failure paths (cleanup, rollback, timeout, partial write, invalid input) for the same defect class.
- Ensure the failure surface emits clear, actionable error context or metrics so future faults diagnose immediately without noisy debug leftovers.

## Verification

- Confirm the reproducer fails (or the defect is demonstrated) before the fix and passes after, unless an orchestrator runs execution gates centrally.
- Check adjacent normal and error paths to ensure the fix introduces no regression, then remove temporary probes.
