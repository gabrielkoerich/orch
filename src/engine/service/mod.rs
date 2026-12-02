//! The daemon around the engine: the service loop, startup, channel messages, the relay client and the control session

pub mod channel_handler;
pub(crate) mod cluster_projects;
pub mod control;
pub(crate) mod redeliver;
pub(super) mod registry;
pub mod relay;
pub(crate) mod schedule;
pub(super) mod serve;
pub(crate) mod shutdown;
pub(super) mod startup;
pub(crate) mod upgrade;
