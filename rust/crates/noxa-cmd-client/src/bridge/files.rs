//! File transfers and attachments.

use noxa_client::app::chat_attachments::split_file_ref;
use noxa_ui::{AttachmentItem, ChatMessageItem, ToastTone, sanitize_display_text};
use serde_json::Value;

use super::ClientUiBridge;

/// Parses `[file:storage#keyB64#meta#name]` tokens out of chat text into
/// [`AttachmentItem`] entries so raw file encryption keys never render in chat.
pub(super) fn extract_file_attachments(body: &str) -> (String, Vec<AttachmentItem>) {
    if !body.contains("[file:") {
        return (body.to_owned(), Vec::new());
    }
    let mut clean = String::with_capacity(body.len());
    let mut attachments = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find("[file:") {
        clean.push_str(&rest[..start]);
        let after = &rest[start + 6..];
        let Some(end) = after.find(']') else {
            clean.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let capture = &after[..end];
        let (storage, key_b64, name, meta) = split_file_ref(capture);
        if !storage.is_empty() && !name.is_empty() {
            let is_voice = meta.duration_ms > 0;
            attachments.push(AttachmentItem {
                id: storage.to_owned(),
                file_name: sanitize_display_text(name),
                size_bytes: u64::try_from(meta.size.max(0)).unwrap_or(0),
                is_voice_note: is_voice,
                duration_secs: is_voice.then(|| (meta.duration_ms as f32) / 1000.0),
                encrypted: !key_b64.is_empty(),
                ..Default::default()
            });
        } else {
            clean.push_str(&rest[start..start + 6 + end + 1]);
        }
        rest = &after[end + 1..];
    }
    clean.push_str(rest);
    (clean.trim().to_owned(), attachments)
}

impl ClientUiBridge {
    pub(super) fn project_ft_progress(&mut self, origin_tab_id: Option<&str>, payload: &Value) {
        let Some(id) = payload.get("id").and_then(Value::as_str) else {
            return;
        };
        let done = payload.get("done").and_then(Value::as_f64).unwrap_or(0.0);
        let total = payload.get("total").and_then(Value::as_f64).unwrap_or(0.0);
        let pct = if total > 0.0 {
            Some((done / total).clamp(0.0, 1.0) as f32)
        } else {
            None
        };
        let direction = payload
            .get("direction")
            .and_then(Value::as_str)
            .unwrap_or("upload");
        if let Some(idx) = self.resolve_target_tab_idx(origin_tab_id) {
            let tab_id = self.ui_state.servers[idx].tab_id.clone();
            let update_att = |msg: &mut ChatMessageItem| {
                for att in &mut msg.attachments {
                    if att.id == id {
                        if direction == "download" {
                            att.download_progress = pct;
                        } else {
                            att.upload_progress = pct;
                        }
                    }
                }
            };
            for msg in &mut self.ui_state.servers[idx].messages {
                update_att(msg);
            }
            for ((tid, _), msgs) in &mut self.scoped_messages {
                if tid == &tab_id {
                    for msg in msgs {
                        update_att(msg);
                    }
                }
            }
        }
    }

    pub(super) fn action_open_attachment(&mut self, att_id: String) {
        self.push_toast(
            "Attachment",
            &format!("Requested attachment {att_id}"),
            ToastTone::Info,
        );
    }

    pub(super) fn action_trigger_attach_files(&mut self) {
        self.push_toast(
            "Attach files",
            "File picker requires a native desktop file dialog backend.",
            ToastTone::Info,
        );
    }

    pub(super) fn action_trigger_voice_note(&mut self) {
        self.push_toast(
            "Voice note",
            "Voice-note recording requires a live audio capture device.",
            ToastTone::Info,
        );
    }
}
