//! Confirms phones that signed in with a passkey of this account
//! (`approvePasskeyDevices` in `client/devices.go`).

use std::sync::Arc;
use std::time::Duration;

use noxa_netproto::{
    DEVICE_EVENT_LINKED, DeviceEvent, DeviceResult, MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT,
    WireDecode as _, decode,
};
use serde_json::Value;

use super::App;
use crate::runtime::ConnManager;

impl App {
    pub(super) async fn approve_passkey_devices(&self, cm: &ConnManager) {
        let (Some(hook), snap) = (self.e2ee_hook.as_ref(), cm.session_snapshot()) else {
            return;
        };
        if !cm.capabilities().devices
            || !self.dm_devices_active(cm)
            || snap.is_guest
            || snap.device_id.is_empty()
        {
            return;
        }
        for req in hook.passkey_endorsements(cm).await {
            let (send, reply) = (MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT);
            let limit = Duration::from_secs(10);
            let answer = cm.request_on(snap.epoch, send, reply, &req, limit).await;
            let confirmed = answer
                .ok()
                .and_then(|frame| decode::<DeviceResult>(Some(&frame)).ok())
                .is_some_and(|res| res.action == req.action);
            if !confirmed {
                tracing::warn!("devices: a device with a passkey was not confirmed");
                return;
            }
            self.forget_dm_devices(cm, &snap.unique_id, &snap.unique_id);
        }
    }

    /// Looks for something to confirm when a phone just signed in with a
    /// passkey. The event only starts the check; it proves nothing itself.
    pub(super) fn check_linked_device(self: &Arc<Self>, cm: &Arc<ConnManager>, payload: &Value) {
        let mut event = DeviceEvent::default();
        let text = payload.as_str().unwrap_or_default();
        if event.wire_decode(text.as_bytes()).is_err() || event.event != DEVICE_EVENT_LINKED {
            return;
        }
        let proof = event.device.and_then(|d| d.passkey_proof);
        if proof.is_some_and(|p| !p.is_empty())
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let (app, cm) = (Arc::clone(self), Arc::clone(cm));
            runtime.spawn(async move { app.approve_passkey_devices(&cm).await });
        }
    }
}

#[cfg(test)]
mod tests {
    use noxa_netproto::{DEVICE_ACTION_ENDORSE, DeviceRequest};
    use serde_json::json;

    use super::*;
    use crate::app::tabs::TabSink;
    use crate::app::{AppConfig, E2eeAppHook};
    use crate::runtime::{
        BoxFuture, ConnCapabilities, ConnConfig, DialedStream, EventSink as _, TransportKind,
        read_frame_async,
    };

    struct OnePhone;

    impl E2eeAppHook for OnePhone {
        fn dm_devices_active(&self, _cm: &ConnManager) -> bool {
            true
        }

        fn passkey_endorsements<'a>(
            &'a self,
            _cm: &'a ConnManager,
        ) -> BoxFuture<'a, Vec<DeviceRequest>> {
            Box::pin(async {
                vec![DeviceRequest {
                    action: DEVICE_ACTION_ENDORSE.to_owned(),
                    device_id: "phone".to_owned(),
                    signature: vec![1; 64],
                    ..DeviceRequest::default()
                }]
            })
        }
    }

    /// Only a sign-in with a proof starts the check.
    #[tokio::test]
    async fn a_phone_with_a_passkey_proof_is_confirmed_when_it_signs_in() {
        for with_proof in [false, true] {
            let app = App::with_config(AppConfig {
                e2ee_hook: Some(Arc::new(OnePhone)),
                ..AppConfig::default()
            });
            let cm = ConnManager::new(ConnConfig::default());
            let caps = ConnCapabilities {
                devices: true,
                ..ConnCapabilities::default()
            };
            let addr = "127.0.0.1:9987";
            cm.configure_session_for_test(addr, "cid-1", "ann", "desktop", "legacy", caps);
            let (near, mut server) = tokio::io::duplex(64 * 1024);
            cm.attach_stream(DialedStream {
                stream: Box::new(near),
                transport: TransportKind::TcpTls,
                remote_addr: None,
            });
            let tab_id = app.register_tab_with_cm(Arc::clone(&cm), addr, "Ann", "", false);
            let sink = TabSink::new(Arc::downgrade(&app), tab_id);
            sink.set_owner(&cm);

            let mut device = json!({"device_id": "phone", "kind": "web"});
            if with_proof {
                device["passkey_proof"] = json!({"proof": 1});
            }
            let event = json!({"event": "linked", "device": device}).to_string();
            sink.emit("device_event", Value::String(event));
            let wait = Duration::from_millis(if with_proof { 10_000 } else { 300 });
            let sent = tokio::time::timeout(wait, async {
                loop {
                    let frame = read_frame_async(&mut server).await.unwrap();
                    if frame.msg_type == MSG_DEVICE_REQUEST.0 {
                        return decode::<DeviceRequest>(Some(&frame)).unwrap();
                    }
                }
            })
            .await;
            let sent = sent.ok().map(|req| (req.action, req.device_id));
            let endorsed = (DEVICE_ACTION_ENDORSE.to_owned(), "phone".to_owned());
            assert_eq!(sent, with_proof.then_some(endorsed));
            cm.close_now();
        }
    }
}
