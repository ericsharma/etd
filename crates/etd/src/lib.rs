//! etd: reach tmux on this machine from E.T. over iroh.
pub mod abilities;
pub mod agentcfg;
pub mod agents;
pub mod answer;
pub mod board;
pub mod capacity;
pub mod config;
pub mod events;
pub mod expose;
pub mod files;
pub mod forward;
pub mod group;
pub mod hook;
/// Saved paths to members; shared with the app, so it lives in et-proto.
pub use et_proto::hints;
pub mod listen;
pub mod local;
pub mod lock;
pub mod logbook;
pub mod meta;
pub mod mm;
pub mod moves;
pub mod network;
pub mod ops;
pub mod pair;
pub mod plans;
pub mod portmap;
pub mod proxy;
pub mod repos;
pub mod server;
pub mod service;
pub mod sweep;
#[cfg(test)]
mod testing;
pub mod text;
pub mod tmux;
pub mod udp;
pub mod wake;
