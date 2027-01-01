//! Declarative UI state and action model bridging `noxa-ui` to `noxa-client`.
//!
//! Every view renders purely from `&mut UiState` and emits typed `UiAction`
//! values for the host/runtime layer to execute asynchronously.

mod actions;
mod admin;
mod call;
mod channel_access;
mod channel_form;
mod chat;
mod chat_tools;
mod device_link;
mod dialogs;
mod draft;
mod emoji;
mod info;
mod links;
mod login;
pub(crate) mod markdown;
mod pictures;
mod previews;
mod roles;
mod server;
mod settings;
mod state;
mod text;
mod updater;

pub use actions::*;
pub use admin::*;
pub use call::*;
pub use channel_access::*;
pub use channel_form::*;
pub use chat::*;
pub use chat_tools::*;
pub use device_link::*;
pub use dialogs::*;
pub use draft::*;
pub use emoji::*;
pub use info::*;
pub use links::*;
pub use login::*;
pub use pictures::*;
pub use previews::*;
pub use roles::*;
pub use server::*;
pub use settings::*;
pub use state::*;
pub use text::*;
pub use updater::*;
