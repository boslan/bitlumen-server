#![forbid(unsafe_code)]

use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::extract::{Extension, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_core::Stream;
use ring::rand::{SecureRandom, SystemRandom};
use source_protocol::wire::ErrorBody;

use crate::mux::PeerAddr;

use super::{require_v1_device, V1RouteState};

const DOWNLOAD_DEFAULT: u64 = 20 * 1024 * 1024;
const DOWNLOAD_MAX: u64 = 200 * 1024 * 1024;
const DOWNLOAD_CHUNK: usize = 64 * 1024;
const POOL_BYTES: usize = 1024 * 1024;

fn random_pool() -> &'static Bytes {
    static POOL: OnceLock<Bytes> = OnceLock::new();
    POOL.get_or_init(|| {
        let mut buf = vec![0u8; POOL_BYTES];
        if SystemRandom::new().fill(&mut buf).is_err() {
            // Fallback deterministic PRNG keeps data incompressible even if OS RNG fails.
            let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
            for chunk in buf.as_chunks_mut::<8>().0 {
                state ^= state >> 12;
                state ^= state << 25;
                state ^= state >> 27;
                let word = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
                *chunk = word.to_le_bytes();
            }
        }
        Bytes::from(buf)
    })
}

fn parse_diag_bytes(uri: &Uri) -> Result<u64, &'static str> {
    let Some(query) = uri.query() else {
        return Ok(DOWNLOAD_DEFAULT);
    };
    let mut parsed: Option<u64> = None;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k == "bytes" && !v.is_empty() {
            let n = v.parse::<u64>().map_err(|_| "bytes")?;
            if n == 0 {
                return Err("bytes");
            }
            parsed = Some(n.min(DOWNLOAD_MAX));
            break;
        }
    }
    Ok(parsed.unwrap_or(DOWNLOAD_DEFAULT))
}

struct RandomPoolStream {
    pool: &'static Bytes,
    remaining: u64,
    offset: usize,
}

impl RandomPoolStream {
    fn new(bytes: u64) -> Self {
        Self {
            pool: random_pool(),
            remaining: bytes,
            offset: 0,
        }
    }
}

impl Stream for RandomPoolStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.remaining == 0 {
            return Poll::Ready(None);
        }
        let max_slice = self.pool.len() - self.offset;
        let n = (self.remaining as usize).min(DOWNLOAD_CHUNK).min(max_slice);
        let chunk = self.pool.slice(self.offset..self.offset + n);
        self.offset += n;
        if self.offset >= self.pool.len() {
            self.offset = 0;
        }
        self.remaining -= n as u64;
        Poll::Ready(Some(Ok(chunk)))
    }
}

fn stream_random_response(bytes: u64) -> Response {
    let mut out = HeaderMap::new();
    out.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/octet-stream"),
    );
    out.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    out.insert(header::CONTENT_LENGTH, header::HeaderValue::from(bytes));
    (
        StatusCode::OK,
        out,
        Body::from_stream(RandomPoolStream::new(bytes)),
    )
        .into_response()
}

pub(crate) async fn handle_v1_diag_download(
    State(st): State<V1RouteState>,
    peer: Option<Extension<PeerAddr>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(resp) = require_v1_device(&st, &headers, peer.map(|Extension(p)| p)).await {
        return *resp;
    }
    let bytes = match parse_diag_bytes(&uri) {
        Ok(n) => n,
        Err(field) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(ErrorBody::bad_field(field)),
            )
                .into_response()
        }
    };
    stream_random_response(bytes)
}

#[cfg(test)]
mod tests {
    use std::task::Poll;

    use super::*;

    #[test]
    fn parse_diag_bytes_respects_default_cap_and_invalid() {
        assert_eq!(
            parse_diag_bytes(&"/api/v1/diag/download".parse::<Uri>().expect("uri")),
            Ok(DOWNLOAD_DEFAULT)
        );
        assert_eq!(
            parse_diag_bytes(
                &"/api/v1/diag/download?bytes=131072&t=123"
                    .parse::<Uri>()
                    .expect("uri")
            ),
            Ok(131_072)
        );
        assert_eq!(
            parse_diag_bytes(
                &"/api/v1/diag/download?bytes=99999999999"
                    .parse::<Uri>()
                    .expect("uri")
            ),
            Ok(DOWNLOAD_MAX)
        );
        assert_eq!(
            parse_diag_bytes(&"/api/v1/diag/download?bytes=0".parse::<Uri>().expect("uri")),
            Err("bytes")
        );
        assert_eq!(
            parse_diag_bytes(
                &"/api/v1/diag/download?bytes=nope"
                    .parse::<Uri>()
                    .expect("uri")
            ),
            Err("bytes")
        );
    }

    #[test]
    fn random_pool_stream_yields_exact_incompressible_bytes() {
        let pool = random_pool();
        assert_eq!(pool.len(), POOL_BYTES);
        assert!(
            pool.windows(2).any(|w| w[0] != w[1]),
            "random pool must not be constant-byte compressible data"
        );

        let total = (POOL_BYTES as u64) + 1234;
        let mut stream = RandomPoolStream::new(total);
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut read = 0u64;
        loop {
            match Pin::new(&mut stream).poll_next(&mut cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    assert!(!chunk.is_empty() && chunk.len() <= DOWNLOAD_CHUNK);
                    read += chunk.len() as u64;
                }
                Poll::Ready(None) => break,
                other => panic!("unexpected poll result: {other:?}"),
            }
        }
        assert_eq!(read, total);
    }
}
