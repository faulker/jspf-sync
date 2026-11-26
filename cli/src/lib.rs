//! jspf-sync: take a JSPF playlist (file or URL), download missing tracks
//! through slskd, import them with beets, and create the playlist in Navidrome. `serve` hosts a
//! setup wizard, settings editor and playlist picker, and syncs the picked
//! playlists on a schedule.

#[macro_use]
pub mod log;
pub mod active;
pub mod albumfill;
pub mod albumjobs;
pub mod albummerge;
pub mod albumpage;
pub mod auth;
pub mod beets;
pub mod config;
pub mod daemon;
pub mod decisions;
pub mod download;
pub mod filetags;
pub mod history;
pub mod ignored;
pub mod incomplete;
pub use jspf_sync_core::jspf;
pub mod lbcache;
pub mod lbhttp;
pub mod lbpush;
pub mod libscan;
pub mod local_settings;
pub mod matcher;
pub mod mbhttp;
pub mod mbtags;
pub mod missing;
pub mod navidrome;
pub mod pending;
pub mod picker;
pub mod prompt;
pub mod runner;
pub mod serve;
pub mod settings;
pub mod slskd;
pub mod source;
pub mod state;
pub mod sync;
