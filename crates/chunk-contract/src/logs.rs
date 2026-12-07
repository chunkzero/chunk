//! What one call of a backend module may log, through its `log` op and its stdout and stderr. A build's describe
//! and every invocation share this, so both refuse the same logging.

use std::fmt;

use serde::Deserialize;

/// The most messages one call logs.
const MAX_MESSAGES: usize = 32;
/// The most bytes of message text one call logs.
const MAX_BYTES: usize = 16 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub struct Log {
    pub level: String,
    pub message: String,
}

/// One call's logs, within its budget of 32 messages and 16 KiB of text.
#[derive(Debug, Default)]
pub struct Logs {
    entries: Vec<Log>,
    bytes: usize,
}

/// Why the `log` op refused a request. The guest raises it as an exception of class [`LogRefusal::name`].
#[derive(Debug)]
pub enum LogRefusal {
    Encoding,
    Json(serde_json::Error),
    Level,
    Limit,
}

impl LogRefusal {
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Encoding | Self::Level => "TypeError",
            Self::Json(_) => "SyntaxError",
            Self::Limit => "RangeError",
        }
    }
}

impl fmt::Display for LogRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Encoding => f.write_str("Host requests must be UTF-8"),
            Self::Json(error) => error.fmt(f),
            Self::Level => f.write_str("Invalid log level"),
            Self::Limit => f.write_str("Invocation log limit exceeded"),
        }
    }
}

impl Logs {
    /// Serves the `log` op, whose `request` is JSON `{level, message}`.
    /// # Errors
    /// Refuses a malformed request, an unknown level, and a 33rd message or more than 16 KiB in all.
    pub fn serve(&mut self, request: &[u8]) -> Result<(), LogRefusal> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Line {
            level: String,
            message: String,
        }
        let request = std::str::from_utf8(request).map_err(|_| LogRefusal::Encoding)?;
        let Line { level, message } = serde_json::from_str(request).map_err(LogRefusal::Json)?;
        if !matches!(level.as_str(), "debug" | "info" | "log" | "warn" | "error") {
            return Err(LogRefusal::Level);
        }
        self.push(level, message)
    }

    /// Logs one write to stdout, at `info`, or stderr, at `error`, without its trailing newline, returning whether it
    /// was kept. Output past the budget is dropped: unlike `log`, a write has no way to report it.
    pub fn output(&mut self, stderr: bool, bytes: &[u8]) -> bool {
        let text = String::from_utf8_lossy(bytes);
        let level = if stderr { "error" } else { "info" };
        self.push(level.into(), text.strip_suffix('\n').unwrap_or(&text).into()).is_ok()
    }

    fn push(&mut self, level: String, message: String) -> Result<(), LogRefusal> {
        if self.entries.len() >= MAX_MESSAGES || self.bytes + message.len() > MAX_BYTES {
            return Err(LogRefusal::Limit);
        }
        self.bytes += message.len();
        self.entries.push(Log { level, message });
        Ok(())
    }

    #[must_use]
    pub fn into_entries(self) -> Vec<Log> {
        self.entries
    }
}
