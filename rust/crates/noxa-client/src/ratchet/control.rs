//! Explicitly targeted, expiring media controls (port of
//! `client/ratchet_control.go`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread;

use noxa_admission::{ControlBody, ControlScope, control_disposition, parse_control_body};
use noxa_olmdir::valid_text;
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::consumer::{
    ConsumerState, ControlHandlerFn, RatchetConsumer, RatchetError, RatchetIntent, RatchetOutcome,
    RatchetRecord, rfail,
};
use super::wire::{encode_control_body, raw_json, serde_control_scope};

/// Maximum queued delivered controls awaiting background handler dispatch.
const MAX_CONTROL_QUEUE: usize = 256;

/// One control to send (`RatchetControlIntent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RatchetControlIntent {
    /// Fresh unique ID per control (a reused ID returns the original outcome,
    /// never a new control).
    pub logical_id: String,
    /// Target principal (may be this account).
    pub principal: String,
    /// The single target device.
    pub device: String,
    pub body: ControlBody,
}

/// One delivered, authenticated, unexpired control (`RatchetControl`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatchetControl {
    pub sender: String,
    pub sender_device: String,
    pub logical_id: String,
    pub kind: String,
    #[serde(with = "serde_control_scope")]
    pub scope: ControlScope,
    pub epoch: i64,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "raw_json")]
    pub data: Vec<u8>,
    #[serde(rename = "delivery_id")]
    pub delivery: String,
}

/// Classifies a received control body (`"delivered"`, `"expired"`, or
/// `"invalid"`).
#[must_use]
pub fn ratchet_control_disposition(body: &[u8], now: i64) -> &'static str {
    control_disposition(body, now)
}

impl RatchetConsumer {
    /// Registers a handler for delivered controls.
    pub fn on_control(&self, handler: ControlHandlerFn) {
        let mut st = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        st.controls.push(handler);
    }

    /// Hands a newly committed, delivered control from another device to the
    /// handlers. Replays (`is_new == false`), own sends, and expired/invalid
    /// controls are never handed out.
    pub(crate) fn emit_control(
        &self,
        st: &ConsumerState,
        rec: RatchetRecord,
        is_new: bool,
    ) -> Result<(), RatchetError> {
        if !is_new
            || rec.status != "delivered"
            || rec.transport.delivery.is_empty()
            || rec.sender_device == self.d.namespace.device
        {
            return Ok(());
        }
        let Ok(body) = parse_control_body(&rec.body) else {
            return Ok(());
        };
        let out = RatchetControl {
            sender: rec.sender,
            sender_device: rec.sender_device,
            logical_id: rec.logical_id,
            kind: body.kind,
            scope: body.scope,
            epoch: body.epoch,
            expires_at: body.expires_at,
            data: body.data.unwrap_or_default(),
            delivery: rec.transport.delivery,
        };
        for handler in &st.controls {
            let ctl = out.clone();
            let cb = Arc::clone(handler);
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || cb(ctl))).is_err() {
                warn!("ratchet: control handler panicked");
            }
            self.check()?;
        }
        Ok(())
    }

    /// Seals and admits one explicitly targeted control.
    pub fn send_control(
        &self,
        intent: RatchetControlIntent,
    ) -> Result<RatchetOutcome, RatchetError> {
        let wanted = Arc::new(());
        self.send_control_while(intent, &Arc::downgrade(&wanted))
    }

    /// Like [`Self::send_control`], but sends nothing (`outdated`) when `wanted`
    /// ended while the control waited for its turn.
    pub fn send_control_while(
        &self,
        intent: RatchetControlIntent,
        wanted: &Weak<()>,
    ) -> Result<RatchetOutcome, RatchetError> {
        if !valid_text(&intent.principal) || !valid_text(&intent.device) {
            return Err(rfail("invalid"));
        }
        let body = encode_control_body(&intent.body).map_err(|_| rfail("invalid"))?;
        let intent = RatchetIntent {
            logical_id: intent.logical_id,
            scope: "direct".to_owned(),
            peer: intent.principal,
            device: intent.device,
            conversation: String::new(),
            purpose: "control".to_owned(),
            reference: String::new(),
            body,
        };
        self.send_while(intent, wanted)
    }
}

/// Ordered off-lock dispatcher for delivered [`RatchetControl`] events
/// (mirrors `connManager.OnRatchetControl` / `dispatchRatchetControl` /
/// `runControlHandlers`). Handlers run off the consumer's `serial` lock so
/// they may safely send reply controls.
#[derive(Default)]
pub struct ControlDispatcher {
    inner: Arc<Mutex<ControlDispatcherState>>,
}

#[derive(Default)]
struct ControlDispatcherState {
    handlers: Vec<ControlHandlerFn>,
    queue: VecDeque<RatchetControl>,
    running: bool,
    attached: bool,
    closed: bool,
}

impl ControlDispatcher {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a handler that survives reconnects.
    pub fn on_control(&self, handler: ControlHandlerFn) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.handlers.push(handler);
    }

    /// Marks the dispatcher attached to an active connection.
    pub fn attach(&self) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.attached = true;
    }

    /// Detaches the current connection and drops any queued undelivered
    /// controls (`detachLocked`).
    pub fn detach(&self) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.attached = false;
        st.queue.clear();
    }

    /// Permanently closes the dispatcher and drops queued controls.
    pub fn close(&self) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        st.attached = false;
        st.closed = true;
        st.queue.clear();
    }

    /// Queues one delivered control for ordered background delivery.
    pub fn dispatch(&self, ctl: RatchetControl) {
        let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if st.handlers.is_empty() || !st.attached || st.closed {
            return;
        }
        if st.queue.len() >= MAX_CONTROL_QUEUE {
            st.queue.pop_front();
        }
        st.queue.push_back(ctl);
        if !st.running {
            st.running = true;
            let shared = Arc::clone(&self.inner);
            drop(st);
            if let Err(err) = thread::Builder::new()
                .name("ratchet-control".to_owned())
                .spawn(move || run_control_handlers(shared))
            {
                let mut st = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
                st.running = false;
                warn!(error = %err, "ratchet: failed to spawn control dispatcher thread");
            }
        }
    }
}

fn run_control_handlers(shared: Arc<Mutex<ControlDispatcherState>>) {
    loop {
        let (ctl, handlers) = {
            let mut st = shared.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(ctl) = st.queue.pop_front() else {
                st.running = false;
                return;
            };
            (ctl, st.handlers.clone())
        };
        for handler in handlers {
            let item = ctl.clone();
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || handler(item)))
                .is_err()
            {
                warn!("ratchet: control handler panicked");
            }
        }
    }
}
