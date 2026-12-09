//! IPC and Windows helpers for clients that never own download state.
#![cfg_attr(not(test), warn(clippy::undocumented_unsafe_blocks))]

pub use hls_protocol::*;
pub mod cached_ipc;
pub mod core_ipc;
pub mod core_spawn;
pub mod credential_vault;
pub mod file_transfer;
pub mod instance;
pub mod media_ext;
pub mod profile_paths;
pub mod request_validation;
pub mod runtime_log;
pub mod tray;
pub mod update_install;
pub mod url_credentials;
pub mod window_util;
pub use cached_ipc::CachedCoreIpcClient;
pub use core_ipc::*;
pub use core_spawn::*;
pub use credential_vault::CredentialVault;
pub use instance::{
    claim_v7_instance, claim_v7_presenter_instance, is_already_running_error, lock_core_launch,
    CoreLaunchGuard,
};
pub use media_ext::download_category;
pub use profile_paths::{
    clear_user_shutdown, default_v7_database_path, default_v7_download_dir,
    is_user_shutdown_active, portable_v7_root, portable_v7_root_from, record_user_shutdown,
    user_shutdown_marker_path,
};
pub use request_validation::canonical_resource_key;
pub use runtime_log::{init_runtime_log, record_runtime_log};
pub use tray::{
    completion_sound, notify_minimized_to_tray, show_notification, spawn_tray, update_tray_state,
    TrayAction, TrayMenuState,
};
pub use window_util::*;
