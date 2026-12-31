//! ShadowFileSync v2 Cross-Platform Peer Core.
//!
//! Shared identically across Desktop (Linux, macOS, Windows), Android, and future iOS targets.
pub mod client;
pub mod discovery;
pub mod flow;
pub mod fs_ops;
pub mod host;
pub mod ignore_engine;
pub mod manager;
pub mod platform;
pub mod server;
pub mod stream;
pub mod sync_config;
pub mod transfer;
pub mod transport;

pub use sfs_protocol as protocol_crate;
pub use sfs_protocol::identity;
pub use sfs_protocol::lz4;
pub use sfs_protocol::wire as protocol;

pub use manager::{
    OutgoingConnectJob, PeerManager, format_peer_uri, get_active_session, list_active_sessions,
    parse_manual_socket_addrs, parse_peer_uri, register_session, unregister_session,
};
