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
//! Choose a [subscription] with [Client::subscribe] to observe progress, activity or confirmed changes.
//! Applications that manage their own keys can restore an [Identity] with
//! [Identity::from_secret] and set [ClientBuilder::journal_directory].
//!
//! Enable the `service` feature for the CLI's multi-root runtime, configuration
//! reloads and local service control. Applications install their own signal handlers.

pub use events::{EventSubscription, StatusSubscription};
pub use fileroach_core::*;
pub use identity::{Identity, decode_public_key, encode_public_key};
pub use native::sdk::{
    AsyncClient, Client, ClientBuilder, ClientHandle, Event, Reconfigure, StopHandle,
    SubscriptionSpec, SyncPhase, SyncReport, SyncStatus, WatchSubscription, subscription,
};

#[cfg(feature = "service")]
pub use native::service;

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
    pub use crate::conflict_page::reason_text;
    #[cfg(target_os = "macos")]
    pub use crate::identity::JSON_DIAGNOSTICS;
    pub use crate::network::validate_peer_websocket;
    pub use crate::transport::{quote, ssh_command, ssh_forward_target, validate_ssh_root};
    // Only the response schema is needed for the CLI's JSON and text renderers.
    pub use crate::control::Reply;
    pub mod native {
        pub use crate::native::{
            Config, blocker_text, bootstrap_config, read_config, skipped_text, unix_ms,
        };
    }
}
