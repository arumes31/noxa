//! Declarative UI state and action model bridging `noxa-ui` to `noxa-client`.
//!
//! Every view renders purely from `&mut UiState` and emits typed `UiAction`
//! values for the host/runtime layer to execute asynchronously.

mod actions;
mod admin;
mod call;
mod chat;
mod dialogs;
mod draft;
mod login;
mod server;
mod settings;
mod state;
mod text;
mod updater;

pub use actions::*;
pub use admin::*;
pub use call::*;
pub use chat::*;
pub use dialogs::*;
pub use draft::*;
pub use login::*;
pub use server::*;
pub use settings::*;
pub use state::*;
pub use text::*;
pub use updater::*;
