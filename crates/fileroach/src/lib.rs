//! Embedded file synchronization for macOS and Linux.
//!
//! Use [Client] to reconcile a directory with an authenticated Fileroach listener.
//! For async applications convert the configured client with [Client::into_async].
//!
//! ```no_run
//! use fileroach::{Client, Identity, decode_public_key};
//!
//! # fn main() -> anyhow::Result<()> {
//! let key = decode_public_key(&std::env::var("APPROVED_PEER_KEY")?)?;
//! let mut client = Client::builder(
//!     Identity::load()?, "https://sync.example.com", key, "project", "./project",
//! ).ignore(".env").ignore(".git").build()?;
//! let report = client.sync_once()?;
//! println!("{} conflicts", report.conflicts);
//! # Ok(())
//! # }
//! ```
//!
//! For continuous synchronization see [Client::sync_live], [Client::handle] and [ClientHandle::reconfigure].
//! Applications that manage their own keys can restore an [Identity] with
//! [Identity::from_secret] and set [ClientBuilder::journal_directory].

pub use fileroach_core::*;
pub use identity::{Identity, decode_public_key, encode_public_key};
pub use native::sdk::{
    AsyncClient, Client, ClientBuilder, ClientHandle, Event, Reconfigure, StopHandle, SyncReport,
};

mod conflict_page;
mod control;
mod events;
mod identity;
mod native;
mod network;
mod policy;
mod secure;
mod session;
mod transport;
mod watch;

/// Internal interface shared with the matching Fileroach executable.
#[cfg(feature = "cli")]
#[doc(hidden)]
pub mod cli_support {
    pub use crate::conflict_page::{reason_text, rename_version};
    pub use crate::events::Events;
    #[cfg(target_os = "macos")]
    pub use crate::identity::JSON_DIAGNOSTICS;
    pub use crate::network::validate_peer_websocket;
    pub use crate::session::status_reply;
    pub use crate::transport::{quote, ssh_command, ssh_forward_target, validate_ssh_root};
    pub use crate::watch::{Query as WatchQuery, status_key};
    pub mod control {
        pub use crate::control::*;
    }
    pub mod native {
        pub use crate::native::{
            Config, blocker_text, bootstrap_config, read_config, skipped_text, sync, unix_ms,
        };
    }
    pub mod policy {
        pub use crate::policy::Query;
    }
}
