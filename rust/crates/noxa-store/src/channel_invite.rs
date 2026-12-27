//! Channel invite token persistence and constant-time verification (port of
//! `internal/store/channel_invite.go`).

use noxa_netproto::{ChannelInviteRequest, ChannelInviteResult};
use subtle::ConstantTimeEq;

use crate::error::Error;
use crate::store::Store;

impl Store {
    /// Manages a channel invitation (`get`, `regenerate`, `revoke`, `resolve`).
    /// Only a 32-byte SHA-256 digest is persisted.
    pub async fn channel_invite(
        &self,
        req: &ChannelInviteRequest,
        hash: &[u8],
    ) -> Result<ChannelInviteResult, Error> {
        let mut out = ChannelInviteResult {
            action: req.action.clone(),
            channel_id: req.channel_id,
            access: String::new(),
            active: false,
            token: String::new(),
        };
        if !req.valid() {
            return Err(Error::ChannelInviteUnavailable);
        }
        let client = self.get_client("channel invite").await?;
        match req.action.as_str() {
            "regenerate" => {
                if hash.len() != 32 {
                    return Err(Error::ChannelInviteUnavailable);
                }
                client
                    .execute(
                        "INSERT INTO channel_invites(channel_id, token_hash, access) \
                         VALUES($1, $2, $3) \
                         ON CONFLICT(channel_id) DO UPDATE \
                         SET token_hash = EXCLUDED.token_hash, \
                             access = EXCLUDED.access, \
                             created_at = now()",
                        &[&req.channel_id, &hash, &req.access],
                    )
                    .await
                    .map_err(|e| Error::database("regenerating channel invite", e))?;
                out.active = true;
                out.access = req.access.clone();
                Ok(out)
            }
            "revoke" => {
                client
                    .execute(
                        "DELETE FROM channel_invites WHERE channel_id = $1",
                        &[&req.channel_id],
                    )
                    .await
                    .map_err(|e| Error::database("revoking channel invite", e))?;
                Ok(out)
            }
            _ => {
                let row = client
                    .query_opt(
                        "SELECT token_hash, access FROM channel_invites WHERE channel_id = $1",
                        &[&req.channel_id],
                    )
                    .await
                    .map_err(|e| Error::database("querying channel invite", e))?;

                let Some(row) = row else {
                    if req.action == "get" {
                        return Ok(out);
                    }
                    return Err(Error::ChannelInviteUnavailable);
                };
                let stored: Vec<u8> = row.get(0);
                out.access = row.get(1);
                if req.action == "resolve"
                    && (hash.len() != 32 || stored.len() != 32 || !bool::from(stored.ct_eq(hash)))
                {
                    return Err(Error::ChannelInviteUnavailable);
                }
                out.active = true;
                Ok(out)
            }
        }
    }
}
