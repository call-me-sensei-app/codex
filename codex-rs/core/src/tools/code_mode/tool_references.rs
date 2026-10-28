//! Tools a code-mode `exec` cell names as calls while the model is still writing it.
//!
//! An `exec` call's JavaScript reaches the host only once the model has written all of it, so a
//! client learns which of its tools the cell calls only when the calls arrive. Some clients can
//! prepare for a tool ahead (start a slow resource, warm a cache) if they learn sooner. With
//! `code_mode_report_tool_references` on, the streamed source is scanned as it arrives, and the
//! first time it names a tool as a call (`tools.<name>(` or `tools["<name>"](`, whitespace allowed
//! between the tokens) a `CodeModeToolReferenced` event names it. Each name is reported once per
//! call, exactly as written: a namespaced tool keeps its code-mode prefix (`more__job_status`).
//!
//! The scan is lexical, not a parse: a call written inside a string or a comment is reported too,
//! a call reached through another name (`const t = tools; t.x()`) is not, and names are not
//! checked against the tools the cell can reach. It reads each byte once, keeps no source, and
//! holds at most one name being read (`MAX_TOOL_NAME_BYTES`) plus the names already reported
//! (`MAX_TOOL_NAMES_PER_CALL`). With the setting off (the default) nothing is scanned or sent.

use std::collections::HashSet;

use codex_protocol::protocol::CodeModeToolReferencedEvent;
use codex_protocol::protocol::EventMsg;

use crate::session::turn_context::TurnContext;
use crate::tools::registry::ToolArgumentDiffConsumer;

/// The longest name tracked. A longer identifier is not reported (code-mode tool names are far
/// shorter: a namespace, `__` and the tool's name).
pub(crate) const MAX_TOOL_NAME_BYTES: usize = 128;
/// The most distinct names reported for one call; later new names are not reported.
pub(crate) const MAX_TOOL_NAMES_PER_CALL: usize = 256;

const OBJECT: &[u8] = b"tools";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Between candidates.
    Scan,
    /// Read this many bytes of `tools`, starting where no identifier or member chain continues.
    Object(usize),
    /// After `tools`: `.` or `[` may follow.
    AfterObject,
    /// After `tools.`: the name may follow.
    AfterDot,
    /// After `tools[`: a quote may follow.
    AfterBracket,
    /// Reading the name; `Some(quote)` inside `tools["...`.
    Name(Option<u8>),
    /// After the closing quote of `tools["name"`: `]` may follow.
    AfterQuote,
    /// After the name (and its `]`): `(` makes it a call.
    AfterName,
}

/// Incremental scanner for the tool calls an `exec` cell's source names (module docs).
#[derive(Debug)]
pub(crate) struct ToolReferenceScanner {
    state: State,
    /// The byte before the current one continues an identifier or a member chain (`a.tools`).
    previous_continues: bool,
    name: Vec<u8>,
    name_too_long: bool,
    reported: HashSet<String>,
}

impl Default for ToolReferenceScanner {
    fn default() -> Self {
        Self {
            state: State::Scan,
            previous_continues: false,
            name: Vec::new(),
            name_too_long: false,
            reported: HashSet::new(),
        }
    }
}

fn continues_identifier(byte: u8) -> bool {
    // A non-ASCII byte is part of a non-ASCII identifier character: never a boundary.
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

fn name_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$'
}

fn name_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

impl ToolReferenceScanner {
    /// Scans the next chunk of source; returns the names it completes that were not reported
    /// before for this call, in order (empty, without allocating, when none).
    pub(crate) fn push(&mut self, chunk: &str) -> Vec<String> {
        let mut found = Vec::new();
        for &byte in chunk.as_bytes() {
            self.step(byte, &mut found);
            self.previous_continues = continues_identifier(byte) || byte == b'.';
        }
        found
    }

    fn step(&mut self, byte: u8, found: &mut Vec<String>) {
        let whitespace = byte.is_ascii_whitespace();
        let next = match self.state {
            State::Scan => None,
            State::Object(read) if byte == OBJECT[read] => Some(if read + 1 == OBJECT.len() {
                State::AfterObject
            } else {
                State::Object(read + 1)
            }),
            State::AfterObject if byte == b'.' => Some(State::AfterDot),
            State::AfterObject if byte == b'[' => Some(State::AfterBracket),
            State::AfterObject | State::AfterDot | State::AfterBracket if whitespace => {
                Some(self.state)
            }
            State::AfterDot if name_start(byte) => {
                self.start_name(Some(byte));
                Some(State::Name(None))
            }
            State::AfterBracket if byte == b'"' || byte == b'\'' => {
                self.start_name(None);
                Some(State::Name(Some(byte)))
            }
            State::Name(quote) if name_continue(byte) => {
                if self.name.len() < MAX_TOOL_NAME_BYTES {
                    self.name.push(byte);
                } else {
                    self.name_too_long = true;
                }
                Some(State::Name(quote))
            }
            State::Name(Some(quote)) if byte == quote && !self.name.is_empty() => {
                Some(State::AfterQuote)
            }
            State::Name(None) if byte < 0x80 => {
                // The name ended: this byte is read as what follows it.
                self.state = State::AfterName;
                return self.step(byte, found);
            }
            // A non-ASCII identifier character, or a quoted string that is not a tool name.
            State::Name(_) => Some(State::Scan),
            State::AfterQuote if whitespace => Some(State::AfterQuote),
            State::AfterQuote if byte == b']' => Some(State::AfterName),
            State::AfterName if whitespace => Some(State::AfterName),
            State::AfterName if byte == b'(' => {
                self.report(found);
                Some(State::Scan)
            }
            // Not (or no longer) a call: this byte may still begin one.
            State::Object(_)
            | State::AfterObject
            | State::AfterDot
            | State::AfterBracket
            | State::AfterQuote
            | State::AfterName => None,
        };
        self.state = next.unwrap_or(if byte == OBJECT[0] && !self.previous_continues {
            State::Object(1)
        } else {
            State::Scan
        });
    }

    fn start_name(&mut self, first: Option<u8>) {
        self.name.clear();
        self.name_too_long = false;
        self.name.extend(first);
    }

    fn report(&mut self, found: &mut Vec<String>) {
        if self.name_too_long || self.reported.len() >= MAX_TOOL_NAMES_PER_CALL {
            return;
        }
        // Only ASCII identifier bytes were kept.
        let name = String::from_utf8_lossy(&self.name);
        if !self.reported.contains(name.as_ref()) {
            let name = name.into_owned();
            self.reported.insert(name.clone());
            found.push(name);
        }
    }
}

/// Streams an `exec` call's source through a [`ToolReferenceScanner`] when the thread's config
/// asks for it (`code_mode_report_tool_references`).
#[derive(Debug, Default)]
pub(crate) struct ToolReferenceConsumer {
    scanner: ToolReferenceScanner,
}

impl ToolReferenceConsumer {
    pub(crate) fn consume(
        &mut self,
        enabled: bool,
        call_id: String,
        diff: &str,
    ) -> Option<EventMsg> {
        if !enabled {
            return None;
        }
        let tools = self.scanner.push(diff);
        (!tools.is_empty()).then(|| {
            EventMsg::CodeModeToolReferenced(CodeModeToolReferencedEvent { call_id, tools })
        })
    }
}

impl ToolArgumentDiffConsumer for ToolReferenceConsumer {
    fn consume_diff(
        &mut self,
        turn: &TurnContext,
        call_id: String,
        diff: &str,
    ) -> Option<EventMsg> {
        self.consume(turn.config.code_mode.report_tool_references, call_id, diff)
    }
}

#[cfg(test)]
#[path = "tool_references_tests.rs"]
mod tests;
