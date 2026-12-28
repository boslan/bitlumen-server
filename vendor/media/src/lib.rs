#![forbid(unsafe_code)]

pub mod bin_resolve;
pub mod codecs;
pub mod fmp4;
pub mod hls;
pub mod keyframes;
pub mod play_mode;
pub mod subtitles;

pub use bin_resolve::{
    build_android_ld_library_path, configure_tokio_media_cmd, read_stream_capped,
    resolve_media_binary_in, resolve_media_binary_with, resolve_tool_binary, MediaTargetOs,
};
