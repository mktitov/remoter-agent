//! The `AgentDriver` abstraction (spec §5.5). A driver executes one run attempt
//! against a prepared worktree and reports the outcome; it knows nothing about
//! the backend — run-row bookkeeping and status transitions live in `run.rs`.
//!
//! v1 drivers:
//! - `stub` — the dry-run driver ([`stub::StubDriver`]): no LLM, simulates a
//!   successful run. Validates the whole orchestration (poll → claim → run →
//!   report) without an agent binary, and powers the PoC integration tests.
//! - `kimi-acp` and `opencode-acp` — the real driver ([`acp::AcpDriver`]): ACP
//!   is the only driver protocol; there is no CLI print-mode fallback.

pub mod acp;
pub mod kimi_config;
pub mod kimi_usage;
pub mod mcp;
pub mod stub;

use std::path::PathBuf;

use async_trait::async_trait;

use crate::config::DriverConfig;
use crate::session_log::SessionLogger;

/// Everything a driver needs for one attempt.
#[derive(Debug, Clone)]
pub struct RunSpec {
    /// The ticket id this run belongs to.
    pub task_id: i32,
    /// The backend `agent_runs` row id for this attempt.
    pub run_id: i32,
    /// The ticket worktree (`<workspace_root>/p<project>/wt-<task>`).
    pub cwd: PathBuf,
    /// The full prompt (ticket context block + instructions, spec §5.6).
    pub prompt: String,
    /// `plan` or `implement`.
    pub kind: &'static str,
    /// The ACP session to resume (review → implement bounces, waiting →
    /// implement resumes, and re-plans use the previous successful session of
    /// the same kind, spec §5.4); `None` = fresh session.
    pub resume_session: Option<String>,
    /// Working branch (`agent/task-<id>-<slug>`) — for drivers that need it.
    pub branch: String,
    /// Extra env for the agent process and project service commands:
    /// `CI`, `REMOTER_AGENT_PORT_BASE` (host mode), `REMOTER_CONTAINER`,
    /// `REMOTER_AGENT_TASK_ID` (spec §5.8 + containers spec §3.4).
    pub env: Vec<(String, String)>,
    /// Where the agent process executes and which project `env_wrap` argv
    /// prefixes it: host, run container, or Bubblewrap sandbox.
    pub exec: crate::workspace::ExecEnv,
    /// ACP `session/set_config_option` pairs (`config_id` → `value`) to apply
    /// after the session is created/resumed (spec §5.5). Empty for the stub
    /// driver and for any driver when no per-kind model/thinking is configured.
    pub config_options: Vec<(String, String)>,
    /// Structured ACP log writer for this run.  The stub driver ignores it.
    pub logger: SessionLogger,
    /// Live phase sink (#154): the ACP driver reports `DriverPhase::Stalled`
    /// the moment the idle watchdog fires, so the backend shows the stall
    /// while it happens instead of after the attempt. `None` for nudge turns
    /// and drivers without live reporting.
    pub phase_tx: Option<tokio::sync::mpsc::UnboundedSender<DriverPhase>>,
}

/// Live phase signals from the driver to the run loop (#154).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverPhase {
    /// The idle watchdog fired; the driver is cancelling/killing the turn.
    Stalled,
}

/// A finished attempt's outcome.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    /// The dev-agent session id (resume token for later runs).
    pub session_id: Option<String>,
    /// Plan text (plan runs) or change summary (implement runs).
    pub text: String,
    /// Driver-reported LLM usage; `None` when the driver doesn't report it.
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    /// The model configured for this run kind, if any (recorded on the run
    /// row for cost analysis, spec §4.1).
    pub model: Option<String>,
    /// The thinking level configured for this run kind, if any.
    pub thinking: Option<String>,
}

/// Failure taxonomy (spec §5.7): transient errors are retried (bounded by
/// `max_attempts`); permanent ones escalate the ticket immediately. `Stalled`
/// is a transient failure with its own journal/note wording: the ACP turn
/// produced no activity for `stall_idle_secs`, was cancelled, and the attempt
/// is retried without waiting for `run_timeout_minutes`.
#[derive(Debug)]
pub enum DriverError {
    Transient(String),
    Permanent(String),
    Stalled(String),
}

impl std::fmt::Display for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DriverError::Transient(e) => write!(f, "transient driver error: {e}"),
            DriverError::Permanent(e) => write!(f, "permanent driver error: {e}"),
            DriverError::Stalled(e) => write!(f, "stalled driver error: {e}"),
        }
    }
}

impl std::error::Error for DriverError {}

/// A failed driver attempt, optionally carrying the ACP session id and LLM usage
/// the driver managed to collect before the failure. `source` keeps the original
/// transient/permanent classification used by the retry logic in `run.rs`.
#[derive(Debug)]
pub struct RunFailure {
    pub source: DriverError,
    pub session_id: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
}

impl RunFailure {
    pub fn new(source: DriverError, session_id: Option<String>) -> Self {
        Self {
            source,
            session_id,
            input_tokens: None,
            output_tokens: None,
        }
    }

    pub fn with_tokens(mut self, input: Option<i64>, output: Option<i64>) -> Self {
        self.input_tokens = input;
        self.output_tokens = output;
        self
    }
}

impl std::fmt::Display for RunFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.source.fmt(f)
    }
}

impl std::error::Error for RunFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[async_trait]
pub trait AgentDriver: Send + Sync {
    /// Executes one attempt. Implementations must be cancellation-safe: dropping
    /// the returned future must not leave a live dev-agent process behind.
    async fn run(&self, spec: RunSpec) -> Result<RunOutcome, RunFailure>;
}

/// Builds drivers from the effective configuration of each project run.
#[derive(Clone)]
pub struct DriverFactory {
    api_url: String,
    token: String,
    workspace_id: Option<i32>,
    stall_idle_secs: u64,
    stall_grace_secs: u64,
    injected_driver: Option<std::sync::Arc<dyn AgentDriver>>,
}

impl DriverFactory {
    pub fn new(config: &crate::config::Config) -> Self {
        Self {
            api_url: config.api_url.clone(),
            token: config.token.clone(),
            workspace_id: config.workspace_id,
            stall_idle_secs: config.stall_idle_secs,
            stall_grace_secs: config.stall_grace_secs,
            injected_driver: None,
        }
    }

    /// Returns a factory that always builds `driver`, ignoring the configured driver kind.
    pub fn with_driver(mut self, driver: std::sync::Arc<dyn AgentDriver>) -> Self {
        self.injected_driver = Some(driver);
        self
    }

    pub fn build(&self, cfg: &DriverConfig) -> anyhow::Result<std::sync::Arc<dyn AgentDriver>> {
        if let Some(driver) = &self.injected_driver {
            return Ok(driver.clone());
        }
        match cfg.kind.as_str() {
            "stub" => Ok(std::sync::Arc::new(stub::StubDriver::new(
                cfg.simulate_delay_ms,
                cfg.simulate_uncommitted_changes,
            ))),
            "kimi-acp" | "opencode-acp" => Ok(std::sync::Arc::new(acp::AcpDriver::new(
                cfg,
                &self.api_url,
                &self.token,
                self.workspace_id,
                self.stall_idle_secs,
                self.stall_grace_secs,
            ))),
            other => {
                anyhow::bail!("unknown driver kind {other:?} (expected \"stub\", \"kimi-acp\", or \"opencode-acp\")")
            }
        }
    }

    pub fn validate(&self, cfg: &DriverConfig) -> anyhow::Result<()> {
        self.build(cfg).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> crate::config::Config {
        crate::config::Config::from_toml_str(
            r#"
api_url = "http://localhost:8181"
workspace_root = "/tmp/remoter-driver-factory-test"

[driver]
kind = "stub"
"#,
            Some("tok".to_string()),
        )
        .unwrap()
    }

    #[test]
    fn factory_builds_existing_kinds_and_rejects_unknown_ones() {
        let config = config();
        let factory = DriverFactory::new(&config);
        for kind in ["stub", "kimi-acp", "opencode-acp"] {
            let mut driver = config.driver.clone();
            driver.kind = kind.to_string();
            factory.validate(&driver).unwrap();
        }
        let mut driver = config.driver.clone();
        driver.kind = "unknown".to_string();
        let error = factory.validate(&driver).unwrap_err().to_string();
        assert!(error.contains("unknown driver kind"), "{error}");
    }

    #[test]
    fn factory_returns_injected_driver_for_every_driver_config() {
        let config = config();
        let injected: std::sync::Arc<dyn AgentDriver> = std::sync::Arc::new(stub::StubDriver::new(0, false));
        let factory = DriverFactory::new(&config).with_driver(injected.clone());

        for kind in ["stub", "kimi-acp", "opencode-acp", "unknown"] {
            let mut driver = config.driver.clone();
            driver.kind = kind.to_string();
            let built = factory.build(&driver).unwrap();
            assert!(std::sync::Arc::ptr_eq(&injected, &built), "{kind}");
        }
    }
}
