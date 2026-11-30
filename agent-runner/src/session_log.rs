//! Per-run structured session logger used by the ACP driver (spec §5.5).
//!
//! The logger is intentionally best-effort: a full queue or a failed disk write
//! drops entries but never blocks ticket work.  A [`SessionLogger`] may be
//! `None` (e.g. for the stub driver), in which case all methods are no-ops.

use crate::logstore::{NewLogEntry, RunLogger};

type ErrorHandler = std::sync::Arc<dyn Fn(String) + Send + Sync>;

/// Cloneable handle for streaming structured ACP events to one run log.
#[derive(Clone, Default)]
pub struct SessionLogger {
    logger: Option<RunLogger>,
    error_handler: Option<ErrorHandler>,
}

impl std::fmt::Debug for SessionLogger {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionLogger")
            .field("enabled", &self.logger.is_some())
            .field("has_error_handler", &self.error_handler.is_some())
            .finish()
    }
}

impl SessionLogger {
    /// Creates a logger backed by a concrete [`RunLogger`].
    pub fn new(logger: RunLogger) -> Self {
        Self {
            logger: Some(logger),
            error_handler: None,
        }
    }

    pub fn with_error_handler(logger: RunLogger, handler: impl Fn(String) + Send + Sync + 'static) -> Self {
        Self {
            logger: Some(logger),
            error_handler: Some(std::sync::Arc::new(handler)),
        }
    }

    /// Creates a no-op logger (used by the stub driver and in tests).
    pub fn noop() -> Self {
        Self::default()
    }

    pub fn is_enabled(&self) -> bool {
        self.logger.is_some()
    }

    pub fn log_prompt(&self, text: impl Into<String>) {
        self.log(NewLogEntry::prompt(text));
    }

    pub fn log_message(&self, text: impl Into<String>) {
        self.log(NewLogEntry::message(text));
    }

    pub fn log_thought(&self, text: impl Into<String>) {
        self.log(NewLogEntry::thought(text));
    }

    pub fn log_plan(&self, text: impl Into<String>) {
        self.log(NewLogEntry::plan(text));
    }

    pub fn log_error(&self, text: impl Into<String>) {
        let text = text.into();
        if let Some(handler) = &self.error_handler {
            handler(text.clone());
        }
        self.log(NewLogEntry::error(text));
    }

    pub fn log_retryable_error(&self, text: impl Into<String>) {
        self.log(NewLogEntry::error(text));
    }

    pub fn log_tool_call(&self, tool_id: impl Into<String>, kind: impl Into<String>, title: impl Into<String>) {
        self.log(NewLogEntry::tool_call(tool_id, kind, title));
    }

    pub fn log_tool_call_update(
        &self,
        tool_id: impl Into<String>,
        kind: Option<String>,
        title: Option<String>,
        status: Option<String>,
    ) {
        self.log(NewLogEntry::tool_call_update(tool_id, kind, title, status));
    }

    fn log(&self, entry: NewLogEntry) {
        if let Some(logger) = &self.logger {
            logger.log(entry);
        }
    }
}

/// Converts a [`ToolKind`] from the ACP SDK into the snake_case string we
/// store in the log entry.
pub fn tool_kind_str(kind: &agent_client_protocol::schema::v1::ToolKind) -> &'static str {
    use agent_client_protocol::schema::v1::ToolKind;
    match kind {
        ToolKind::Read => "read",
        ToolKind::Edit => "edit",
        ToolKind::Delete => "delete",
        ToolKind::Move => "move",
        ToolKind::Search => "search",
        ToolKind::Execute => "execute",
        ToolKind::Think => "think",
        ToolKind::Fetch => "fetch",
        ToolKind::SwitchMode => "switchMode",
        ToolKind::Other => "other",
        _ => "other",
    }
}

/// Converts a [`ToolCallStatus`] into the snake_case string we store.
pub fn tool_status_str(status: &agent_client_protocol::schema::v1::ToolCallStatus) -> &'static str {
    use agent_client_protocol::schema::v1::ToolCallStatus;
    match status {
        ToolCallStatus::Pending => "pending",
        ToolCallStatus::InProgress => "inProgress",
        ToolCallStatus::Completed => "completed",
        ToolCallStatus::Failed => "failed",
        _ => "pending",
    }
}

impl From<Option<RunLogger>> for SessionLogger {
    fn from(logger: Option<RunLogger>) -> Self {
        Self {
            logger,
            error_handler: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_errors_reach_the_observer_and_run_log() {
        let dir = std::env::temp_dir().join(format!("remoter-session-errors-{}", std::process::id()));
        let store = crate::logstore::LogStore::new(&crate::config::LogsConfig {
            dir: Some(dir.clone()),
            retention_days: 7,
        })
        .unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let logger = SessionLogger::with_error_handler(store.open_run(7, 11).unwrap(), {
            let seen = seen.clone();
            move |error| seen.lock().unwrap().push(error)
        });
        logger.log_error("remoter-mcp is unavailable");
        assert_eq!(seen.lock().unwrap().as_slice(), ["remoter-mcp is unavailable"]);
        let (entries, _) = store.read(7, 11, None, None, None).unwrap();
        assert!(
            entries
                .iter()
                .any(|entry| entry.text.as_deref() == Some("remoter-mcp is unavailable"))
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn retryable_errors_stay_in_the_run_log_without_notifying_doctor() {
        let dir = std::env::temp_dir().join(format!("remoter-session-retry-{}", std::process::id()));
        let store = crate::logstore::LogStore::new(&crate::config::LogsConfig {
            dir: Some(dir.clone()),
            retention_days: 7,
        })
        .unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let logger = SessionLogger::with_error_handler(store.open_run(7, 12).unwrap(), {
            let seen = seen.clone();
            move |error| seen.lock().unwrap().push(error)
        });
        logger.log_retryable_error("stalled after 30s idle — sending session/cancel");
        assert!(seen.lock().unwrap().is_empty());
        let (entries, _) = store.read(7, 12, None, None, None).unwrap();
        assert!(
            entries
                .iter()
                .any(|entry| entry.text.as_deref() == Some("stalled after 30s idle — sending session/cancel"))
        );
        std::fs::remove_dir_all(dir).ok();
    }
}
