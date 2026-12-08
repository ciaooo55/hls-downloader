#![cfg_attr(not(test), warn(clippy::undocumented_unsafe_blocks))]

mod atomic_replace;
mod av_scan;
pub mod cast;
mod category;
mod checksum;
mod clipboard;
mod connection_parts;
use hls_client::core_ipc;
use hls_protocol::contract;
mod core_runtime;
mod core_server;
mod core_service;
use hls_client::core_spawn;
mod crawl;
use hls_protocol::crawl_contract;
mod credentials;
mod crypto_lite;
mod curl_import;
mod curl_slots;
mod download_worker;
mod duplicate;
mod ftp_engine;
mod harvest;
mod http_engine;
mod job_object;
mod url_credentials;
use hls_client::instance;
mod link_file;
mod local_time;
mod media;
use hls_client::media_ext;
mod media_proxy;
mod metalink;
mod mirrors;
mod motw;
#[cfg(test)]
#[path = "../../native_clients/src/native_host/mod.rs"]
mod native_host;
#[cfg(test)]
pub use native_host::run as run_native_host;
mod native_host_registration;
mod net_policy;
mod output_path;
mod playback;
mod player;
mod player_thumbnail;
mod power_action;
use hls_client::profile_paths;
mod progress_facts;
mod progress_relay;
mod progress_writer;
mod proxy_tunnel;
mod range_cache;
mod recognize;
use hls_client::runtime_log;
mod sftp_engine;
mod sftp_live;
mod site_rules;
mod sleep_inhibit;
mod startup;
mod store;
mod subtitle_audio_source;
mod subtitle_translate;
mod task_control;
mod task_export;
use hls_client::tray;
mod updater;
mod win_reg;
use hls_client::window_util;
mod zip_preview;

pub use clipboard::{
    all_urls as clipboard_all_urls, download_urls as clipboard_download_urls,
    first_url as clipboard_first_url, looks_like_download_url, read_text as read_clipboard,
    write_files as write_clipboard_files, write_text as write_clipboard,
};
pub use contract::{
    AvScanStatus, CastDeviceInfo, ConnectionPart, CoreCommand, CoreEvent, EventEnvelope,
    HarvestCandidate, MediaPushRequest, MirrorStatus, PlayerTrack, QueueProfile, ResourceKind,
    ResourceOffer, StreamVariant, TaskFailure, TaskSnapshot, TaskSpec, ZipEntryPreview, ZipPreview,
    DEFAULT_QUEUE_ID, LEGAL_TERMS_VERSION, V7_PROTOCOL_NAME, V7_PROTOCOL_VERSION,
};
pub use core_ipc::{
    default_core_bind, hello_request, serve_tcp_listener, tcp_loopback_enabled, v7_pipe_name,
    CoreIpcClient, CorePipeRequest, CorePipeResponse, PlayerEmbed, V7_PIPE_NAME, V7_TCP_PORT,
};
#[cfg(windows)]
pub use core_ipc::{NamedPipeClient, NamedPipeServer, NamedPipeStopHandle};
pub use core_runtime::CoreRuntime;
pub use core_server::CoreServer;
pub use core_service::PersistentCore;
pub use core_spawn::{install_root, locate_core_executable, spawn_core};
pub use core_spawn::{locate_desktop_executable, spawn_desktop_ui};
pub use crawl_contract::{CrawlProject, CrawlRequest, CrawlResource, CrawlSpec};
pub use credentials::{
    apply_replay_json, apply_replay_json_for, with_replay_json, CredentialVault,
};
pub use curl_import::{parse_curl_command, CurlDownload};
pub use download_worker::{CoreCoordinator, CoreSettings, TaskPaths};
pub use harvest::{harvest_html, harvest_html_filtered, HarvestLink};
pub use hls_client::file_transfer::{begin_file_drag, completed_file_drag, hdrop_bytes};
pub use http_engine::{run_job, run_job_report, EngineError, HttpMirrorReport, HttpRunReport};
pub use instance::{claim_v7_instance, claim_v7_presenter_instance, is_already_running_error};
pub use media_ext::download_category;
pub use metalink::{looks_like_metalink, parse_metalink};
pub use native_host_registration::{
    prepare_packaged_native_host_manifests, register_packaged_native_host,
    register_packaged_native_host_for_sid, unregister_packaged_native_host,
    unregister_packaged_native_host_for_sid,
};
pub use player::{run_player_process, PLAYER_WINDOW_TITLE};
pub use profile_paths::{
    clear_user_shutdown, default_v7_database_path, default_v7_download_dir,
    is_user_shutdown_active, record_user_shutdown, user_shutdown_marker_path,
};
pub use recognize::{classify_url, kind_label, probe_url};
pub use runtime_log::{init_runtime_log, record_runtime_log};
pub use site_rules::{format_site_rules, parse_site_rules, upsert_site_rule, SiteRule};
pub use store::{CoreStore, CURRENT_SCHEMA_VERSION};
pub use task_export::export_tasks;
pub use tray::{
    completion_sound, show_notification, spawn_tray, update_tray_state, TrayAction, TrayMenuState,
};
pub use updater::{
    check_for_update, check_for_update_with_proxy, download_installer,
    download_installer_with_proxy, is_newer_version, UpdateInfo, CURRENT_VERSION,
};
pub use window_util::{
    activate_window_by_title, begin_caption_drag, center_window_by_title,
    hide_window_from_taskbar_by_title, os_reduce_motion, window_handle_by_title,
    window_work_area_size_by_title,
};
