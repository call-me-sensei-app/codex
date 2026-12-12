//! The source of each live `exec` cell, kept so a failed cell's error can show where it failed.
//!
//! A syntax error is reported when the cell starts, but a runtime error can arrive through `wait`
//! long after, so the source is remembered per cell until its dispatch finishes. The store is
//! bounded: a cell nobody waits on again cannot hold memory for the rest of the session.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;

use codex_code_mode::CellId;

/// Cells whose source is kept at once; the oldest is dropped first.
const MAX_REMEMBERED_CELLS: usize = 32;

/// A cell's source as the code-mode host received it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CellSource {
    code: String,
    /// Lines the model wrote above `code` that the host never saw (the `// @exec:` pragma).
    line_offset: usize,
}

impl CellSource {
    /// `input` is the model's `exec` input and `code` the source parsed from it for the host.
    pub(crate) fn new(input: &str, code: &str) -> Self {
        let line_offset = input
            .strip_suffix(code)
            .map_or(0, |pragma| pragma.matches('\n').count());
        Self {
            code: code.to_string(),
            line_offset,
        }
    }

    /// `error_text` with the failing position appended (line, column, source line and caret),
    /// or unchanged when no position can be named.
    pub(crate) fn annotate_error(&self, error_text: String) -> String {
        match self.error_location(&error_text) {
            Some(location) => format!("{error_text}{location}"),
            None => error_text,
        }
    }

    /// The location block alone, for output the host already formatted and bounded.
    pub(crate) fn error_location(&self, error_text: &str) -> Option<String> {
        codex_code_mode_diagnostics::script_error_location(error_text, &self.code, self.line_offset)
    }
}

#[derive(Default)]
pub(crate) struct CellSources {
    cells: Mutex<VecDeque<(CellId, Arc<CellSource>)>>,
}

impl CellSources {
    pub(crate) fn remember(&self, cell_id: &CellId, source: Arc<CellSource>) {
        let mut cells = self
            .cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cells.retain(|(id, _)| id != cell_id);
        if cells.len() >= MAX_REMEMBERED_CELLS {
            cells.pop_front();
        }
        cells.push_back((cell_id.clone(), source));
    }

    pub(crate) fn get(&self, cell_id: &CellId) -> Option<Arc<CellSource>> {
        self.cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(id, _)| id == cell_id)
            .map(|(_, source)| Arc::clone(source))
    }

    pub(crate) fn forget(&self, cell_id: &CellId) {
        self.cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(id, _)| id != cell_id);
    }
}

#[cfg(test)]
#[path = "cell_sources_tests.rs"]
mod tests;
