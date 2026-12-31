//! One engine command-callback loan before HTTP context issuance.
use super::*;
use crate::request_context::{CommandEntryError, Context, Operation, Policy, Scope};

pub(super) struct Entry {
    command: CommandId,
    resources: crate::resource_ids::ResourceIds,
    state: State,
    /// This entry's own caller-wait receipt, if it has one.
    receipt: Option<u64>,
}

/// The caller's remaining wait for the current command, as observed from its
/// genuine entry callback. Observation only: it grants no send, completion or
/// retry right, and nothing renews it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandWait {
    /// Whole milliseconds left (floored), always at least 1.
    Remaining(u32),
    /// The caller's deadline has passed, or is less than 1 ms away.
    Expired,
}

/// The stamp count at which expired, uncarried stamps are dropped. Not a hard
/// cap: unexpired waits a venue never answers stay until they expire.
const WAIT_STAMPS: usize = 4096;

/// The SDK's documented default caller wait, used when the host sends none.
pub const DEFAULT_COMMAND_WAIT_MS: u32 = 120_000;
/// How many orders `DEFAULT_COMMAND_WAIT_MS` covers, and what each further one adds: a venue
/// with no batch call sends them one at a time. `commandWaitMs` in the WASM host is the
/// same rule for its own timer; `hostcommandtimeout.test.mjs` pins the two.
pub const COMMAND_WAIT_ORDERS: u32 = 32;
pub const COMMAND_WAIT_PER_ORDER_MS: u32 = 2_000;
/// The host's own bound on a caller wait.
pub const MAX_COMMAND_WAIT_MS: u32 = 2_147_483_647;

/// The default caller wait for `command`, by how many orders it places.
pub(super) fn default_wait(command: &Command) -> u32 {
    let orders = match command {
        Command::PlaceOrders { orders, .. } => u32::try_from(orders.len()).unwrap_or(u32::MAX),
        _ => 0,
    };
    orders
        .saturating_sub(COMMAND_WAIT_ORDERS)
        .saturating_mul(COMMAND_WAIT_PER_ORDER_MS)
        .saturating_add(DEFAULT_COMMAND_WAIT_MS)
        .min(MAX_COMMAND_WAIT_MS)
}

/// Absolute caller deadlines by command, each tied to the receipt that set it.
/// A held or deferred command's stamp leaves only with its own terminal, so it
/// still reads `Expired`. Past capacity, expired stamps nothing carries are
/// dropped: a venue that never answers cannot grow this without bound.
#[derive(Default)]
pub(super) struct Waits {
    /// (command, receipt, deadline); few live at once, so a scan is cheapest.
    stamps: Vec<(CommandId, u64, f64)>,
    receipts: u64,
    /// The exact receipt the current dispatch carries into its entry: an
    /// external receipt, or the one a held or deferred command arrived with.
    pending: Option<(CommandId, Option<u64>)>,
    /// Receipts of a released batch whose dispatch has not begun yet.
    batched: Vec<u64>,
}

impl Waits {
    /// Stamp one external receipt unless its command already has a live one;
    /// a duplicate never replaces it and gets no stamp of its own.
    /// An exhausted receipt sequence never wraps: the receipt goes unstamped.
    pub(super) fn receive(&mut self, command: CommandId, deadline: Option<f64>) {
        let own = if self.stamp(command).is_some() {
            None
        } else if let Some((deadline, receipt)) = deadline.zip(self.receipts.checked_add(1)) {
            self.receipts = receipt;
            self.stamps.push((command, receipt, deadline));
            Some(receipt)
        } else {
            None
        };
        self.pending = Some((command, own));
    }

    pub(super) fn end_receipt(&mut self) {
        self.pending = None;
    }

    /// The receipt `command` carries in the current dispatch; never inferred
    /// from another receipt's live stamp for the same id.
    fn entry_receipt(&self, command: CommandId) -> Option<u64> {
        match self.pending {
            Some((pending, own)) if pending == command => own,
            _ => None,
        }
    }

    /// The receipt to keep with `command` while it is held or deferred.
    pub(super) fn receipt_of(&self, command: &Command) -> Option<u64> {
        command
            .completion_id()
            .and_then(|command| self.entry_receipt(command))
    }

    /// Dispatch a held or deferred command with the receipt it arrived with;
    /// returns the outer dispatch's provenance for the caller to restore.
    pub(super) fn carry(
        &mut self,
        pending: Option<(CommandId, Option<u64>)>,
    ) -> Option<(CommandId, Option<u64>)> {
        if let Some((_, Some(receipt))) = pending
            && let Some(index) = self.batched.iter().position(|held| *held == receipt)
        {
            self.batched.swap_remove(index);
        }
        std::mem::replace(&mut self.pending, pending)
    }

    /// A released batch's receipts stay carried until each one's dispatch.
    pub(super) fn batch(&mut self, receipt: Option<u64>) {
        self.batched.extend(receipt);
    }

    /// Remove `command`'s stamp at its terminal. Inside its entry only that
    /// entry's own receipt may be removed, so a duplicate cannot clear it.
    /// Outside an entry, a stamp a held or deferred command still carries is
    /// kept: that command has not run, so the terminal is another receipt's.
    fn finish(&mut self, command: CommandId, entry_receipt: Option<Option<u64>>, carried: bool) {
        let matches = self
            .stamp(command)
            .is_some_and(|(receipt, _)| match entry_receipt {
                Some(own) => own == Some(receipt),
                None => !carried,
            });
        if matches && let Some(index) = self.stamps.iter().position(|(held, ..)| *held == command) {
            self.stamps.swap_remove(index);
        }
    }

    /// `command`'s live (receipt, deadline).
    pub(super) fn stamp(&self, command: CommandId) -> Option<(u64, f64)> {
        self.stamps
            .iter()
            .find(|(held, ..)| *held == command)
            .map(|(_, receipt, deadline)| (*receipt, *deadline))
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.stamps.len()
    }

    #[cfg(test)]
    pub(super) fn exhaust_receipts(&mut self) {
        self.receipts = u64::MAX;
    }

    #[cfg(test)]
    pub(super) fn deadline(&self, command: CommandId) -> Option<f64> {
        self.stamp(command).map(|(_, at)| at)
    }
}

/// A finite caller deadline strictly after `now`.
pub(super) fn wait_deadline(now: f64, wait_ms: u32) -> Option<f64> {
    let deadline = now + f64::from(wait_ms);
    (now.is_finite() && deadline.is_finite() && deadline > now).then_some(deadline)
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Fresh,
    Bound,
    Legacy,
    Rejected,
    Spent,
}

impl<P> Io<P> {
    pub(super) fn command_entry_id(&self) -> Option<CommandId> {
        self.core.command_entry.as_ref().map(|entry| entry.command)
    }

    pub(super) fn fresh_command_entry(&self) -> bool {
        self.core.command_entry.as_ref().is_some_and(|entry| {
            entry.state == State::Fresh
                && entry.resources == self.core.next_id
                && self.core.http_delivery.is_none()
        })
    }

    pub(super) fn command_receipt(&self) -> Result<(u64, f64), crate::request_context::Error> {
        use crate::request_context::Error;
        let entry = self.core.command_entry.as_ref().ok_or(Error::Revoked)?;
        if self.core.http_delivery.is_some()
            || !matches!(entry.state, State::Fresh | State::Bound | State::Legacy)
        {
            return Err(Error::Revoked);
        }
        let (receipt, deadline) = self.core.command_waits.stamp(entry.command).ok_or({
            if self.core.command_waits.receipts == u64::MAX {
                Error::Capacity
            } else {
                Error::Revoked
            }
        })?;
        if entry.receipt != Some(receipt) {
            return Err(Error::Revoked);
        }
        Ok((receipt, deadline))
    }

    pub(super) fn begin_command_entry(&mut self, command: Option<CommandId>) {
        assert!(
            self.core.command_entry.is_none(),
            "nested native command entry"
        );
        self.core.command_entry = command.map(|command| Entry {
            command,
            resources: self.core.next_id,
            state: State::Fresh,
            receipt: self.core.command_waits.entry_receipt(command),
        });
    }

    #[inline]
    fn carries(&self, receipt: u64) -> bool {
        self.core_ref().carries(receipt)
    }

    /// Stamp one external receipt; past capacity, first drop expired stamps
    /// that no held or deferred command carries.
    pub(super) fn receive_command_wait(
        &mut self,
        command: CommandId,
        deadline: Option<f64>,
        now: f64,
    ) {
        if self.core.command_waits.stamps.len() >= WAIT_STAMPS {
            let mut index = 0;
            while let Some(&(_, receipt, at)) = self.core.command_waits.stamps.get(index) {
                if at > now || self.carries(receipt) {
                    index += 1;
                } else {
                    self.core.command_waits.stamps.swap_remove(index);
                }
            }
        }
        self.core.command_waits.receive(command, deadline);
    }
    /// Orders of one placement are spaced together while its wait is live.
    pub(super) fn note_placement(&mut self, id: CommandId, command: &Command) {
        if let Command::PlaceOrders { orders, .. } = command {
            let core = &mut self.core;
            let waits = &core.command_waits;
            let deadline = waits.stamp(id).map(|(_, at)| at);
            core.order_pace
                .note(id, orders, deadline, |held| waits.stamp(held).is_some());
        }
    }
    pub(super) fn end_command_entry(&mut self) {
        self.core.command_entry = None;
    }
    #[inline]
    pub(super) fn opaque_entry_activity(&mut self) {
        self.core_io().opaque_entry_activity()
    }
    // Only some feature combinations call this.
    #[cfg_attr(not(feature = "http-plans"), allow(dead_code))]
    #[inline]
    pub(super) fn entry_bound(&self, command: CommandId) -> bool {
        self.core_ref().entry_bound(command)
    }
}

impl crate::engine::CoreIo<'_> {
    /// The command's terminal ends its caller wait (exact receipt inside its
    /// own entry; the live command's otherwise).
    pub(super) fn finish_command_wait(&mut self, command: CommandId) {
        let entry = self
            .core
            .command_entry
            .as_ref()
            .filter(|entry| entry.command == command)
            .map(|entry| entry.receipt);
        let carried = self
            .core
            .command_waits
            .stamp(command)
            .is_some_and(|(receipt, _)| self.carries(receipt));
        self.core.command_waits.finish(command, entry, carried);
    }

    #[inline]
    fn carries(&self, receipt: u64) -> bool {
        self.core_ref().carries(receipt)
    }

    /// Existing resources are not a second ID allocator. Changing their state,
    /// or staging an outbound operation without a new ID, burns fresh custody.
    pub(super) fn opaque_entry_activity(&mut self) {
        if let Some(entry) = &mut self.core.command_entry
            && entry.state == State::Fresh
        {
            entry.state = State::Legacy;
        }
    }

    #[inline]
    pub(super) fn numeric_entry_completion_allowed(&self, command: CommandId) -> bool {
        self.core_ref().numeric_entry_completion_allowed(command)
    }

    #[inline]
    pub(super) fn entry_context_allowed(&self, scope: Scope) -> bool {
        self.core_ref().entry_context_allowed(scope)
    }

    pub(super) fn entry_completed(&mut self, command: CommandId) {
        if let Some(entry) = &mut self.core.command_entry
            && entry.command == command
        {
            entry.state = State::Spent;
        }
    }
}

impl crate::engine::CoreIoRef<'_> {
    /// Whether a held cancellation, deferred cancel-all or released batch
    /// still carries `receipt`.
    fn carries(&self, receipt: u64) -> bool {
        #[cfg(feature = "order-locks")]
        if self.core.order_locks.carries(receipt) {
            return true;
        }
        self.core.placement_acks.carries(receipt)
            || self.core.order_pace.carries(receipt)
            || self.core.command_waits.batched.contains(&receipt)
    }

    pub(super) fn numeric_entry_completion_allowed(&self, command: CommandId) -> bool {
        self.core.command_entry.as_ref().is_none_or(|entry| {
            entry.command != command || matches!(entry.state, State::Fresh | State::Legacy)
        })
    }

    pub(super) fn entry_context_allowed(&self, scope: Scope) -> bool {
        self.core.command_entry.as_ref().is_none_or(|entry| {
            scope != Scope::Command(entry.command)
                || !matches!(entry.state, State::Rejected | State::Spent)
        })
    }

    /// Read-only: this exact command's genuine callback holds its issued root.
    pub(super) fn entry_bound(&self, command: CommandId) -> bool {
        self.core
            .command_entry
            .as_ref()
            .is_some_and(|entry| entry.command == command && entry.state == State::Bound)
    }
}

impl<P> Cx<'_, P> {
    /// An engine refusal before the venue's entry ends under this receipt's
    /// own entry, so a duplicate id never clears the live command's wait.
    pub(super) fn refuse_before_entry(&mut self, command: CommandId, error: impl Into<VenueError>) {
        self.io.begin_command_entry(Some(command));
        self.fail(command, error);
        self.io.end_command_entry();
    }

    /// Ends a command that never reached its venue with another command's answer.
    #[cfg(feature = "order-locks")]
    pub(super) fn end_with(&mut self, command: CommandId, answer: Result<String, VenueError>) {
        self.io.begin_command_entry(Some(command));
        match answer {
            Ok(result) => self.done(command, result),
            Err(error) => self.fail(command, error),
        }
        self.io.end_command_entry();
    }

    /// The caller's remaining wait, only inside this command's genuine entry
    /// callback (before or after admission, never once rejected or spent)
    /// and only for its own receipt. `None` in every borrowed callback.
    pub fn command_wait(&self) -> Option<CommandWait> {
        let (_, deadline) = self.io.command_receipt().ok()?;
        if !self.now.is_finite() {
            return None;
        }
        let left = (deadline - self.now).floor();
        Some(if left >= 1.0 {
            CommandWait::Remaining(left.min(f64::from(u32::MAX)) as u32)
        } else {
            CommandWait::Expired
        })
    }

    /// Finish an expired Fresh entry through the shared entry rejection: one
    /// typed Timeout terminal (outcome NotSent for a mutation, none for a
    /// read) with no admission, Context, request or timer. `Ok` means that
    /// terminal was emitted and the command is finished (unlike admission's
    /// `Ok`). `Revoked` and no effect unless the wait is `Expired` and Fresh.
    pub fn reject_expired_command(
        &mut self,
        operation: Operation,
    ) -> Result<(), CommandEntryError> {
        if self.command_wait() != Some(CommandWait::Expired) {
            return Err(CommandEntryError::Revoked);
        }
        match self.reject_command_entry(operation, crate::request_context::Error::TimedOut) {
            CommandEntryError::Rejected(_) => Ok(()),
            error => Err(error),
        }
    }

    /// Admit the first HTTP Context of this genuine engine command callback.
    /// Rejected already emitted one failure; do not finalize it a second time.
    /// This is initial admission only, never authority for siblings or retries.
    pub fn admit_http_command(&mut self, policy: Policy) -> Result<Context, CommandEntryError> {
        self.with_command_entry(policy.operation, |cx, command| {
            let context = cx.http_context(Scope::Command(command), policy)?;
            cx.io.core.request_contexts.retain_command_entry(&context);
            Ok(context)
        })
    }

    /// Settle this genuine command entry with a local pre-I/O refusal. A full
    /// registry or invalid clock yields the engine's typed admission refusal.
    #[inline(never)]
    pub fn refuse_command(&mut self, operation: Operation, error: impl Into<crate::VenueError>) {
        let error = error.into();
        let context = match self.admit_http_command(Policy {
            operation,
            credential: None,
            timeout_ms: 20_000,
            pacing: None,
            retry: crate::request_context::RetryPolicy::Never,
        }) {
            Ok(context) => context,
            Err(CommandEntryError::Rejected(_)) => return,
            Err(CommandEntryError::Revoked) => {
                debug_assert!(false, "refuse_command outside a genuine command entry");
                return;
            }
        };
        let settled = self.fail_context(&context, error);
        debug_assert!(settled.is_ok(), "a fresh refusal Context settles");
    }

    /// One initial command transaction shared by Context and opaque Preflight
    /// issuers. Only this callback loan can reject an unissued command. The
    /// generic shell only calls `issue`; both halves are shared, non-generic code.
    pub(in crate::engine) fn with_command_entry<T>(
        &mut self,
        operation: Operation,
        issue: impl FnOnce(&mut Self, CommandId) -> Result<T, crate::request_context::Error>,
    ) -> Result<T, CommandEntryError> {
        let command = self.begin_command_transaction()?;
        issue(self, command)
            .map_err(|reason| self.reject_command_transaction(command, operation, reason))
    }

    #[inline]
    pub(in crate::engine) fn reject_command_entry(
        &mut self,
        operation: Operation,
        reason: crate::request_context::Error,
    ) -> CommandEntryError {
        self.core().reject_command_entry(operation, reason)
    }

    #[inline]
    fn begin_command_transaction(&mut self) -> Result<CommandId, CommandEntryError> {
        self.core().begin_command_transaction()
    }

    #[inline]
    fn reject_command_transaction(
        &mut self,
        command: CommandId,
        operation: Operation,
        reason: crate::request_context::Error,
    ) -> CommandEntryError {
        self.core()
            .reject_command_transaction(command, operation, reason)
    }
}

impl crate::engine::CoreCx<'_> {
    /// Reject this genuine command entry without issuing anything.
    pub(in crate::engine) fn reject_command_entry(
        &mut self,
        operation: Operation,
        reason: crate::request_context::Error,
    ) -> CommandEntryError {
        match self.begin_command_transaction() {
            Ok(command) => self.reject_command_transaction(command, operation, reason),
            Err(error) => error,
        }
    }

    #[inline(never)]
    fn begin_command_transaction(&mut self) -> Result<CommandId, CommandEntryError> {
        let Some(entry) = &mut self.io.core.command_entry else {
            return Err(CommandEntryError::Revoked);
        };
        if entry.state != State::Fresh {
            return Err(CommandEntryError::Revoked);
        }
        if entry.resources != self.io.core.next_id || self.io.core.http_delivery.is_some() {
            entry.state = State::Legacy;
            return Err(CommandEntryError::Revoked);
        }
        let command = entry.command;
        if !self
            .io
            .core
            .request_contexts
            .prepare_command_entry(command, self.now)
        {
            self.io.core.command_entry.as_mut().unwrap().state = State::Spent;
            return Err(CommandEntryError::Revoked);
        }
        // Suspend the fresh loan before ordinary issuance reserves an ID. Only
        // this exact transaction may produce its success or unissued rejection.
        self.io.core.command_entry.as_mut().unwrap().state = State::Bound;
        Ok(command)
    }

    #[inline(never)]
    fn reject_command_transaction(
        &mut self,
        command: CommandId,
        operation: Operation,
        reason: crate::request_context::Error,
    ) -> CommandEntryError {
        // Typed issuance errors occur before owner insertion. Never erase a
        // previous owner or leave opaque work runnable.
        assert!(self.io.core.request_contexts.command_entry_unowned(command));
        let entry = self
            .io
            .core
            .command_entry
            .as_mut()
            .expect("active command entry");
        assert!(entry.command == command && entry.state == State::Bound);
        entry.state = State::Rejected;
        let error = if operation == Operation::Read {
            reason.read_venue_error()
        } else {
            reason.venue_error()
        };
        #[cfg(feature = "cancel-split")]
        let (held, error) = match self.cancel_part_ended(command, Err(error)) {
            Some(Err(error)) => (false, error),
            _ => (true, VenueError::new(String::new())),
        };
        #[cfg(not(feature = "cancel-split"))]
        let held = false;
        #[cfg(feature = "order-locks")]
        {
            self.io.core.order_locks.finish(command, true);
            self.io.core.active_commands.remove(&command);
        }
        self.io.core.setting_commands.remove(&command);
        #[cfg(feature = "command-referrer")]
        self.io.core.background_writes.remove(&command);
        self.io
            .core
            .visible_cancel_commands
            .retain(|id| *id != command);
        if held {
            return CommandEntryError::Rejected(reason);
        }
        self.io.finish_command_wait(command);
        self.io
            .core
            .actions
            .push(Action::Notice(Notice::CommandFailed { command, error }));
        CommandEntryError::Rejected(reason)
    }
}
