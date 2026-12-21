//! MyDownloader library: HTTP downloading with resume support and a depth-limited,
//! resumable crawler. Front ends (CLI, GUI) live outside the library and only consume
//! the [`events`] it emits.

pub mod checksums;
pub mod crawler;
pub mod download;
pub mod events;
pub mod extract;
pub mod filters;
pub mod http;
pub mod journal;
pub mod manifest;
pub mod native;
pub mod polite;
pub mod proxy;
pub mod rewrite;
pub mod robots;
pub mod segmented;
