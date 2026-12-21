# 0010 — Action phase progress retry

Status: accepted
REQ: REQ-OPS-010, REQ-OPS-022

## Context

An action phase is a declared step with a single completion status. Action
bridges must forward streaming progress (ROS action feedback) while an action
is still running, without knowing ahead of time how many feedback messages
will arrive. Declaring a fixed number of phases cannot represent arbitrary
streaming feedback, and emitting progress only after a phase completes delays
feedback until the work is done.

## Alternatives considered

1. **Fixed phase budget with progress per completed phase** — simple, but caps
   feedback count and folds feedback into completion; rejected.
2. **Separate progress API on `ActionState`** — would let a phase publish from
   inside the phase, but requires an outbox handle in `ActionState`, breaking
   its owned, reactor-agnostic shape; rejected.
3. **Reserved `Status::Retry` as deferred progress** — a phase returns
   `Status::Retry` after updating its working state. The reactor emits that
   state as an advisory `Progress` event and re-invokes the same phase on a
   later worker step; `phase_index` advances only on a non-retry status.
   Selected: no new API surface, preserves ownership and cancellation at
   phase boundaries.

## Decision

`ActionExec::step` maps a phase's `Status::Retry` to `ActionStep::Pending`.
The server commits `Progress` with `service.progress(state)` and re-queues the
operation without advancing `next_phase`. Cancellation is checked before the
phase and after its return, as for other statuses. `action_phases_run` counts
completed (non-retry) phases only.

## Consequences

- C ABI phase callbacks may return `DRM_ERR_RETRY` to stream progress; the
  same phase runs again.
- Progress remains advisory and coalescible (`I-RPC7`); a retry may be
  observed as a repeated or dropped progress by clients while terminal and
  lifecycle ordering are unchanged.
- Unary services are unaffected.
