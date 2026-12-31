//! The host: one process that takes messages from chats to agents in containers, and back.
pub mod anchored_dir;
pub mod db;
pub mod docker;
pub mod gateway;
pub mod session_spec;
