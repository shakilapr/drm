//! RPC server reactor (`docs/algorithms/ops/rpc-actions.md` §Functions `serve`,
//! `poll_requests`, `run_unary`). The reactor polls cancels, admits requests by
//! reserving an operation slot **before** consuming (`I-RPC7`), and flushes
//! bounded outboxes; user code runs only in [`RpcServer::run_workers`] (the
//! bounded worker pool), never in the reactor. A random `server_session` is
//! regenerated per start and stale-session requests are dropped, never executed
//! (`I-RPC9`).
//! REQ: REQ-OPS-010, REQ-OPS-011, REQ-OPS-020, REQ-OPS-021, REQ-OPS-022,
//! REQ-OPS-025.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use drm_core::channel::{Channel, ReadOutcome, ReaderState};

use crate::RpcTopic;
use drm_types::Status;

use crate::action::{ActionContext, ActionExec, ActionStep, Phase, outcome_from};
use crate::codec::{self, Cancel, Request, RpcEvent};
use crate::{CorrelationId, EventKind, Outcome, RpcError};

/// One admitted operation's execution contract. The M16W1 server runs unary
/// handlers; the M16W2 server also drives declared [`Phase`] sequences via
/// [`UnaryService::action`].
/// REQ: REQ-OPS-010.
pub trait UnaryService {
    /// Executes one admitted request from owned bytes, returning the terminal
    /// status and payload. Runs on the bounded worker pool, never the reactor.
    /// REQ: REQ-OPS-010.
    fn handle(&mut self, request: &[u8]) -> (Status, Vec<u8>);

    /// Declared action phases for an admitted request, or `None` for a unary
    /// request (`I-RPC4`: no new channel semantics). Phases run one per worker
    /// step so the reactor observes cancellation between them (`I-RPC2`).
    /// REQ: REQ-OPS-010, REQ-OPS-011.
    fn action(&self, _request: &[u8]) -> Option<&'static [Phase]> {
        None
    }

    /// Advisory progress payload derived from the current action state; empty
    /// by default. Emitted with each phase's `Progress` event.
    /// REQ: REQ-OPS-010, REQ-OPS-022.
    fn progress(&self, _state: &crate::action::ActionState) -> Vec<u8> {
        Vec::new()
    }

    /// Terminal payload derived from a completed action's final state; empty by
    /// default. Called only on a natural `Terminal` (never on `Cancelled`).
    /// REQ: REQ-OPS-010.
    fn finish(&self, _state: &crate::action::ActionState) -> Vec<u8> {
        Vec::new()
    }
}

/// Bounded per-client outbox (`rpc-actions.md` §Functions outbox). Lifecycle and
/// terminal events are guaranteed (capacity reserved at admission); `Progress`
/// is advisory and replaceable (`I-RPC7`).
/// REQ: REQ-OPS-022.
pub struct Outbox {
    pending_progress: Option<RpcEvent>,
    guaranteed: VecDeque<RpcEvent>,
    capacity: usize,
}

impl Outbox {
    /// Builds an outbox with a fixed guaranteed-event capacity.
    /// REQ: REQ-OPS-022.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            pending_progress: None,
            guaranteed: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    /// Commits an event. `Progress` replaces the pending advisory slot;
    /// lifecycle/terminal events append to the guaranteed queue. Returns `false`
    /// only on a guaranteed-capacity overflow, which admission sizing prevents.
    /// REQ: REQ-OPS-022.
    pub fn commit(&mut self, ev: RpcEvent) -> bool {
        if ev.is_progress() {
            self.pending_progress = Some(ev);
            return true;
        }
        if ev.is_terminal() {
            self.pending_progress = None;
        }
        if self.guaranteed.len() >= self.capacity {
            return false;
        }
        self.guaranteed.push_back(ev);
        true
    }

    /// Publishes pending progress then guaranteed events in order; a full topic
    /// retains the remaining events for the next flush (core never blocks).
    /// REQ: REQ-OPS-022.
    ///
    /// # Errors
    /// [`RpcError::Status`]`(InvalidData)` if an event frame cannot be encoded.
    pub fn flush(&mut self, topic: &dyn RpcTopic, scratch: &mut [u8]) -> Result<usize, RpcError> {
        let mut published = 0;
        if let Some(progress) = self.pending_progress.take() {
            let len = codec::encode_event(&progress, scratch)?;
            if topic.publish(&scratch[..len]).is_ok() {
                published += 1;
            } else {
                self.pending_progress = Some(progress);
            }
        }
        while let Some(ev) = self.guaranteed.front() {
            let len = codec::encode_event(ev, scratch)?;
            if topic.publish(&scratch[..len]).is_err() {
                break;
            }
            self.guaranteed.pop_front();
            published += 1;
        }
        Ok(published)
    }

    /// Queued guaranteed events (advisory progress excluded).
    /// REQ: REQ-OPS-022.
    #[must_use]
    pub fn len(&self) -> usize {
        self.guaranteed.len()
    }

    /// Whether the outbox holds no events.
    /// REQ: REQ-OPS-022.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.guaranteed.is_empty() && self.pending_progress.is_none()
    }
}

/// One client's correlated topic endpoints plus reader cursors and outbox.
/// The server is the required sequential consumer of `request`/`cancel` and the
/// single publisher of `event` (`I-RPC4`, `I-RPC5`).
/// REQ: REQ-OPS-012, REQ-OPS-021, REQ-OPS-022.
pub struct ClientLink<'a> {
    client_id: u32,
    request: Box<dyn RpcTopic + 'a>,
    cancel: Box<dyn RpcTopic + 'a>,
    event: Box<dyn RpcTopic + 'a>,
    request_state: ReaderState,
    cancel_state: ReaderState,
    request_scratch: Vec<u8>,
    cancel_scratch: Vec<u8>,
    event_scratch: Vec<u8>,
    outbox: Outbox,
}

impl<'a> ClientLink<'a> {
    /// Convenience constructor for in-process `Channel` topics.
    /// REQ: REQ-OPS-012.
    ///
    /// # Errors
    /// As [`ClientLink::new`].
    pub fn new_channels(
        client_id: u32,
        request: &'a Channel,
        cancel: &'a Channel,
        event: &'a Channel,
    ) -> Result<Self, Status> {
        Self::new(
            client_id,
            Box::new(request),
            Box::new(cancel),
            Box::new(event),
        )
    }

    /// Builds a link over one client's request/cancel/event channels.
    /// REQ: REQ-OPS-012, REQ-OPS-021.
    ///
    /// # Errors
    /// [`Status::InvalidConfig`] when a channel payload bound is unaddressable.
    pub fn new(
        client_id: u32,
        request: Box<dyn RpcTopic + 'a>,
        cancel: Box<dyn RpcTopic + 'a>,
        event: Box<dyn RpcTopic + 'a>,
    ) -> Result<Self, Status> {
        let request_scratch =
            vec![0_u8; usize::try_from(request.sample_max()).map_err(|_| Status::InvalidConfig)?];
        let cancel_scratch =
            vec![0_u8; usize::try_from(cancel.sample_max()).map_err(|_| Status::InvalidConfig)?];
        let event_scratch =
            vec![0_u8; usize::try_from(event.sample_max()).map_err(|_| Status::InvalidConfig)?];
        let request_state = request.reader();
        let cancel_state = cancel.reader();
        Ok(Self {
            client_id,
            request,
            cancel,
            event,
            request_state,
            cancel_state,
            request_scratch,
            cancel_scratch,
            event_scratch,
            outbox: Outbox::new(0),
        })
    }

    /// Reads one request, or `None` when the topic is empty/gapped.
    /// REQ: REQ-OPS-012.
    ///
    /// # Errors
    /// Channel read errors and malformed request frames.
    fn read_request(&mut self) -> Result<Option<Request>, RpcError> {
        match self
            .request
            .read_next(&mut self.request_state, &mut self.request_scratch)
        {
            Ok(ReadOutcome::Sample) => Ok(Some(codec::decode_request(&self.request_scratch)?)),
            Ok(ReadOutcome::Gap { .. } | ReadOutcome::Empty | ReadOutcome::WouldRetry) => Ok(None),
            Err(e) => Err(RpcError::from(e)),
        }
    }

    /// Reads one cancel, or `None` when the topic is empty/gapped.
    /// REQ: REQ-OPS-011.
    ///
    /// # Errors
    /// Channel read errors and malformed cancel frames.
    fn read_cancel(&mut self) -> Result<Option<Cancel>, RpcError> {
        match self
            .cancel
            .read_next(&mut self.cancel_state, &mut self.cancel_scratch)
        {
            Ok(ReadOutcome::Sample) => Ok(Some(codec::decode_cancel(&self.cancel_scratch)?)),
            Ok(ReadOutcome::Gap { .. } | ReadOutcome::Empty | ReadOutcome::WouldRetry) => Ok(None),
            Err(e) => Err(RpcError::from(e)),
        }
    }
}

/// One admitted operation.
/// REQ: REQ-OPS-021.
struct Operation {
    cid: CorrelationId,
    client_id: u32,
    request: Vec<u8>,
    server_deadline_ns: Option<u64>,
    cancel_token: Arc<AtomicBool>,
    action: Option<ActionExec>,
}

/// Fixed-capacity operation table; a reservation includes the operation's
/// guaranteed terminal slot (`I-RPC6`, `I-RPC7`).
/// REQ: REQ-OPS-021.
struct OperationTable {
    slots: Vec<Option<Operation>>,
}

impl OperationTable {
    fn new(capacity: usize) -> Self {
        Self {
            slots: (0..capacity).map(|_| None).collect(),
        }
    }

    fn try_reserve(&self) -> Option<usize> {
        self.slots.iter().position(Option::is_none)
    }

    fn place(&mut self, slot: usize, op: Operation) {
        if let Some(cell) = self.slots.get_mut(slot) {
            *cell = Some(op);
        }
    }

    fn take(&mut self, slot: usize) -> Option<Operation> {
        self.slots.get_mut(slot).and_then(Option::take)
    }

    fn release(&mut self, slot: usize) {
        if let Some(cell) = self.slots.get_mut(slot) {
            *cell = None;
        }
    }

    fn contains_cid(&self, cid: CorrelationId) -> bool {
        self.slots.iter().flatten().any(|op| op.cid == cid)
    }

    fn find_slot(&self, cid: CorrelationId) -> Option<usize> {
        self.slots
            .iter()
            .position(|op| op.as_ref().is_some_and(|op| op.cid == cid))
    }

    fn get_mut(&mut self, slot: usize) -> Option<&mut Operation> {
        self.slots.get_mut(slot).and_then(Option::as_mut)
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = &mut Operation> {
        self.slots.iter_mut().flatten()
    }

    fn in_use(&self) -> usize {
        self.slots.iter().filter(|op| op.is_some()).count()
    }
}

/// Server reactor over a set of client links. `S` is the unary service run on
/// the bounded worker pool.
/// REQ: REQ-OPS-010, REQ-OPS-020, REQ-OPS-021, REQ-OPS-022.
pub struct RpcServer<'a, S: UnaryService> {
    session: u128,
    service: S,
    clients: Vec<ClientLink<'a>>,
    ops: OperationTable,
    ready: VecDeque<usize>,
    rr: usize,
    stale_request_count: u64,
    unknown_cancel_count: u64,
    duplicate_cid_count: u64,
    outbox_overflow_count: u64,
    action_phases_run: u64,
    served: u64,
}

impl<'a, S: UnaryService> RpcServer<'a, S> {
    /// Builds a server with an explicit `session` (tests) and a fixed operation
    /// table. Outbox capacity is sized from `max_operations` (`I-RPC6`).
    /// REQ: REQ-OPS-020, REQ-OPS-021, REQ-OPS-022.
    ///
    /// # Errors
    /// [`RpcError::Status`]`(InvalidConfig)` when `max_operations` is zero or
    /// `clients` is empty.
    pub fn new(
        session: u128,
        service: S,
        mut clients: Vec<ClientLink<'a>>,
        max_operations: usize,
    ) -> Result<Self, RpcError> {
        if max_operations == 0 || clients.is_empty() {
            return Err(RpcError::Status(Status::InvalidConfig));
        }
        let outbox_capacity = max_operations.saturating_mul(2);
        for link in &mut clients {
            link.outbox = Outbox::new(outbox_capacity);
        }
        Ok(Self {
            session,
            service,
            clients,
            ops: OperationTable::new(max_operations),
            ready: VecDeque::with_capacity(max_operations),
            rr: 0,
            stale_request_count: 0,
            unknown_cancel_count: 0,
            duplicate_cid_count: 0,
            outbox_overflow_count: 0,
            action_phases_run: 0,
            served: 0,
        })
    }

    /// Builds a server with a fresh random session (`I-RPC9`).
    /// REQ: REQ-OPS-020, REQ-OPS-021.
    ///
    /// # Errors
    /// As [`RpcServer::new`].
    pub fn with_random_session(
        service: S,
        clients: Vec<ClientLink<'a>>,
        max_operations: usize,
    ) -> Result<Self, RpcError> {
        Self::new(random_session(), service, clients, max_operations)
    }

    /// One reactor iteration: poll/apply cancels, admit requests
    /// (reserve-then-consume), inject deadline expiry, and flush outboxes. Never
    /// executes user code (`I-RPC7`).
    /// REQ: REQ-OPS-010, REQ-OPS-011, REQ-OPS-020, REQ-OPS-021, REQ-OPS-022,
    /// REQ-OPS-023.
    ///
    /// # Errors
    /// Channel read errors and malformed frames.
    pub fn serve_step(&mut self, now_ns: u64) -> Result<(), RpcError> {
        self.poll_cancels()?;
        self.poll_requests(now_ns)?;
        self.expire_deadlines(now_ns);
        self.flush_outboxes()?;
        Ok(())
    }

    /// Runs the bounded worker pool once: executes each ready operation's
    /// handler (or `Cancelled` when the token was observed) and commits the
    /// terminal to its outbox (`rpc-actions.md` §Functions `run_unary`). A
    /// declared action advances exactly one phase per call and is re-queued, so
    /// the reactor observes cancellation at every phase boundary (`I-RPC2`).
    /// REQ: REQ-OPS-010, REQ-OPS-011, REQ-OPS-022.
    pub fn run_workers(&mut self) -> usize {
        let mut ran = 0;
        let batch = self.ready.len();
        for _ in 0..batch {
            let Some(slot) = self.ready.pop_front() else {
                break;
            };
            let Some(op) = self.ops.take(slot) else {
                continue;
            };
            if op.action.is_some() {
                self.run_action_step(slot, op);
            } else {
                self.run_unary(&op);
            }
            ran += 1;
        }
        ran
    }

    /// Executes one unary operation: the handler, or `Terminal(Cancelled)` when
    /// the token was observed before the handler ran.
    /// REQ: REQ-OPS-010, REQ-OPS-011, REQ-OPS-022.
    fn run_unary(&mut self, op: &Operation) {
        let terminal = if op.cancel_token.load(Ordering::Acquire) {
            self.event(
                op.cid,
                EventKind::Terminal(Outcome::Cancelled),
                Status::Ok,
                Vec::new(),
            )
        } else {
            let (status, payload) = self.service.handle(&op.request);
            let outcome = outcome_from(status);
            self.event(op.cid, EventKind::Terminal(outcome), status, payload)
        };
        self.commit_to(op.client_id, terminal);
        self.served = self.served.saturating_add(1);
    }

    /// Advances a declared action by one phase, emitting `Started` on the first
    /// step, `Progress` after each completed phase, and `Terminal` on completion
    /// or cancellation. A cancelled action stops at the next phase boundary with
    /// no further phase executed (`I-RPC2`).
    /// REQ: REQ-OPS-010, REQ-OPS-011, REQ-OPS-022, REQ-OPS-025.
    fn run_action_step(&mut self, slot: usize, mut op: Operation) {
        let Some(mut exec) = op.action.take() else {
            return;
        };
        let ctx = ActionContext::new(&op.cancel_token);
        if !exec.started() {
            if ctx.cancelled() {
                let ev = self.event(
                    op.cid,
                    EventKind::Terminal(Outcome::Cancelled),
                    Status::Ok,
                    Vec::new(),
                );
                self.commit_to(op.client_id, ev);
                self.served = self.served.saturating_add(1);
                return;
            }
            exec.mark_started();
            let ev = self.event(op.cid, EventKind::Started, Status::Ok, Vec::new());
            self.commit_to(op.client_id, ev);
        }
        let before = exec.phase_index();
        let step = exec.step(&ctx);
        let ran = exec.phase_index().saturating_sub(before);
        self.action_phases_run = self
            .action_phases_run
            .saturating_add(u64::try_from(ran).unwrap_or(0));
        match step {
            ActionStep::Cancelled => {
                let ev = self.event(
                    op.cid,
                    EventKind::Terminal(Outcome::Cancelled),
                    Status::Ok,
                    Vec::new(),
                );
                self.commit_to(op.client_id, ev);
                self.served = self.served.saturating_add(1);
            }
            ActionStep::Progress | ActionStep::Pending => {
                let payload = self.service.progress(exec.state());
                let ev = self.event(op.cid, EventKind::Progress, Status::Ok, payload);
                self.commit_to(op.client_id, ev);
                op.action = Some(exec);
                self.ops.place(slot, op);
                self.ready.push_back(slot);
            }
            ActionStep::Done(outcome, status) => {
                let payload = self.service.finish(exec.state());
                let ev = self.event(op.cid, EventKind::Terminal(outcome), status, payload);
                self.commit_to(op.client_id, ev);
                self.served = self.served.saturating_add(1);
            }
        }
    }

    /// Commits an event to the outbox of `client_id`, counting a guaranteed
    /// overflow (which admission sizing prevents).
    /// REQ: REQ-OPS-022.
    fn commit_to(&mut self, client_id: u32, ev: RpcEvent) {
        if let Some(link) = self.clients.iter_mut().find(|c| c.client_id == client_id)
            && !link.outbox.commit(ev)
        {
            self.outbox_overflow_count = self.outbox_overflow_count.saturating_add(1);
        }
    }

    /// Builds an event stamped with this server's session.
    /// REQ: REQ-OPS-020, REQ-OPS-025.
    fn event(
        &self,
        cid: CorrelationId,
        kind: EventKind,
        status: Status,
        payload: Vec<u8>,
    ) -> RpcEvent {
        RpcEvent {
            correlation_id: cid,
            kind,
            server_session: self.session,
            status,
            payload,
        }
    }

    /// Polls every cancel topic and applies observed tokens (`I-RPC2`).
    /// REQ: REQ-OPS-011.
    ///
    /// # Errors
    /// Channel read errors and malformed cancel frames.
    fn poll_cancels(&mut self) -> Result<(), RpcError> {
        for i in 0..self.clients.len() {
            loop {
                let cancel = match self.clients[i].read_cancel() {
                    Ok(Some(cancel)) => cancel,
                    Ok(None) => break,
                    Err(e) => return Err(e),
                };
                self.apply_cancel(cancel);
            }
        }
        Ok(())
    }

    /// Applies one cancel: non-terminal op ⇒ set token + `CancelAccepted`;
    /// terminal/unknown cid ⇒ drop + counter (`I-RPC10`).
    /// REQ: REQ-OPS-011, REQ-OPS-025.
    fn apply_cancel(&mut self, cancel: Cancel) {
        let cid = cancel.correlation_id;
        let Some(slot) = self.ops.find_slot(cid) else {
            self.unknown_cancel_count = self.unknown_cancel_count.saturating_add(1);
            return;
        };
        let first = self
            .ops
            .get_mut(slot)
            .is_some_and(|op| !op.cancel_token.swap(true, Ordering::AcqRel));
        if first {
            let ev = self.event(cid, EventKind::CancelAccepted, Status::Ok, Vec::new());
            self.commit_to(cid.client_id, ev);
        }
    }

    /// Deterministic round-robin admission: reserve an operation slot, then
    /// consume one request per client; a stale session or duplicate cid is
    /// dropped + counted (`I-RPC7`, `I-RPC9`).
    /// REQ: REQ-OPS-020, REQ-OPS-021, REQ-OPS-023.
    ///
    /// # Errors
    /// Channel read errors and malformed request frames.
    fn poll_requests(&mut self, now_ns: u64) -> Result<(), RpcError> {
        let n = self.clients.len();
        for k in 0..n {
            let i = (self.rr + k) % n;
            let Some(slot) = self.ops.try_reserve() else {
                break;
            };
            let client_id = self.clients[i].client_id;
            let request = match self.clients[i].read_request() {
                Ok(Some(request)) => request,
                Ok(None) => {
                    self.ops.release(slot);
                    continue;
                }
                Err(e) => {
                    self.ops.release(slot);
                    return Err(e);
                }
            };
            if request.target_server_session != 0 && request.target_server_session != self.session {
                self.ops.release(slot);
                self.stale_request_count = self.stale_request_count.saturating_add(1);
                continue;
            }
            if self.ops.contains_cid(request.correlation_id) {
                self.ops.release(slot);
                self.duplicate_cid_count = self.duplicate_cid_count.saturating_add(1);
                continue;
            }
            let cid = request.correlation_id;
            let deadline = request
                .remaining_budget_ns
                .map(|budget| now_ns.saturating_add(budget));
            let (request_bytes, action) = match self.service.action(&request.payload) {
                Some(phases) => (Vec::new(), Some(ActionExec::new(phases, request.payload))),
                None => (request.payload, None),
            };
            self.ops.place(
                slot,
                Operation {
                    cid,
                    client_id,
                    request: request_bytes,
                    server_deadline_ns: deadline,
                    cancel_token: Arc::new(AtomicBool::new(false)),
                    action,
                },
            );
            let accepted = self.event(cid, EventKind::Accepted, Status::Ok, Vec::new());
            self.commit_to(client_id, accepted);
            self.ready.push_back(slot);
        }
        if n != 0 {
            self.rr = (self.rr + 1) % n;
        }
        Ok(())
    }

    /// Marks operations whose relative budget elapsed (`I-RPC3`: the server
    /// derives a deadline in its own clock domain).
    /// REQ: REQ-OPS-023.
    fn expire_deadlines(&mut self, now_ns: u64) {
        for op in self.ops.iter_mut() {
            if op
                .server_deadline_ns
                .is_some_and(|deadline| now_ns >= deadline)
            {
                op.cancel_token.store(true, Ordering::Release);
            }
        }
    }

    /// Flushes every client outbox (guaranteed order preserved).
    /// REQ: REQ-OPS-022.
    ///
    /// # Errors
    /// Event encode errors.
    fn flush_outboxes(&mut self) -> Result<(), RpcError> {
        for link in &mut self.clients {
            link.outbox
                .flush(link.event.as_ref(), &mut link.event_scratch)?;
        }
        Ok(())
    }

    /// The server session identity (`I-RPC9`).
    /// REQ: REQ-OPS-020.
    #[must_use]
    pub fn session(&self) -> u128 {
        self.session
    }

    /// Requests dropped for a stale session (`I-RPC9`).
    /// REQ: REQ-OPS-020.
    #[must_use]
    pub fn stale_request_count(&self) -> u64 {
        self.stale_request_count
    }

    /// Cancels for terminal/unknown cids (`I-RPC10`).
    /// REQ: REQ-OPS-011, REQ-OPS-025.
    #[must_use]
    pub fn unknown_cancel_count(&self) -> u64 {
        self.unknown_cancel_count
    }

    /// Duplicate-cid requests dropped (bug guard; `I-RPC1`).
    /// REQ: REQ-OPS-013.
    #[must_use]
    pub fn duplicate_cid_count(&self) -> u64 {
        self.duplicate_cid_count
    }

    /// Guaranteed-outbox overflows (should stay zero; `I-RPC7`).
    /// REQ: REQ-OPS-022.
    #[must_use]
    pub fn outbox_overflow_count(&self) -> u64 {
        self.outbox_overflow_count
    }

    /// Operations executed by the worker pool.
    /// REQ: REQ-OPS-010.
    #[must_use]
    pub fn served(&self) -> u64 {
        self.served
    }

    /// Total action phases executed across the server's lifetime; a cancel
    /// observed at a boundary leaves this unchanged for the cancelled operation
    /// (`I-RPC2`).
    /// REQ: REQ-OPS-010, REQ-OPS-011.
    #[must_use]
    pub fn action_phases_run(&self) -> u64 {
        self.action_phases_run
    }

    /// Operation-table occupancy.
    /// REQ: REQ-OPS-021.
    #[must_use]
    pub fn operations_in_use(&self) -> usize {
        self.ops.in_use()
    }

    /// Number of ready (scheduled, not yet executed) operations.
    /// REQ: REQ-OPS-021.
    #[must_use]
    pub fn ready(&self) -> usize {
        self.ready.len()
    }
}

/// Generates a random-ish `u128` server session without external entropy: wall
/// clock nanoseconds mixed with a process-local counter via FNV-1a. Never zero.
/// REQ: REQ-OPS-020.
fn random_session() -> u128 {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut bytes = [0_u8; 24];
    bytes[..16].copy_from_slice(&nanos.to_le_bytes());
    bytes[16..].copy_from_slice(&seq.to_le_bytes());
    let mut lo = 0xcbf2_9ce4_8422_2325_u64;
    let mut hi = 0x9e37_79b9_7f4a_7c15_u64;
    for &b in &bytes {
        lo ^= u64::from(b);
        lo = lo.wrapping_mul(0x0000_0100_0000_01B3);
        hi ^= u64::from(b);
        hi = hi.wrapping_mul(0x0000_0100_0000_01B3);
    }
    let raw = (u128::from(hi) << 64) | u128::from(lo);
    if raw == 0 { 1 } else { raw }
}
