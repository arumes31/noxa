//! Channel tree lifecycle manager keeping in-memory [`noxa_state::Manager`]
//! synchronized with PostgreSQL [`noxa_store::Store`] and
//! [`noxa_authorization::Authority`] (port of `internal/channels`).

mod error;
mod home_channels;
mod manager;
mod persisted;
mod roles;
mod types;

pub use error::Error;
pub use home_channels::PUBLIC_POOL_MIN_INTERVAL;
pub use manager::{ChannelManager, DEFAULT_CLEANUP_DELAY, DeleteResult, DeletedMember};
pub use persisted::CHANNEL_STATE_SELECT;
pub use roles::{AuthorityAdapter, RoleAuthority};
pub use types::{
    CHANNEL_TYPE_PERMANENT, CHANNEL_TYPE_SEMI_PERMANENT, CHANNEL_TYPE_TEMPORARY, ChannelType,
    parse_channel_type,
};
