#![forbid(unsafe_code)]

mod range;

pub(crate) use range::content_type_for_path;

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use futures_core::Stream;

use crate::ffi::{CancelFlag, CancelOnDrop, Engine, FfiError, StreamHandle, StreamOpenOpts};
use crate::http_torrents::{HttpError, TorrentManager};
use crate::types::FileIndex;

use range::{hint_first_offset, parse_single_byte_range, ParsedRange};

type PendingReadFuture = Pin<Box<dyn Future<Output = Result<Vec<u8>, FfiError>> + Send>>;

const STREAM_CHUNK_BYTES: u64 = 512 * 1024;
const OPEN_STREAM_WAIT_MS: i64 = 90_000;

struct EngineByteStream {
    handle: StreamHandle,
    cancel_guard: CancelOnDrop,
    offset: u64,
    remaining: u64,
    pending: Option<PendingReadFuture>,
}

impl Stream for EngineByteStream {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.remaining == 0 || self.cancel_guard.flag().is_cancelled() {
            return Poll::Ready(None);
        }

        let remaining = self.remaining;
        let offset = self.offset;
        let handle = self.handle.clone();
        let cancel = self.cancel_guard.flag().clone();
        let fut = self.pending.get_or_insert_with(|| {
            let to_read = remaining.min(STREAM_CHUNK_BYTES) as usize;
            Box::pin(async move { handle.read_at(offset as i64, to_read, cancel).await })
        });

        match fut.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(res) => {
                self.pending = None;
                match res {
                    Ok(buf) if buf.is_empty() => Poll::Ready(None),
                    Ok(buf) => {
                        let n = buf.len() as u64;
                        self.offset += n;
                        self.remaining = self.remaining.saturating_sub(n);
                        Poll::Ready(Some(Ok(Bytes::from(buf))))
                    }
                    Err(err) => Poll::Ready(Some(Err(io::Error::other(err.to_string())))),
                }
            }
        }
    }
}

pub(crate) async fn serve_torrent_file_range(
    engine: &Engine,
    torrents: &TorrentManager,
    method: &Method,
    target: (&HeaderMap, &str, FileIndex),
) -> Result<Response, HttpError> {
    let (headers, hash, file_index) = target;
    serve_stream_file(
        &StreamBackend { engine, torrents },
        &StreamTarget {
            method,
            headers,
            hash,
            file_index,
        },
    )
    .await
}

struct StreamBackend<'a> {
    engine: &'a Engine,
    torrents: &'a TorrentManager,
}

struct StreamTarget<'a> {
    method: &'a Method,
    headers: &'a HeaderMap,
    hash: &'a str,
    file_index: FileIndex,
}

struct StreamResponseMeta<'a> {
    status: StatusCode,
    mime: &'a str,
    content_range: Option<String>,
    content_len: u64,
}

fn build_stream_response(meta: StreamResponseMeta<'_>, body: Body) -> Result<Response, HttpError> {
    let mut builder = Response::builder()
        .status(meta.status)
        .header(CONTENT_TYPE, meta.mime)
        .header("x-content-type-options", "nosniff")
        .header("content-security-policy", "sandbox")
        .header(ACCEPT_RANGES, "bytes")
        .header(CONTENT_LENGTH, meta.content_len.to_string());
    if let Some(range) = meta.content_range {
        builder = builder.header(CONTENT_RANGE, range);
    }
    builder
        .body(body)
        .map_err(|e| HttpError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn serve_stream_file(
    backend: &StreamBackend<'_>,
    target: &StreamTarget<'_>,
) -> Result<Response, HttpError> {
    backend.torrents.note_activity(target.hash).await;
    let range_hdr = target.headers.get(RANGE).and_then(|v| v.to_str().ok());
    let (first_offset, is_range) = hint_first_offset(range_hdr);
    if first_offset > 0 {
        backend.torrents.clear_prewarm(target.hash);
    }

    // Keeping CancelOnDrop in scope aborts bl_engine_open_stream if the client disconnects mid-wait.
    let cancel_flag = CancelFlag::new();
    let cancel_guard = CancelOnDrop::new(cancel_flag.clone());
    let handle = backend
        .engine
        .open_stream(StreamOpenOpts {
            link_or_hash: target.hash,
            file_index: target.file_index.as_i64(),
            first_offset,
            is_range,
            wait_ms: OPEN_STREAM_WAIT_MS,
            cancel: Some(cancel_flag),
        })
        .await?;

    let total_size = u64::try_from(handle.file_size()).unwrap_or(0);
    let mime = content_type_for_path(handle.file_path());
    let (status, range_out, offset, content_len) =
        match parse_single_byte_range(range_hdr, total_size) {
            ParsedRange::NoOverlap => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(CONTENT_RANGE, format!("bytes */{total_size}"))
                    .header(CONTENT_TYPE, "text/plain; charset=utf-8")
                    .body(Body::from("invalid range\n"))
                    .map_err(|e| HttpError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
            }
            ParsedRange::Invalid | ParsedRange::None => (StatusCode::OK, None, 0, total_size),
            ParsedRange::Single(r) => (
                StatusCode::PARTIAL_CONTENT,
                Some(format!(
                    "bytes {}-{}/{}",
                    r.start, r.end_inclusive, total_size
                )),
                r.start,
                r.end_inclusive - r.start + 1,
            ),
        };

    let meta = StreamResponseMeta {
        status,
        mime,
        content_range: range_out,
        content_len,
    };
    if *target.method == Method::HEAD {
        return build_stream_response(meta, Body::empty());
    }
    let body = Body::from_stream(EngineByteStream {
        handle,
        cancel_guard,
        offset,
        remaining: content_len,
        pending: None,
    });
    build_stream_response(meta, body)
}
