//! Each thing that `ncl` works on.
use super::resource::Resource;

mod approvals;
mod destinations;
mod dropped_messages;
mod groups;
mod members;
mod messaging_groups;
mod policies;
mod roles;
mod sessions;
mod tasks;
mod templates;
mod user_dms;
pub mod users;
mod wirings;

/// ts: src/cli/crud.ts#getResources
pub static RESOURCES: [&Resource; 14] = [
    &approvals::RESOURCE,
    &destinations::RESOURCE,
    &dropped_messages::RESOURCE,
    &groups::RESOURCE,
    &members::RESOURCE,
    &messaging_groups::RESOURCE,
    &policies::RESOURCE,
    &roles::RESOURCE,
    &sessions::RESOURCE,
    &tasks::RESOURCE,
    &templates::RESOURCE,
    &user_dms::RESOURCE,
    &users::RESOURCE,
    &wirings::RESOURCE,
];
