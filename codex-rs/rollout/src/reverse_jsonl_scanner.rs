use std::io;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;

use serde::de::DeserializeOwned;

use crate::RolloutLine;

const READ_CHUNK_SIZE: usize = 64 * 1024;

#[derive(Debug)]
pub enum ScanOutcome<T> {
    /// The record was valid JSON and deserialized as the requested type.
    Parsed(T),
    /// The record was not valid JSON for the requested type.
    #[allow(dead_code)]
    Rejected(serde_json::Error),
}

/// Read-only scanner for newline-delimited JSON records, starting from the end.
pub struct ReverseJsonlScanner<R> {
    reader: R,
    next_chunk_end: u64,
    chunk_position: usize,
    chunk: Vec<u8>,
    /// Trailing chunks (stored tail-first) when a single JSONL line spans >1 read chunk.
    /// Empty on the common single-chunk path so lines are borrowed directly in forward order.
    pending_chunks: Vec<Vec<u8>>,
    pending_bytes: usize,
    assembled: Vec<u8>,
    max_record_bytes: Option<usize>,
    discarding_oversized_record: bool,
}

impl<R> ReverseJsonlScanner<R>
where
    R: Read + Seek,
{
    pub fn new(mut reader: R) -> io::Result<Self> {
        let next_chunk_end = reader.seek(SeekFrom::End(0))?;
        Self::new_at(reader, next_chunk_end)
    }

    /// Creates a reverse scanner whose logical end is the given byte offset.
    ///
    /// This lets callers scan a frozen JSONL prefix without reading records appended after that
    /// prefix was captured.
    pub fn new_at(mut reader: R, end_byte_offset: u64) -> io::Result<Self> {
        let file_len = reader.seek(SeekFrom::End(0))?;
        if end_byte_offset > file_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "reverse JSONL scan end is past the file",
            ));
        }
        Ok(Self {
            reader,
            next_chunk_end: end_byte_offset,
            chunk_position: 0,
            chunk: vec![0; READ_CHUNK_SIZE],
            pending_chunks: Vec::new(),
            pending_bytes: 0,
            assembled: Vec::new(),
            max_record_bytes: None,
            discarding_oversized_record: false,
        })
    }

    /// Skips records larger than the configured limit without buffering or parsing them.
    pub fn with_max_record_bytes(mut self, max_record_bytes: usize) -> Self {
        self.max_record_bytes = Some(max_record_bytes);
        self
    }

    fn clear_pending(&mut self) {
        self.pending_chunks.clear();
        self.pending_bytes = 0;
    }

    fn exceeds_limit(&self, added: usize) -> bool {
        self.max_record_bytes.is_some_and(|max_record_bytes| {
            self.pending_bytes.saturating_add(added) > max_record_bytes
        })
    }

    /// Scans the next nonblank raw line slice in forward byte order and applies `parse`.
    ///
    /// If `parse` returns `None`, the scanner continues to the preceding line.
    fn scan_next_raw_with<O>(
        &mut self,
        mut parse: impl FnMut(&[u8]) -> Option<O>,
    ) -> io::Result<Option<O>> {
        loop {
            if self.chunk_position == 0 {
                if self.next_chunk_end == 0 {
                    if self.discarding_oversized_record {
                        self.discarding_oversized_record = false;
                        return Ok(None);
                    }
                    if self.pending_chunks.is_empty() {
                        return Ok(None);
                    }
                    self.assembled.clear();
                    self.assembled.reserve(self.pending_bytes);
                    for part in self.pending_chunks.drain(..).rev() {
                        self.assembled.extend_from_slice(&part);
                    }
                    self.pending_bytes = 0;
                    if self.assembled.iter().all(u8::is_ascii_whitespace) {
                        return Ok(None);
                    }
                    return Ok(parse(&self.assembled));
                }

                let read_size = usize::try_from(self.next_chunk_end.min(READ_CHUNK_SIZE as u64))
                    .map_err(io::Error::other)?;
                self.next_chunk_end -= read_size as u64;
                self.reader.seek(SeekFrom::Start(self.next_chunk_end))?;
                self.reader.read_exact(&mut self.chunk[..read_size])?;
                self.chunk_position = read_size;
            }

            let chunk = &self.chunk[..self.chunk_position];
            if let Some(newline_position) = memchr::memrchr(b'\n', chunk) {
                let fragment_start = newline_position + 1;
                let fragment_end = self.chunk_position;
                let fragment_len = fragment_end - fragment_start;
                self.chunk_position = newline_position;

                if self.discarding_oversized_record {
                    self.discarding_oversized_record = false;
                    continue;
                }
                if self.exceeds_limit(fragment_len) {
                    self.clear_pending();
                    continue;
                }

                if self.pending_chunks.is_empty() {
                    let fragment = &self.chunk[fragment_start..fragment_end];
                    if fragment.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    if let Some(outcome) = parse(fragment) {
                        return Ok(Some(outcome));
                    }
                } else {
                    self.assembled.clear();
                    self.assembled.reserve(fragment_len + self.pending_bytes);
                    self.assembled
                        .extend_from_slice(&self.chunk[fragment_start..fragment_end]);
                    for part in self.pending_chunks.drain(..).rev() {
                        self.assembled.extend_from_slice(&part);
                    }
                    self.pending_bytes = 0;
                    if self.assembled.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    if let Some(outcome) = parse(&self.assembled) {
                        return Ok(Some(outcome));
                    }
                }
            } else {
                if !self.discarding_oversized_record {
                    if self.exceeds_limit(chunk.len()) {
                        self.clear_pending();
                        self.discarding_oversized_record = true;
                    } else if !chunk.is_empty() {
                        self.pending_bytes += chunk.len();
                        self.pending_chunks.push(chunk.to_vec());
                    }
                }
                self.chunk_position = 0;
            }
        }
    }

    /// Scans the next nonblank record.
    ///
    /// I/O failures are returned as [`Err`]. Invalid JSON records are returned as
    /// [`ScanOutcome::Rejected`], and the scanner remains usable.
    pub fn scan_next<T>(&mut self) -> io::Result<Option<ScanOutcome<T>>>
    where
        T: DeserializeOwned,
    {
        self.scan_next_raw_with(|bytes| {
            Some(match serde_json::from_slice::<T>(bytes) {
                Ok(value) => ScanOutcome::Parsed(value),
                Err(error) => ScanOutcome::Rejected(error),
            })
        })
    }

    /// Scans the next rollout record through the canonical persisted JSON decoder.
    pub fn scan_next_rollout_line(&mut self) -> io::Result<Option<ScanOutcome<RolloutLine>>> {
        self.scan_next_raw_with(|bytes| {
            Some(match crate::parse_rollout_line_bytes(bytes) {
                Ok(line) => ScanOutcome::Parsed(line),
                Err(error) => ScanOutcome::Rejected(error),
            })
        })
    }

    /// Scans backwards for the next rollout record whose `"type"` matches one of `wanted_types`,
    /// skipping full JSON deserialization of non-matching records (such as large `response_item`
    /// lines carrying inline base64 images).
    pub fn scan_next_rollout_line_of_types(
        &mut self,
        wanted_types: &[&str],
    ) -> io::Result<Option<ScanOutcome<RolloutLine>>> {
        #[derive(serde::Deserialize)]
        struct TypeProbe<'a> {
            #[serde(rename = "type", borrow)]
            item_type: Option<std::borrow::Cow<'a, str>>,
        }

        self.scan_next_raw_with(|bytes| {
            if let Ok(probe) = serde_json::from_slice::<TypeProbe<'_>>(bytes)
                && let Some(item_type) = probe.item_type.as_deref()
                && !wanted_types.contains(&item_type)
            {
                return None;
            }
            Some(match crate::parse_rollout_line_bytes(bytes) {
                Ok(line) => ScanOutcome::Parsed(line),
                Err(error) => ScanOutcome::Rejected(error),
            })
        })
    }
}

#[cfg(test)]
#[path = "reverse_jsonl_scanner_tests.rs"]
mod tests;
