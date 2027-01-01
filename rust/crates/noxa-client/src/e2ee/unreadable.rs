//! Record of the private messages this device could not decrypt.
//!
//! The server offers such a copy again after every start. This record says
//! which ones the user has seen already and keeps them visible, also when the
//! server stops offering them. It holds no content and no keys, only what the
//! server said about the copy.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use crate::fs_util::write_private_file_atomic;
use crate::identity::Identity;
use crate::identity_local_data::{ERR_IDENTITY_DELETED, dm_pin_owner_tag, dm_pin_path_for};
use crate::ratchet::RatchetQuarantine;
use crate::security::srv::canonical_server_destination;

use super::dm_identity_trust::DmTrustStore;
use super::nacl::{lock_state_dir, read_private_regular_file, reject_existing_symlink};

/// As many as the receiver keeps at once.
const MAX_UNREADABLE: usize = 4096;
const MAX_UNREADABLE_BYTES: usize = 8 * 1024 * 1024;
/// The server chooses these names; a longer one is not a real one.
const MAX_NAME_BYTES: usize = 256;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Entry {
    #[serde(flatten)]
    copy: RatchetQuarantine,
    /// The user deleted the conversation it was shown in.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hidden: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Record {
    #[serde(default)]
    version: i32,
    /// Lets the deletion of the identity find the file.
    #[serde(default)]
    owner: String,
    #[serde(default)]
    entries: Vec<Entry>,
}

/// What changed for the views of one account.
#[derive(Debug, Default, PartialEq)]
pub struct UnreadableUpdate {
    /// Every unreadable message to show, with whether it was never shown before.
    pub shown: Vec<(RatchetQuarantine, bool)>,
    /// Those that can be read by now.
    pub readable: Vec<RatchetQuarantine>,
}

/// Serializes access to the records of all accounts.
#[derive(Default)]
pub struct UnreadableStore {
    mu: Mutex<()>,
}

impl UnreadableStore {
    /// Takes over the copies that cannot be read now. `read` has the IDs of the
    /// deliveries that were read.
    pub fn update(
        &self,
        trust: &DmTrustStore,
        identity: &Identity,
        addr: &str,
        principal: &str,
        current: Vec<RatchetQuarantine>,
        read: &HashSet<String>,
    ) -> Result<UnreadableUpdate, String> {
        self.change(trust, identity, addr, principal, |entries| {
            let mut out = UnreadableUpdate::default();
            entries.retain(|e| {
                let gone = read.contains(&e.copy.id);
                if gone {
                    out.readable.push(e.copy.clone());
                }
                !gone
            });
            let mut fresh = HashSet::new();
            let offered: HashSet<String> = current.iter().map(|q| q.id.clone()).collect();
            for copy in current {
                let named = !(copy.peer.is_empty() && copy.conversation.is_empty())
                    && [&copy.peer, &copy.conversation, &copy.sender, &copy.id]
                        .iter()
                        .all(|name| name.len() <= MAX_NAME_BYTES);
                if named
                    && !read.contains(&copy.id)
                    && !entries.iter().any(|e| e.copy.id == copy.id)
                {
                    fresh.insert(copy.id.clone());
                    entries.push(Entry {
                        copy,
                        hidden: false,
                    });
                }
            }
            while entries.len() > MAX_UNREADABLE {
                // One that the server still offers would count as new again.
                let oldest = entries.iter().position(|e| !offered.contains(&e.copy.id));
                entries.remove(oldest.unwrap_or(0));
            }
            out.shown = entries
                .iter()
                .filter(|e| !e.hidden)
                .map(|e| (e.copy.clone(), fresh.contains(&e.copy.id)))
                .collect();
            out
        })
    }

    /// Keeps the lines of a deleted conversation with `peer` away.
    pub fn hide(
        &self,
        trust: &DmTrustStore,
        identity: &Identity,
        addr: &str,
        principal: &str,
        peer: &str,
    ) -> Result<(), String> {
        self.change(trust, identity, addr, principal, |entries| {
            for entry in entries.iter_mut().filter(|e| e.copy.peer == peer) {
                entry.hidden = true;
            }
        })
    }

    fn change<T>(
        &self,
        trust: &DmTrustStore,
        identity: &Identity,
        addr: &str,
        principal: &str,
        apply: impl FnOnce(&mut Vec<Entry>) -> T,
    ) -> Result<T, String> {
        let root = noxa_auth::load_public_key(&identity.public_key).map_err(|e| e.to_string())?;
        let path = record_path(trust, &root, addr, principal)?;
        let _move_guard = trust.lock_pin_move();
        if trust.fence().is_deleted(&identity.public_key) {
            return Err(ERR_IDENTITY_DELETED.to_owned());
        }
        let _guard = self.mu.lock().unwrap_or_else(PoisonError::into_inner);
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let _flock = lock_state_dir(dir, ".dm-identities.lock").map_err(|e| e.to_string())?;
        reject_existing_symlink(&path).map_err(|e| e.to_string())?;
        let raw =
            read_private_regular_file(&path, MAX_UNREADABLE_BYTES).map_err(|e| e.to_string())?;
        let mut record: Record = match raw {
            Some(raw) => serde_json::from_slice(&raw)
                .map_err(|_| "corrupt record of unreadable messages".to_owned())?,
            None => Record::default(),
        };
        let before = record.entries.clone();
        let out = apply(&mut record.entries);
        if record.entries != before {
            record.version = 1;
            record.owner = dm_pin_owner_tag(&root);
            let raw = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
            write_private_file_atomic(&path, &raw).map_err(|e| e.to_string())?;
        }
        Ok(out)
    }
}

fn record_path(
    trust: &DmTrustStore,
    root: &[u8],
    addr: &str,
    principal: &str,
) -> Result<PathBuf, String> {
    let server =
        canonical_server_destination(addr).map_err(|_| "server identity unavailable".to_owned())?;
    if server.is_empty() || principal.is_empty() {
        return Err("server identity unavailable".to_owned());
    }
    Ok(dm_pin_path_for(
        trust.root(),
        root,
        &server,
        &format!("\x00unreadable-messages\x00{principal}"),
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::identity_local_data::{DeletionFence, owned_dm_pins};

    fn copy(id: &str, peer: &str) -> RatchetQuarantine {
        RatchetQuarantine {
            id: id.to_owned(),
            sender: peer.to_owned(),
            code: "lost_key".to_owned(),
            scope: "direct".to_owned(),
            peer: peer.to_owned(),
            seen_at: 5.0,
            ..Default::default()
        }
    }

    #[test]
    fn an_unreadable_message_is_new_once_and_stays_until_it_can_be_read() {
        let dir = std::env::temp_dir().join(format!("noxa-unreadable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let trust = DmTrustStore::new(&dir, Arc::new(DeletionFence::new()));
        let me = Identity::generate("me").unwrap();
        // A new store every time, as after a restart.
        let update = |current: Vec<RatchetQuarantine>, read: &[&str]| {
            let read = read.iter().map(|id| (*id).to_owned()).collect();
            let store = UnreadableStore::default();
            store.update(&trust, &me, "chat.invalid:9987", "me", current, &read)
        };
        let shown = |update: UnreadableUpdate| {
            let ids = update.shown.into_iter().map(|(q, new)| (q.id, new));
            ids.collect::<Vec<_>>()
        };
        let line = |id: &str, new: bool| (id.to_owned(), new);

        let both = || vec![copy("a", "eve"), copy("b", "bob")];
        assert_eq!(
            shown(update(both(), &[]).unwrap()),
            [line("a", true), line("b", true)]
        );
        assert_eq!(
            shown(update(both(), &[]).unwrap()),
            [line("a", false), line("b", false)]
        );
        // The server withdraws one: the user still sees that it was there.
        assert_eq!(
            shown(update(vec![copy("b", "bob")], &[]).unwrap()),
            [line("a", false), line("b", false)]
        );
        // One can be read by now, another copy was read long ago.
        let changed = update(vec![copy("b", "bob"), copy("c", "bob")], &["a", "c"]).unwrap();
        assert_eq!(changed.readable, [copy("a", "eve")]);
        assert_eq!(shown(changed), [line("b", false)]);

        // Without a conversation or with an absurd name nothing can be shown.
        let long = copy("d", &"x".repeat(5000));
        assert_eq!(
            shown(update(vec![copy("e", ""), long], &[]).unwrap()),
            [line("b", false)]
        );

        // A deleted conversation stays empty.
        let store = UnreadableStore::default();
        store
            .hide(&trust, &me, "chat.invalid:9987", "me", "bob")
            .unwrap();
        assert!(shown(update(both(), &[]).unwrap()) == [line("a", true)]);

        // The record goes with the identity, and is never replaced when broken.
        let files = owned_dm_pins(
            &dir,
            &noxa_auth::load_public_key(&me.public_key).unwrap()[..],
        );
        assert_eq!(files.len(), 1);
        std::fs::write(&files[0], b"broken").unwrap();
        assert!(update(both(), &[]).is_err());
        assert_eq!(std::fs::read(&files[0]).unwrap(), b"broken");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
