//! Request and answer bodies: reading a request within its cap, and what the service sends back.

use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures::stream::{BoxStream, Stream, StreamExt, TryStreamExt};
use http_body_util::BodyExt;
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::header::HeaderMap;
use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::time::Instant;
use tokio_util::io::ReaderStream;

use super::connection::{Connection, FileSend};
use super::{DISCARD_MAX_BYTES, MAX_BODY_BYTES};
use crate::favorites::favorites_file::without_lone_surrogates;

/// Bytes of a file read at a time.
const FILE_CHUNK_BYTES: usize = 64 * 1024;

/// An answer that refuses the request: its status and the `error` code in its JSON.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{code}")]
pub(super) struct HttpError {
    pub status: u16,
    pub code: &'static str,
    /// The connection is closed once this answer is sent: the rest of the request is not read.
    pub closes: bool,
}

impl HttpError {
    pub fn new(status: u16, code: &'static str) -> Self {
        HttpError {
            status,
            code,
            closes: false,
        }
    }
}

/// `throw new HttpError(status, code)`.
pub(super) fn http_error(status: u16, code: &'static str) -> anyhow::Error {
    HttpError::new(status, code).into()
}

fn too_large(closes: bool) -> anyhow::Error {
    HttpError {
        closes,
        ..HttpError::new(413, "too-large")
    }
    .into()
}

/// How much of a body with a cap of `max` bytes is read before it is given up (see [`DISCARD_MAX_BYTES`]).
pub fn discard_limit(max: usize) -> usize {
    DISCARD_MAX_BYTES.min(max.saturating_mul(4).saturating_add(1024 * 1024))
}

/// The body of the request being answered. It is read at most once.
pub(super) struct RequestBody {
    incoming: Option<Incoming>,
    /// `Content-Length`; 0 without one (a chunked body, or none).
    declared: u64,
    /// When the whole request must have arrived.
    deadline: Instant,
    connection: Arc<Connection>,
}

impl RequestBody {
    pub fn new(
        incoming: Incoming,
        headers: &HeaderMap,
        deadline: Instant,
        connection: Arc<Connection>,
    ) -> Self {
        RequestBody {
            incoming: Some(incoming),
            declared: headers
                .get(hyper::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(0),
            deadline,
            connection,
        }
    }

    /// A request body of at most `max` bytes. Longer: nothing more is kept, the rest is read up to
    /// discard_limit(max) so the caller gets the answer, and the request is refused with 413. Past
    /// discard_limit(max) the 413 closes the connection.
    pub async fn read(&mut self, max: usize) -> anyhow::Result<Vec<u8>> {
        let limit = discard_limit(max);
        let mut over = self.declared > max as u64;
        // A declared length past what will be read: refused at once, and the connection closed so the rest is not
        // read.
        if self.declared > limit as u64 {
            return Err(too_large(true));
        }
        let Some(mut incoming) = self.incoming.take() else {
            return Ok(Vec::new());
        };
        let mut kept: Vec<u8> = Vec::new();
        let mut size = 0usize;
        loop {
            let frame = match tokio::time::timeout_at(self.deadline, incoming.frame()).await {
                Ok(Some(Ok(frame))) => frame,
                Ok(None) => break,
                Ok(Some(Err(err))) => {
                    // The caller went away while its too-long body was being thrown away: there is no one to answer.
                    if over {
                        break;
                    }
                    return Err(err.into());
                }
                Err(_) => {
                    // A slow sender must not hold a connection for minutes (Node's `requestTimeout`).
                    self.connection.destroy();
                    if over {
                        break;
                    }
                    anyhow::bail!("the request took too long to arrive");
                }
            };
            let Ok(chunk) = frame.into_data() else {
                continue;
            };
            size += chunk.len();
            if size > max {
                over = true;
                kept = Vec::new();
                // Enough read: the answer closes the connection (HttpError.closes).
                if size > limit {
                    return Err(too_large(true));
                }
                continue;
            }
            if !over {
                kept.extend_from_slice(&chunk);
            }
        }
        if over {
            return Err(too_large(false));
        }
        Ok(kept)
    }

    /// The body as a JSON object of at most `max` bytes (default MAX_BODY_BYTES); an empty body is `{}`.
    pub async fn read_json(&mut self, max: Option<usize>) -> anyhow::Result<Value> {
        let raw = self.read(max.unwrap_or(MAX_BODY_BYTES)).await?;
        if raw.is_empty() {
            return Ok(Value::Object(Map::new()));
        }
        let text = String::from_utf8_lossy(&raw);
        // PORT-NOTE: JSON.parse takes half a surrogate pair (a title a TypeScript client cut in the middle of an emoji);
        // serde_json refuses the whole body, which would fail that client's sync each time. It is read as U+FFFD.
        serde_json::from_str::<Value>(&text)
            .or_else(|_| serde_json::from_str::<Value>(&without_lone_surrogates(&text)))
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| http_error(400, "bad-json"))
    }

    /// Read and drop what the answer did not need of the request, beside the answer (Node does so for every request
    /// left unread): the caller is still sending it, and the connection cannot be used again before its end.
    pub fn drain(mut self) {
        let Some(mut incoming) = self.incoming.take() else {
            return;
        };
        if incoming.is_end_stream() {
            return;
        }
        tokio::spawn(async move {
            loop {
                match tokio::time::timeout_at(self.deadline, incoming.frame()).await {
                    Ok(Some(Ok(_))) => {}
                    Ok(_) => return,
                    Err(_) => return self.connection.destroy(),
                }
            }
        });
    }
}

enum Content {
    Empty,
    Bytes(Option<Bytes>),
    File {
        stream: BoxStream<'static, io::Result<Bytes>>,
        left: u64,
        /// Counts the download until it ends, however it ends.
        _send: Option<FileSend>,
    },
}

/// The body of an answer. Dropped when the answer has gone out (or never will).
pub(super) struct AnswerBody {
    content: Content,
    connection: Arc<Connection>,
}

impl AnswerBody {
    pub fn bytes(data: impl Into<Bytes>, connection: &Arc<Connection>) -> Self {
        let data: Bytes = data.into();
        AnswerBody {
            content: if data.is_empty() {
                Content::Empty
            } else {
                Content::Bytes(Some(data))
            },
            connection: connection.clone(),
        }
    }

    /// `length` bytes of a file from `start`. A file that cannot be read (any more) breaks the connection: the answer's
    /// head may be out already.
    pub fn file(
        file: PathBuf,
        start: u64,
        length: u64,
        send: Option<FileSend>,
        connection: &Arc<Connection>,
    ) -> Self {
        let open = async move {
            let mut handle = tokio::fs::File::open(&file).await?;
            if start > 0 {
                handle.seek(io::SeekFrom::Start(start)).await?;
            }
            Ok::<_, io::Error>(ReaderStream::with_capacity(
                handle.take(length),
                FILE_CHUNK_BYTES,
            ))
        };
        AnswerBody {
            content: if length == 0 {
                Content::Empty
            } else {
                Content::File {
                    stream: futures::stream::once(open).try_flatten().boxed(),
                    left: length,
                    _send: send,
                }
            },
            connection: connection.clone(),
        }
    }
}

impl Drop for AnswerBody {
    fn drop(&mut self) {
        self.connection.answered();
    }
}

impl Body for AnswerBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        match &mut self.content {
            Content::Empty => Poll::Ready(None),
            Content::Bytes(data) => Poll::Ready(data.take().map(|data| Ok(Frame::data(data)))),
            Content::File { stream, left, .. } => {
                let next = futures::ready!(Pin::new(stream).poll_next(cx));
                Poll::Ready(next.map(|chunk| {
                    chunk.map(|chunk| {
                        *left = left.saturating_sub(chunk.len() as u64);
                        Frame::data(chunk)
                    })
                }))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        match &self.content {
            Content::Empty => true,
            Content::Bytes(data) => data.is_none(),
            Content::File { left, .. } => *left == 0,
        }
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(match &self.content {
            Content::Empty => 0,
            Content::Bytes(data) => data.as_ref().map_or(0, |data| data.len() as u64),
            Content::File { left, .. } => *left,
        })
    }
}
