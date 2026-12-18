//! strm-scraper Rust 移植版（阶段一：地基）。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod auth;
pub mod config;
pub mod worker;
pub mod links;
pub mod folderart;
pub mod frames;
pub mod logs;
pub mod media;
pub mod mediaserver;
pub mod nfo;
pub mod picker;
pub mod probe;
pub mod scheduler;
pub mod specs;
pub mod state;
pub mod throttle;
pub mod thumbs;
pub mod watcher;
pub mod web;
