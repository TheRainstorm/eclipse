//! Orchestration: configuration, signaling, and the session state machine.

mod private_file;
mod listen_socket;
pub mod config;
pub mod config_file;
mod profile_storage;
pub mod service_profile;
pub mod time;
pub mod video_options;
pub mod controller;
pub mod display_frames;
pub mod frame_trace;
pub mod video_e2e;
mod video_receiver;
pub mod error;
pub mod media;
pub mod bitrate;
pub mod network_loss;
pub mod native_pairing;
pub mod native_discovery;
pub mod native_lan_store;
pub mod native_lan;
pub mod native_controller;
pub mod capabilities;
pub mod native;
pub mod native_loopback;
pub mod virtual_display;
pub mod direct_ice;
pub mod native_signaling;
pub mod internet;
pub mod native_input;
mod native_control;
pub mod native_virtual_display;
pub mod native_cursor;
mod native_clipboard;
mod native_audio;
mod native_media;
mod native_diagnostics;
mod native_tasks;
mod network_probe;
pub mod connection_info;
pub mod device_trust;
mod pairing_password;
pub mod device_auth;
pub mod device_channel;
pub mod shared_host;
pub mod connection_history;
pub mod stream_performance;
pub mod connection_notice;
pub mod host_runtime;
pub mod service_admin;
pub mod host_admin;
pub mod host_input;
pub mod host_lock;
pub mod remote_privacy;
pub mod device_book;
pub mod client_settings;
pub mod device_internet;
pub mod device_profile;
#[cfg(test)]
mod device_network_tests;
mod decode_gate;
mod decode_backlog;
mod diagnostic_writer;
mod test_loss;
mod srtp_policy;
pub mod session;
pub mod session_diagnostics;

pub use config::Config;
pub use error::CoreError;
pub use session::{Role, Session, SessionState};


/// Select a process-wide rustls CryptoProvider. Both `ring` and `aws-lc-rs`
/// can be enabled transitively, in which case rustls refuses to guess.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub mod rtx;

pub mod screen_control;

pub mod cursor;
pub mod clipboard;

mod congestion;

pub mod link_metrics;
pub mod frame_cadence;
pub mod frame_continuity;
pub mod native_timing;
pub mod native_displays;
mod native_video;
mod video_pacing;
mod native_fec;
mod av1_rtp;
mod pyrowave_rtp;

#[cfg(windows)]
mod video_timing;

pub mod input_ownership;
pub mod tailscale;

pub mod native_gamepad;

pub mod native_quality;
pub mod native_color;
pub mod video_enhance;
pub mod ai_models;
pub mod chat;
pub mod local_workspace;

pub mod pipeline_trace;
mod socket_trace;
mod native_io;
#[cfg(any(windows,test))]
pub mod native_qos;
pub mod wlan_streaming;

mod latest_capture;
pub mod capture_overlap;
#[cfg(any(windows,test))]
mod shared_capture;

pub mod hotkeys;

pub mod plugins;
pub mod plugin_backend;

pub mod stream_ports;
pub mod firewall;
pub mod file_transfer;
pub mod port_forward;
