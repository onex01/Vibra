//! Device-independent state for one shell session. A future poll loop feeds
//! decoded input to each session and sends echo, prompts and command output
//! to its sink. This module does not read devices, render text or access VFS.

use alloc::{collections::VecDeque, string::String};

pub const MAX_LINE_BYTES: usize = 256;
pub const HISTORY_CAPACITY: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TtyEndpoint {
    Local,
    Serial,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputSource {
    Keyboard,
    Serial,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputSink {
    Framebuffer,
    Serial,
}

/// Events already decoded by the input adapter. For example, serial CR/LF
/// handling belongs in the adapter, which emits one `Submit` per newline.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputEvent {
    Char(char),
    Backspace,
    Submit,
    Clear,
}

#[derive(Debug, Eq, PartialEq)]
pub enum InputOutcome {
    Ignored,
    Edited,
    LineFull,
    Submitted(String),
}

pub struct TtyState {
    endpoint: TtyEndpoint,
    cwd: String,
    line: String,
    history: VecDeque<String>,
}

impl TtyState {
    pub fn new(endpoint: TtyEndpoint) -> Self {
        Self {
            endpoint,
            cwd: String::from("/"),
            line: String::new(),
            history: VecDeque::new(),
        }
    }

    pub fn input_source(&self) -> InputSource {
        match self.endpoint {
            TtyEndpoint::Local => InputSource::Keyboard,
            TtyEndpoint::Serial => InputSource::Serial,
        }
    }

    pub fn output_sink(&self) -> OutputSink {
        match self.endpoint {
            TtyEndpoint::Local => OutputSink::Framebuffer,
            TtyEndpoint::Serial => OutputSink::Serial,
        }
    }

    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    /// Store an absolute path. The caller resolves it and checks that it is a
    /// directory before calling this method. Returns false for a relative path
    /// or an embedded NUL, leaving the previous CWD intact.
    pub fn set_cwd(&mut self, path: &str) -> bool {
        if !path.starts_with('/') || path.contains('\0') {
            return false;
        }
        self.cwd.clear();
        self.cwd.push_str(path);
        true
    }

    pub fn line(&self) -> &str {
        &self.line
    }

    /// Submitted nonblank lines, oldest first. Navigation is up to the editor.
    pub fn history(&self) -> impl DoubleEndedIterator<Item = &str> + '_ {
        self.history.iter().map(String::as_str)
    }

    /// Update the draft without blocking or producing any device output.
    /// A submit returns the whole line, including any leading/trailing space.
    pub fn accept_input(&mut self, source: InputSource, event: InputEvent) -> InputOutcome {
        if source != self.input_source() {
            return InputOutcome::Ignored;
        }

        match event {
            InputEvent::Char(ch) if ch.is_control() => InputOutcome::Ignored,
            InputEvent::Char(ch) => {
                if self.line.len() + ch.len_utf8() > MAX_LINE_BYTES {
                    return InputOutcome::LineFull;
                }
                self.line.push(ch);
                InputOutcome::Edited
            }
            InputEvent::Backspace => match self.line.pop() {
                Some(_) => InputOutcome::Edited,
                None => InputOutcome::Ignored,
            },
            InputEvent::Clear if self.line.is_empty() => InputOutcome::Ignored,
            InputEvent::Clear => {
                self.line.clear();
                InputOutcome::Edited
            }
            InputEvent::Submit => {
                let line = core::mem::take(&mut self.line);
                if !line.trim().is_empty() {
                    if self.history.len() == HISTORY_CAPACITY {
                        self.history.pop_front();
                    }
                    self.history.push_back(line.clone());
                }
                InputOutcome::Submitted(line)
            }
        }
    }
}
