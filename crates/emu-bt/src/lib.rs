//! Bluetooth Low Energy relay between Android and the Windows adapter.
//!
//! The Windows backend is [`scanner`] and [`link`]. Everything else is portable:
//! advertisement parsing in [`advert`] and [`device`], and the measurements used
//! to judge the backend against a real Muse in [`continuity`] and [`muse`].

pub mod advert;
pub mod continuity;
pub mod device;
#[cfg(windows)]
pub mod link;
pub mod muse;
#[cfg(windows)]
pub mod scanner;
