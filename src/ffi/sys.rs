use std::error::Error;
use std::ffi::{CStr, CString};
use std::fmt::{self, Display, Formatter};
use std::os::raw::{c_char, c_int};
use std::ptr;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::task::JoinError;

use crate::types::TorrentFileStat;

#[repr(C)]
pub(super) struct BlEngine {
    _private: [u8; 0],
}

#[repr(C)]
pub(super) struct BlStream {
    _private: [u8; 0],
}

/// FFI status code matching `bl_status_t` in `engine_ffi.h`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub(crate) enum BlStatus {
    Ok = 0,
    Invalid = 1,
    NotFound = 2,
    Timeout = 3,
    Cancelled = 4,
    Internal = 5,
}

impl BlStatus {
    pub(super) fn from_raw(code: i32) -> Self {
        match code {
            0 => Self::Ok,
            1 => Self::Invalid,
            2 => Self::NotFound,
            3 => Self::Timeout,
            4 => Self::Cancelled,
            _ => Self::Internal,
        }
    }
}

/// Per-instance memory trim mode matching `bl_trim_mode` in `engine_ffi.h`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
#[allow(dead_code)]
pub(crate) enum TrimMode {
    HeapOnly = 0,
    EvictToLimit = 1,
    EvictPieces = 2,
    DropIdleAndEvict = 3,
}

extern "C" {
    pub(super) fn bl_engine_start(
        config_json: *const c_char,
        out_engine: *mut *mut BlEngine,
        out_err: *mut *mut c_char,
    ) -> i32;
    pub(super) fn bl_engine_begin_stop(engine: *mut BlEngine);
    pub(super) fn bl_engine_stop(engine: *mut BlEngine);
    pub(super) fn bl_engine_add(
        engine: *mut BlEngine,
        link: *const c_char,
        title: *const c_char,
        out_json: *mut *mut c_char,
        out_err: *mut *mut c_char,
    ) -> i32;
    pub(super) fn bl_engine_upload(
        engine: *mut BlEngine,
        torrent_bytes: *const u8,
        len: usize,
        title: *const c_char,
        out_json: *mut *mut c_char,
        out_err: *mut *mut c_char,
    ) -> i32;
    pub(super) fn bl_engine_get(
        engine: *mut BlEngine,
        hash: *const c_char,
        wait_ms: i64,
        cancel_flag: *const u8,
        out_json: *mut *mut c_char,
        out_err: *mut *mut c_char,
    ) -> i32;
    pub(super) fn bl_engine_list(
        engine: *mut BlEngine,
        out_json: *mut *mut c_char,
        out_err: *mut *mut c_char,
    ) -> i32;
    pub(super) fn bl_engine_remove(
        engine: *mut BlEngine,
        hash: *const c_char,
        out_err: *mut *mut c_char,
    ) -> i32;
    pub(super) fn bl_engine_open_stream(
        engine: *mut BlEngine,
        link_or_hash: *const c_char,
        file_index: i64,
        first_offset: i64,
        is_range: c_int,
        wait_ms: i64,
        cancel_flag: *const u8,
        out_stream: *mut *mut BlStream,
        out_file_size: *mut i64,
        out_file_path: *mut *mut c_char,
        out_err: *mut *mut c_char,
    ) -> i32;
    pub(super) fn bl_engine_read_stream(
        stream: *mut BlStream,
        offset: i64,
        buf: *mut u8,
        len: usize,
        cancel_flag: *const u8,
        out_read: *mut usize,
        out_err: *mut *mut c_char,
    ) -> i32;
    pub(super) fn bl_engine_close_stream(stream: *mut BlStream);
    pub(super) fn bl_engine_health(
        engine: *mut BlEngine,
        out_json: *mut *mut c_char,
        out_err: *mut *mut c_char,
    ) -> i32;
    pub(super) fn bl_engine_export_torrent(
        engine: *mut BlEngine,
        hash: *const c_char,
        out_bytes: *mut *mut u8,
        out_len: *mut usize,
        out_err: *mut *mut c_char,
    ) -> i32;
    pub(super) fn bl_bytes_free(bytes: *mut u8);
    pub(super) fn bl_engine_export_peers(
        engine: *mut BlEngine,
        hash: *const c_char,
        out_json: *mut *mut c_char,
        out_err: *mut *mut c_char,
    ) -> i32;
    pub(super) fn bl_engine_connect_peers(
        engine: *mut BlEngine,
        hash: *const c_char,
        peers_json: *const c_char,
        out_err: *mut *mut c_char,
    ) -> i32;
    pub(super) fn bl_engine_set_torrent_max_connections(
        engine: *mut BlEngine,
        hash: *const c_char,
        max_connections: i32,
        out_err: *mut *mut c_char,
    ) -> i32;
    pub(super) fn bl_engine_update_limits(
        engine: *mut BlEngine,
        config_json: *const c_char,
        out_err: *mut *mut c_char,
    ) -> i32;
    pub(super) fn bl_engine_trim_instance(
        engine: *mut BlEngine,
        mode: i32,
        out_err: *mut *mut c_char,
    ) -> i32;
    pub(super) fn bl_engine_payload_bytes() -> i64;
    #[cfg(target_os = "android")]
    pub(super) fn bl_engine_trim_memory(aggressive: c_int) -> c_int;
    pub(super) fn bl_string_free(s: *mut c_char);
}

#[derive(Debug, Clone)]
pub(crate) struct FfiError {
    pub(crate) code: BlStatus,
    pub(crate) message: String,
}

impl Display for FfiError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "engine error ({:?}): {}", self.code, self.message)
    }
}

impl Error for FfiError {}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct EngineConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) trackers_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mem_total_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mem_per_torrent_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) readahead_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) peer_listen: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) peer_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dht: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) utp: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) utp_fallback: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) upload_kbit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) download_kbit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) connections: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) conns_per_torrent: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dials_per_sec: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tick_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) deadline_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) idle_min: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) enable_upnp: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) enable_natpmp: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) soft_keep_head: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) head_keep_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tail_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) recv_buf_kb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) send_buf_kb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) persist_records: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) disable_idle_drop: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) restore_records: Option<bool>,
}

/// Live runtime limits patch sent to `bl_engine_update_limits`.
#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct EngineLimitsPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mem_total_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mem_per_torrent_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) readahead_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) upload_kbit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) download_kbit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) connections: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) conns_per_torrent: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) idle_min: Option<i64>,
}

/// Typed engine health snapshot returned by `bl_engine_health`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub(crate) struct EngineHealth {
    #[serde(default)]
    pub(crate) ok: bool,
    #[serde(default)]
    pub(crate) torrents: u64,
    #[serde(default)]
    pub(crate) readers: u64,
    #[serde(default)]
    pub(crate) down_bytes_per_sec: u64,
    #[serde(default)]
    pub(crate) up_bytes_per_sec: u64,
    #[serde(default)]
    pub(crate) payload_bytes: u64,
}

/// Typed status snapshot returned by `bl_engine_{add,upload,get,list}`.
///
/// Every numeric/string/list field defaults because C++ `put_positive` omits zero values.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub(crate) struct EngineTorrentStatus {
    #[serde(default)]
    pub(crate) hash: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) stat: i64,
    #[serde(default)]
    pub(crate) stat_string: String,
    #[serde(default)]
    pub(crate) timestamp: i64,
    #[serde(default)]
    pub(crate) torrent_size: i64,
    #[serde(default)]
    pub(crate) loaded_size: i64,
    #[serde(default)]
    pub(crate) preloaded_bytes: i64,
    #[serde(default)]
    pub(crate) download_speed: f64,
    #[serde(default)]
    pub(crate) upload_speed: f64,
    #[serde(default)]
    pub(crate) total_peers: i64,
    #[serde(default)]
    pub(crate) pending_peers: i64,
    #[serde(default)]
    pub(crate) active_peers: i64,
    #[serde(default)]
    pub(crate) connected_seeders: i64,
    #[serde(default)]
    pub(crate) half_open_peers: i64,
    #[serde(default)]
    pub(crate) bytes_written: i64,
    #[serde(default)]
    pub(crate) bytes_written_data: i64,
    #[serde(default)]
    pub(crate) bytes_read: i64,
    #[serde(default)]
    pub(crate) bytes_read_data: i64,
    #[serde(default)]
    pub(crate) bytes_read_useful_data: i64,
    #[serde(default)]
    pub(crate) pieces_dirtied_good: i64,
    #[serde(default)]
    pub(crate) pieces_dirtied_bad: i64,
    #[serde(default)]
    pub(crate) active_readers: u64,
    #[serde(default)]
    pub(crate) file_stats: Vec<TorrentFileStat>,
}

impl EngineTorrentStatus {
    pub(crate) fn effective_loaded_bytes(&self) -> i64 {
        let raw = [
            self.loaded_size,
            self.bytes_read_useful_data,
            self.bytes_read_data,
            self.bytes_read,
        ]
        .into_iter()
        .find(|&n| n > 0)
        .unwrap_or(0);
        if self.torrent_size > 0 {
            raw.min(self.torrent_size)
        } else {
            raw
        }
    }
}

pub(super) fn to_cstr(s: &str, label: &str) -> Result<CString, FfiError> {
    CString::new(s).map_err(|_| FfiError {
        code: BlStatus::Invalid,
        message: format!("{label} contains interior NUL byte"),
    })
}

pub(super) fn take_owned_string(ptr: *mut c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` is a valid NUL-terminated string allocated by `engine_ffi.cpp`.
    let out = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: Paired free in `engine_ffi.cpp`.
    unsafe { bl_string_free(ptr) };
    Some(out)
}

pub(super) fn check_rc(rc: i32, err_ptr: *mut c_char) -> Result<(), FfiError> {
    let err_msg = take_owned_string(err_ptr);
    let status = BlStatus::from_raw(rc);
    if status == BlStatus::Ok {
        return Ok(());
    }
    Err(FfiError {
        code: status,
        message: err_msg.unwrap_or_else(|| "unknown FFI error".to_string()),
    })
}

pub(super) fn parse_owned_typed<T: DeserializeOwned>(ptr: *mut c_char) -> Result<T, FfiError> {
    let text = take_owned_string(ptr).ok_or_else(|| FfiError {
        code: BlStatus::Internal,
        message: "FFI returned null JSON string".to_string(),
    })?;
    serde_json::from_str(&text).map_err(|e| FfiError {
        code: BlStatus::Internal,
        message: format!("invalid FFI JSON: {e}"),
    })
}

pub(super) fn join_err(e: &JoinError) -> FfiError {
    FfiError {
        code: BlStatus::Internal,
        message: format!("FFI blocking task failed: {e}"),
    }
}

pub(super) fn null_char_ptr() -> *const c_char {
    ptr::null()
}
