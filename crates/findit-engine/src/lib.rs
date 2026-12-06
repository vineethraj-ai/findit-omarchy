//! Headless Findit engine (`engine/src/{engine,walk,search,env,log,watch_stub}.zig`
//! plus the engine-bound halves of `content.zig`, `volumes.zig`, `repo.zig`,
//! `history.zig`).
//!
//! Layout deviation from `docs/RUST_REWRITE_PLAN.md` §4 (reported at CP3a): the
//! plan placed `walk`/`search`/`engine` in `findit-core`, but the S2 layout put
//! the tag and volume tables in `findit-sys` and the SQLite stores in
//! `findit-store`, both of which depend on `findit-core`. The engine therefore
//! lives one crate up. It stays `#![forbid(unsafe_code)]`; every syscall it
//! needs comes from `findit-sys` or `std`.

#![forbid(unsafe_code)]

pub mod content_indexer;
pub mod engine;
pub mod env;
pub mod fsevents;
pub mod live;
pub mod live_service;
pub mod log;
pub mod overlap;
pub mod search;
pub mod status;
pub mod volumes;
pub mod walk;
pub mod watch;

pub use engine::{Engine, EngineError, Options};
pub use search::{Hit, SearchResult, Span};
pub use status::{IndexState, Status, StatusCb};
