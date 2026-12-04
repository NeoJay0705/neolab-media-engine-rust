//! Ports of `node:src/metadata/{filter,messages,hub,index}.ts` (P3 design, protocol v2).
pub mod filter;
pub mod hub;
pub mod messages;

pub use filter::{SubscribeFilter, fnv1a32, matches_filter, parse_subscribe_body};
pub use hub::{
    DEFAULT_BACKLOG_THRESHOLD_BYTES, MAX_SUBSCRIBE_BODY_BYTES, MetadataHub, MetadataHubOptions,
    SubscriptionStats,
};
pub use messages::{Message, RecordingMessage};
