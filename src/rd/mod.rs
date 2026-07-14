//! Remote desktop mode: stream a Wayland screen to a viewer window and inject
//! the viewer's keyboard/mouse back into the captured session.
//!
//! `rd-server` runs on the machine to be controlled (wlroots-family compositor
//! required for wlr-screencopy; works headless under e.g. `sway` or `cage`).
//! `rd-client` opens a native Wayland window showing the remote screen.

pub mod capture;
pub mod encode;
#[cfg(feature = "portal-capture")]
pub mod portal;
pub mod server;
pub mod viewer;
