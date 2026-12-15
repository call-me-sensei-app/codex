//! Linear-time WHATWG Server-Sent Events (SSE) parser over a [`ByteStream`].
//!
//! `eventsource-stream` 0.2 slices its internal `String` buffer via `String::split_off(consumed)`
//! on every line, causing O(N²) allocations and `memmove`s whenever a network read delivers many
//! SSE deltas at once. This parser keeps a single reusable byte buffer with a forward read cursor
//! and yields the exact same `eventsource_stream::Event` / `EventStreamError` types so telemetry
//! and downstream consumers remain wire- and API-compatible.

use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use codex_client::ByteStream;
use codex_client::TransportError;
use eventsource_stream::Event;
use eventsource_stream::EventStreamError;
use futures::Stream;

const UTF8_BOM: &[u8; 3] = b"\xEF\xBB\xBF";
const COMPACT_THRESHOLD_BYTES: usize = 64 * 1024;

pub(crate) struct FastEventStream {
    stream: ByteStream,
    buf: Vec<u8>,
    cursor: usize,
    bom_checked: bool,
    terminated: bool,
    event_type: String,
    data: String,
    has_data: bool,
    last_event_id: String,
    retry: Option<Duration>,
}

impl FastEventStream {
    pub(crate) fn new(stream: ByteStream) -> Self {
        Self {
            stream,
            buf: Vec::new(),
            cursor: 0,
            bom_checked: false,
            terminated: false,
            event_type: String::new(),
            data: String::new(),
            has_data: false,
            last_event_id: String::new(),
            retry: None,
        }
    }

    pub(crate) fn into_inner(self) -> ByteStream {
        self.stream
    }

    fn maybe_strip_bom(&mut self, eof: bool) -> bool {
        if self.bom_checked {
            return true;
        }
        let avail = &self.buf[self.cursor..];
        if avail.is_empty() {
            if eof {
                self.bom_checked = true;
            }
            return eof;
        }
        if avail[0] != UTF8_BOM[0] {
            self.bom_checked = true;
            return true;
        }
        if avail.len() < UTF8_BOM.len() {
            if !eof {
                return false;
            }
            self.bom_checked = true;
            return true;
        }
        if &avail[..UTF8_BOM.len()] == UTF8_BOM {
            self.cursor += UTF8_BOM.len();
        }
        self.bom_checked = true;
        true
    }

    fn maybe_compact(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if self.cursor >= self.buf.len() {
            self.buf.clear();
            self.cursor = 0;
        } else if self.cursor >= COMPACT_THRESHOLD_BYTES && self.cursor * 2 >= self.buf.len() {
            let remaining = self.buf.len() - self.cursor;
            self.buf.copy_within(self.cursor.., 0);
            self.buf.truncate(remaining);
            self.cursor = 0;
        }
    }

    fn parse_buffered(
        &mut self,
        eof: bool,
    ) -> Result<Option<Event>, EventStreamError<TransportError>> {
        if !self.maybe_strip_bom(eof) {
            return Ok(None);
        }

        loop {
            let slice = &self.buf[self.cursor..];
            if slice.is_empty() {
                self.maybe_compact();
                return Ok(None);
            }
            let Some(rel_nl) = memchr::memchr2(b'\n', b'\r', slice) else {
                if eof {
                    if let Err(err) = std::str::from_utf8(slice) {
                        let invalid = slice.to_vec();
                        self.cursor = self.buf.len();
                        self.maybe_compact();
                        let utf8_err = String::from_utf8(invalid)
                            .expect_err("invalid UTF-8 bytes must fail String::from_utf8");
                        let _ = err;
                        return Err(EventStreamError::Utf8(utf8_err));
                    }
                }
                self.maybe_compact();
                return Ok(None);
            };

            let nl_byte = slice[rel_nl];
            let next_after_nl = if nl_byte == b'\r' {
                if rel_nl + 1 < slice.len() {
                    if slice[rel_nl + 1] == b'\n' {
                        rel_nl + 2
                    } else {
                        rel_nl + 1
                    }
                } else if !eof {
                    // Wait for next chunk to distinguish lone `\r` from split `\r\n`.
                    self.maybe_compact();
                    return Ok(None);
                } else {
                    rel_nl + 1
                }
            } else {
                rel_nl + 1
            };

            let line_start = self.cursor;
            let line_end = line_start + rel_nl;
            self.cursor = line_start + next_after_nl;

            let line = match std::str::from_utf8(&self.buf[line_start..line_end]) {
                Ok(line) => line,
                Err(_) => {
                    let invalid = self.buf[line_start..line_end].to_vec();
                    let utf8_err = String::from_utf8(invalid)
                        .expect_err("invalid UTF-8 line must fail String::from_utf8");
                    return Err(EventStreamError::Utf8(utf8_err));
                }
            };

            // Copy out only if needed? No — `process_line` borrows `line` while mutating
            // non-`buf` fields, so split borrow manually or copy line? To satisfy the borrow
            // checker with zero allocation, copy out via a tiny helper on fields.
            let dispatched = dispatch_line_into_builder(
                line,
                &mut self.event_type,
                &mut self.data,
                &mut self.has_data,
                &mut self.last_event_id,
                &mut self.retry,
            );
            if let Some(event) = dispatched {
                self.maybe_compact();
                return Ok(Some(event));
            }
        }
    }
}

fn dispatch_line_into_builder(
    line: &str,
    event_type: &mut String,
    data: &mut String,
    has_data: &mut bool,
    last_event_id: &mut String,
    retry: &mut Option<Duration>,
) -> Option<Event> {
    if line.is_empty() {
        let had_data = *has_data;
        *has_data = false;
        let retry = retry.take();
        if !had_data {
            event_type.clear();
            data.clear();
            return None;
        }
        if data.ends_with('\n') {
            data.pop();
        }
        let event = if event_type.is_empty() {
            "message".to_string()
        } else {
            std::mem::take(event_type)
        };
        let payload = std::mem::take(data);
        return Some(Event {
            event,
            data: payload,
            id: last_event_id.clone(),
            retry,
        });
    }
    let bytes = line.as_bytes();
    if bytes[0] == b':' {
        return None;
    }
    let (field, val) = match memchr::memchr(b':', bytes) {
        Some(colon) => {
            let field = &line[..colon];
            let rest = &line[colon + 1..];
            let val = rest.strip_prefix(' ').unwrap_or(rest);
            (field, val)
        }
        None => (line, ""),
    };
    match field {
        "data" => {
            *has_data = true;
            data.push_str(val);
            data.push('\n');
        }
        "event" => {
            event_type.clear();
            event_type.push_str(val);
        }
        "id" => {
            if !val.as_bytes().contains(&0) {
                last_event_id.clear();
                last_event_id.push_str(val);
            }
        }
        "retry" => {
            if !val.is_empty()
                && val.bytes().all(|b| b.is_ascii_digit())
                && let Ok(ms) = val.parse::<u64>()
            {
                *retry = Some(Duration::from_millis(ms));
            }
        }
        _ => {}
    }
    None
}

impl Stream for FastEventStream {
    type Item = Result<Event, EventStreamError<TransportError>>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.parse_buffered(/*eof*/ false) {
            Ok(Some(event)) => return Poll::Ready(Some(Ok(event))),
            Err(err) => return Poll::Ready(Some(Err(err))),
            Ok(None) => {}
        }

        if this.terminated {
            return Poll::Ready(None);
        }

        loop {
            match this.stream.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    this.buf.extend_from_slice(&chunk);
                    match this.parse_buffered(/*eof*/ false) {
                        Ok(Some(event)) => return Poll::Ready(Some(Ok(event))),
                        Err(err) => return Poll::Ready(Some(Err(err))),
                        Ok(None) => {}
                    }
                }
                Poll::Ready(Some(Err(err))) => {
                    return Poll::Ready(Some(Err(EventStreamError::Transport(err))));
                }
                Poll::Ready(None) => {
                    this.terminated = true;
                    match this.parse_buffered(/*eof*/ true) {
                        Ok(Some(event)) => return Poll::Ready(Some(Ok(event))),
                        Err(err) => return Poll::Ready(Some(Err(err))),
                        Ok(None) => return Poll::Ready(None),
                    }
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use futures::StreamExt;
    use futures::stream;

    fn stream_from_chunks(chunks: Vec<&'static [u8]>) -> FastEventStream {
        let s: ByteStream = Box::pin(stream::iter(
            chunks.into_iter().map(|c| Ok(Bytes::from_static(c))),
        ));
        FastEventStream::new(s)
    }

    #[tokio::test]
    async fn parses_crlf_cr_lf_bom_comments_multiline_and_split_utf8() {
        let mut s = stream_from_chunks(vec![
            b"\xEF",
            b"\xBB\xBF:keepalive\r\n",
            b"event: custom\r",
            b"\nid: 42\nretry: 1500\ndata: hello \xF0",
            b"\x9F\xA6\x80\ndata: world\r\r",
            b"data: next\n\n",
        ]);

        let first = s.next().await.unwrap().unwrap();
        assert_eq!(first.event, "custom");
        assert_eq!(first.id, "42");
        assert_eq!(first.retry, Some(Duration::from_millis(1500)));
        assert_eq!(first.data, "hello \u{1F980}\nworld");

        let second = s.next().await.unwrap().unwrap();
        assert_eq!(second.event, "message");
        assert_eq!(second.id, "42");
        assert_eq!(second.retry, None);
        assert_eq!(second.data, "next");

        assert!(s.next().await.is_none());
    }

    #[tokio::test]
    async fn handles_large_single_chunk_in_linear_time() {
        let mut payload = Vec::with_capacity(200_000);
        for i in 0..2000 {
            payload.extend_from_slice(format!("data: {{\"i\":{i}}}\n\n").as_bytes());
        }
        let bytes = Bytes::from(payload);
        let s: ByteStream = Box::pin(stream::iter(vec![Ok(bytes)]));
        let mut fast = FastEventStream::new(s);
        let mut count = 0usize;
        while let Some(ev) = fast.next().await {
            let ev = ev.unwrap();
            assert_eq!(ev.data, format!("{{\"i\":{count}}}"));
            count += 1;
        }
        assert_eq!(count, 2000);
    }
}
