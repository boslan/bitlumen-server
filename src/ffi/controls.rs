use std::os::raw::c_char;
use std::ptr;
use std::slice;

use super::sys::{
    bl_bytes_free, bl_engine_connect_peers, bl_engine_export_peers, bl_engine_export_torrent,
    bl_engine_payload_bytes, bl_engine_set_torrent_max_connections, bl_engine_trim_instance,
    bl_engine_update_limits, check_rc, parse_owned_typed, to_cstr, BlStatus, EngineLimitsPatch,
    FfiError, TrimMode,
};
use super::Engine;
use crate::types::PeerEndpoint;

impl Engine {
    pub(crate) async fn export_torrent(&self, hash: &str) -> Result<Vec<u8>, FfiError> {
        let c_hash = to_cstr(hash, "hash")?;
        self.run_blocking(move |engine_ptr| {
            let mut out_bytes: *mut u8 = ptr::null_mut();
            let mut out_len: usize = 0;
            let mut out_err: *mut c_char = ptr::null_mut();
            // SAFETY: `run_blocking` moves a `CallGuard` into this closure, keeping `engine_ptr` alive;
            // the C strings are owned by the closure.
            let rc = unsafe {
                bl_engine_export_torrent(
                    engine_ptr.as_ptr(),
                    c_hash.as_ptr(),
                    &mut out_bytes,
                    &mut out_len,
                    &mut out_err,
                )
            };
            if let Err(e) = check_rc(rc, out_err) {
                if !out_bytes.is_null() {
                    // SAFETY: Allocated by C++ FFI via malloc.
                    unsafe { bl_bytes_free(out_bytes) };
                }
                return Err(e);
            }
            if out_bytes.is_null() {
                return Ok(Vec::new());
            }
            // SAFETY: `out_bytes` is non-null with `out_len` valid bytes from C++.
            let copied = unsafe { slice::from_raw_parts(out_bytes, out_len) }.to_vec();
            // SAFETY: Paired free in `engine_ffi.cpp`.
            unsafe { bl_bytes_free(out_bytes) };
            Ok(copied)
        })
        .await
    }

    pub(crate) async fn export_peers(&self, hash: &str) -> Result<Vec<PeerEndpoint>, FfiError> {
        let c_hash = to_cstr(hash, "hash")?;
        self.run_blocking(move |engine_ptr| {
            let mut out_json: *mut c_char = ptr::null_mut();
            let mut out_err: *mut c_char = ptr::null_mut();
            // SAFETY: `run_blocking` moves a `CallGuard` into this closure, keeping `engine_ptr` alive;
            // the C strings are owned by the closure.
            let rc = unsafe {
                bl_engine_export_peers(
                    engine_ptr.as_ptr(),
                    c_hash.as_ptr(),
                    &mut out_json,
                    &mut out_err,
                )
            };
            check_rc(rc, out_err)?;
            parse_owned_typed(out_json)
        })
        .await
    }

    pub(crate) async fn connect_peers(
        &self,
        hash: &str,
        peers: &[PeerEndpoint],
    ) -> Result<(), FfiError> {
        if peers.is_empty() {
            return Ok(());
        }
        let c_hash = to_cstr(hash, "hash")?;
        let peers_json = serde_json::to_string(peers).map_err(|e| FfiError {
            code: BlStatus::Invalid,
            message: format!("serialize peers: {e}"),
        })?;
        let c_peers = to_cstr(&peers_json, "peers_json")?;
        self.run_blocking(move |engine_ptr| {
            let mut out_err: *mut c_char = ptr::null_mut();
            // SAFETY: `run_blocking` moves a `CallGuard` into this closure, keeping `engine_ptr` alive;
            // the C strings are owned by the closure.
            let rc = unsafe {
                bl_engine_connect_peers(
                    engine_ptr.as_ptr(),
                    c_hash.as_ptr(),
                    c_peers.as_ptr(),
                    &mut out_err,
                )
            };
            check_rc(rc, out_err)
        })
        .await
    }

    pub(crate) async fn set_torrent_max_connections(
        &self,
        hash: &str,
        max_conns: i32,
    ) -> Result<(), FfiError> {
        let c_hash = to_cstr(hash, "hash")?;
        self.run_blocking(move |engine_ptr| {
            let mut out_err: *mut c_char = ptr::null_mut();
            // SAFETY: `run_blocking` moves a `CallGuard` into this closure, keeping `engine_ptr` alive;
            // the C strings are owned by the closure.
            let rc = unsafe {
                bl_engine_set_torrent_max_connections(
                    engine_ptr.as_ptr(),
                    c_hash.as_ptr(),
                    max_conns,
                    &mut out_err,
                )
            };
            check_rc(rc, out_err)
        })
        .await
    }

    pub(crate) async fn trim_memory(&self, mode: TrimMode) -> Result<(), FfiError> {
        self.run_blocking(move |engine_ptr| {
            let mut out_err: *mut c_char = ptr::null_mut();
            // SAFETY: `run_blocking` moves a `CallGuard` into this closure, keeping `engine_ptr` alive.
            let rc =
                unsafe { bl_engine_trim_instance(engine_ptr.as_ptr(), mode as i32, &mut out_err) };
            check_rc(rc, out_err)
        })
        .await
    }

    pub(crate) async fn update_limits(&self, limits: &EngineLimitsPatch) -> Result<(), FfiError> {
        let json = serde_json::to_string(limits).map_err(|e| FfiError {
            code: BlStatus::Invalid,
            message: format!("serialize limits: {e}"),
        })?;
        let c_cfg = to_cstr(&json, "config_json")?;
        self.run_blocking(move |engine_ptr| {
            let mut out_err: *mut c_char = ptr::null_mut();
            // SAFETY: `run_blocking` moves a `CallGuard` into this closure, keeping `engine_ptr` alive;
            // the C strings are owned by the closure.
            let rc = unsafe {
                bl_engine_update_limits(engine_ptr.as_ptr(), c_cfg.as_ptr(), &mut out_err)
            };
            check_rc(rc, out_err)
        })
        .await
    }
}

pub(crate) fn payload_bytes() -> i64 {
    // SAFETY: `bl_engine_payload_bytes` performs a single lock-free atomic load.
    unsafe { bl_engine_payload_bytes() }
}
