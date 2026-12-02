//! The daemon around the engine: the service loop, startup, channel messages, the relay client and the control session

pub mod channel_handler;
pub mod control;
pub(super) mod registry;
pub mod relay;
pub(super) mod serve;
pub(super) mod startup;
pub(crate) mod upgrade;
