use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::SharedState;
use super::model::{self, AnalysisOutcome, AnalysisResponse, TriageOutcome};
use super::sandbox::{self, WriteScope};
use super::state::{
    ActiveWrite, AnalysisCircuit, BeginCall, BeginWrite, DoctorState, FailureClass, ProblemSource, QueuedProblem,
    WriteCircuit, WriteEnd,
};
use crate::client::{
    DiagnosticAction, DiagnosticAttempt, DiagnosticAttemptFinish, DiagnosticAttemptProgress, DiagnosticFinding,
    DoctorStatus, DoctorStatusUpdate, RemoterClient, doctor_budget_usage,
};
use crate::config::Config;
use crate::doctor_config::TokenBucket;
use crate::driver::{AgentDriver, DoctorRunOptions, DriverError, RunFailure, RunOutcome, RunSpec};
use crate::logstore::LogStore;
use crate::run::RunLogGuard;
use crate::session_log::SessionLogger;

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    config: Arc<Config>,
    client: RemoterClient,
    driver: Arc<dyn AgentDriver>,
    log_store: LogStore,
    state: SharedState,
    active_runs: Arc<Mutex<HashSet<i32>>>,
    wake: mpsc::Sender<()>,
    mut rx: mpsc::Receiver<()>,
    cancel: CancellationToken,
) {
    let path = super::state::state_path(&config.workspace_root);
    let mut worker = Worker {
        config,
        client,
        driver,
        log_store,
        state,
        active_runs,
        path,
        cancel,
        backend_pending_writes: Mutex::new(None),
    };
    if worker.config.execution.mode == crate::config::ExecutionMode::Container {
        crate::container::sweep_doctor(&worker.config.execution.docker_binary).await;
    }
    worker.restore_pending().await;
    let mut last_restore = std::time::Instant::now();
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        if worker.cancel.is_cancelled() {
            break;
        }
        if last_restore.elapsed() >= Duration::from_secs(30) {
            worker.restore_pending().await;
            last_restore = std::time::Instant::now();
        }
        worker.apply_controls().await;
        worker.flush_report_placeholders().await;
        worker.process_next_problem().await;
        worker.process_next_write().await;
        worker.heartbeat().await;
        tokio::select! {
            _ = tick.tick() => {}
            _ = rx.recv() => {}
            _ = worker.cancel.cancelled() => break,
        }
    }
    worker.heartbeat().await;
    drop(wake);
}

struct Worker {
    config: Arc<Config>,
    client: RemoterClient,
    driver: Arc<dyn AgentDriver>,
    log_store: LogStore,
    state: SharedState,
    active_runs: Arc<Mutex<HashSet<i32>>>,
    path: PathBuf,
    cancel: CancellationToken,
    backend_pending_writes: Mutex<Option<usize>>,
}

#[derive(Debug)]
struct CallFailure {
    message: String,
    class: FailureClass,
    session_id: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
}

impl Worker {
    fn persist(&self, state: &DoctorState) -> anyhow::Result<()> {
        state.save(&self.path)
    }

    async fn restore_pending(&self) {
        let findings = match self.client.pending_diagnostic_findings().await {
            Ok(findings) => findings,
            Err(error) => {
                tracing::warn!(target: "remoter_agent::doctor", %error, "could not restore pending Doctor findings");
                return;
            }
        };
        let mut state = self.state.lock().expect("Doctor state poisoned");
        for finding in findings {
            let source = ProblemSource::from_api_str(&finding.source);
            let log_id = state.allocate_log_id();
            let mut problem = QueuedProblem::new(
                source,
                finding.title,
                finding.source_excerpt.unwrap_or_default(),
                finding.source_task_id,
                finding.source_run_id,
                Utc::now(),
                log_id,
            );
            problem.fingerprint = finding.fingerprint;
            problem.finding_id = finding.id;
            problem.occurrences = finding.occurrences.max(1);
            problem.remediation_round = finding.remediation_round;
            problem.placeholder_created = true;
            problem.evidence = finding.evidence;
            state.restore(problem, &self.config.doctor, Utc::now());
        }
        if let Err(error) = self.persist(&state) {
            tracing::warn!(target: "remoter_agent::doctor", %error, "could not persist restored Doctor queue");
        }
    }

    async fn apply_controls(&self) {
        let controls = match self.client.doctor_controls().await {
            Ok(controls) => controls,
            Err(error) => {
                tracing::debug!(target: "remoter_agent::doctor", %error, "could not fetch Doctor controls");
                return;
            }
        };
        *self
            .backend_pending_writes
            .lock()
            .expect("Doctor pending writes poisoned") = controls.pending_writes;
        let mut state = self.state.lock().expect("Doctor state poisoned");
        state.apply_reset_generations(controls.analysis_reset_generation, controls.write_reset_generation);
        if let Err(error) = self.persist(&state) {
            tracing::warn!(target: "remoter_agent::doctor", %error, "could not persist Doctor reset generations");
        }
    }

    async fn flush_report_placeholders(&self) {
        let reports = self
            .state
            .lock()
            .expect("Doctor state poisoned")
            .placeholder_queue
            .iter()
            .filter(|problem| !problem.placeholder_created)
            .cloned()
            .collect::<Vec<_>>();
        for problem in reports {
            let body = model::placeholder_body(&problem, None);
            match self.client.put_diagnostic_finding(&problem.fingerprint, &body).await {
                Ok(finding) => {
                    let mut state = self.state.lock().expect("Doctor state poisoned");
                    if let Some(problem) = state
                        .placeholder_queue
                        .iter_mut()
                        .find(|queued| queued.fingerprint == problem.fingerprint)
                    {
                        problem.placeholder_created = true;
                        problem.finding_id = finding.id;
                    }
                    if let Some(problem) = state
                        .report_queue
                        .iter_mut()
                        .find(|queued| queued.fingerprint == problem.fingerprint)
                    {
                        problem.placeholder_created = true;
                        problem.finding_id = finding.id;
                    }
                    let _ = self.persist(&state);
                }
                Err(error) => {
                    tracing::warn!(target: "remoter_agent::doctor", fingerprint = %problem.fingerprint, %error, "could not create analyzing Doctor placeholder");
                }
            }
        }
    }

    async fn process_next_problem(&self) {
        let now = Utc::now();
        let (mut problem, mut bucket, allowed) = {
            let mut state = self.state.lock().expect("Doctor state poisoned");
            let Some(mut problem) = state.pop_next() else {
                return;
            };
            let mut bucket = if problem.source == ProblemSource::Report || problem.pending_verification {
                TokenBucket::Analysis
            } else {
                TokenBucket::Triage
            };
            let allowed = state.begin_call(bucket, &self.config.doctor, now);
            if matches!(allowed, BeginCall::Blocked(_)) {
                state.requeue(problem.clone());
            }
            if let BeginCall::Allowed { half_open_probe: true } = allowed {
                bucket = TokenBucket::Analysis;
            }
            if matches!(allowed, BeginCall::Allowed { .. }) {
                state.arm_call(&mut problem, bucket, self.config.doctor.unknown_usage(bucket));
            }
            if let Err(error) = self.persist(&state) {
                state.last_error = Some(format!("Doctor state persistence failed: {error}"));
                if matches!(allowed, BeginCall::Allowed { .. }) {
                    state.requeue(problem.clone());
                }
                return;
            }
            (problem, bucket, allowed)
        };
        let BeginCall::Allowed { half_open_probe } = allowed else {
            let reason = match allowed {
                BeginCall::Blocked(reason) => reason,
                BeginCall::Allowed { .. } => unreachable!(),
            };
            self.blocked_finding(&reason).await;
            if problem.source == ProblemSource::Report {
                let body = model::placeholder_body(&problem, Some(&reason));
                if let Ok(finding) = self.client.put_diagnostic_finding(&problem.fingerprint, &body).await {
                    let mut state = self.state.lock().expect("Doctor state poisoned");
                    if let Some(problem) = state
                        .report_queue
                        .iter_mut()
                        .find(|queued| queued.fingerprint == problem.fingerprint)
                    {
                        problem.placeholder_created = true;
                        problem.finding_id = finding.id;
                    }
                    let _ = self.persist(&state);
                }
            }
            return;
        };
        if half_open_probe {
            bucket = TokenBucket::Analysis;
        }
        if problem.source == ProblemSource::Report && !problem.placeholder_created {
            let body = model::placeholder_body(&problem, None);
            match self.client.put_diagnostic_finding(&problem.fingerprint, &body).await {
                Ok(finding) => {
                    problem.placeholder_created = true;
                    problem.finding_id = finding.id;
                }
                Err(error) => {
                    tracing::warn!(target: "remoter_agent::doctor", fingerprint = %problem.fingerprint, %error, "delaying report analysis until its placeholder is stored");
                    self.requeue(problem);
                    return;
                }
            }
        }
        if !self.confirm_half_open_probe(&problem, half_open_probe).await {
            return;
        }

        let prompt = if bucket == TokenBucket::Triage {
            model::triage_prompt(&problem)
        } else {
            model::analysis_prompt(&problem, problem.pending_verification)
        };
        let result = self
            .invoke_model(
                &problem,
                bucket,
                prompt,
                problem.session_id.clone(),
                true,
                self.read_timeout(),
                problem.log_id,
                None,
            )
            .await;
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(failure) => {
                self.model_failure(&problem, bucket, failure).await;
                return;
            }
        };
        problem.session_id = outcome.session_id.clone().or(problem.session_id);
        if bucket == TokenBucket::Triage {
            match model::parse_triage(&outcome.text) {
                Ok(TriageOutcome::Ignore) => {
                    self.model_success().await;
                    self.complete(problem);
                }
                Ok(TriageOutcome::NeedsDeepAnalysis) => {
                    self.model_success().await;
                    self.deep_analysis(problem).await;
                }
                Err(error) => {
                    self.protocol_failure(problem, bucket, outcome, error.to_string()).await;
                }
            }
        } else {
            match model::parse_analysis(&outcome.text) {
                Ok(response) => {
                    self.model_success().await;
                    self.finish_analysis(problem, response).await;
                }
                Err(error) => {
                    self.protocol_failure(problem, bucket, outcome, error.to_string()).await;
                }
            }
        }
    }

    async fn deep_analysis(&self, mut problem: QueuedProblem) {
        let allowed = {
            let mut state = self.state.lock().expect("Doctor state poisoned");
            let allowed = state.begin_call(TokenBucket::Analysis, &self.config.doctor, Utc::now());
            if matches!(allowed, BeginCall::Blocked(_)) {
                state.requeue(problem.clone());
            } else {
                state.arm_call(
                    &mut problem,
                    TokenBucket::Analysis,
                    self.config.doctor.unknown_usage(TokenBucket::Analysis),
                );
            }
            if let Err(error) = self.persist(&state) {
                tracing::warn!(target: "remoter_agent::doctor", %error, "could not persist analysis launch");
                if matches!(allowed, BeginCall::Allowed { .. }) {
                    state.requeue(problem.clone());
                }
                return;
            }
            allowed
        };
        let BeginCall::Allowed { half_open_probe } = allowed else {
            let reason = match allowed {
                BeginCall::Blocked(reason) => reason,
                BeginCall::Allowed { .. } => unreachable!(),
            };
            self.blocked_finding(&reason).await;
            return;
        };
        if !self.confirm_half_open_probe(&problem, half_open_probe).await {
            return;
        }
        let result = self
            .invoke_model(
                &problem,
                TokenBucket::Analysis,
                model::analysis_prompt(&problem, false),
                problem.session_id.clone(),
                true,
                self.read_timeout(),
                problem.log_id,
                None,
            )
            .await;
        match result {
            Ok(outcome) => {
                problem.session_id = outcome.session_id.clone().or(problem.session_id);
                match model::parse_analysis(&outcome.text) {
                    Ok(response) => {
                        self.model_success().await;
                        self.finish_analysis(problem, response).await;
                    }
                    Err(error) => {
                        self.protocol_failure(problem, TokenBucket::Analysis, outcome, error.to_string())
                            .await;
                    }
                }
            }
            Err(failure) => self.model_failure(&problem, TokenBucket::Analysis, failure).await,
        }
    }

    async fn finish_analysis(&self, mut problem: QueuedProblem, response: AnalysisResponse) {
        let existing_backend_finding =
            problem.finding_id.is_some() || problem.placeholder_created || problem.pending_verification;
        let outcome = match response.outcome {
            AnalysisOutcome::NotImportant if problem.source.is_log() && !existing_backend_finding => {
                problem.pending_verification = false;
                self.complete(problem);
                return;
            }
            AnalysisOutcome::NotImportant => "notImportant",
            AnalysisOutcome::NeedsAction => "needsAction",
            AnalysisOutcome::Resolved => "resolved",
        };
        let body = model::finding_body(&problem, outcome, Some(&response));
        match self.client.put_diagnostic_finding(&problem.fingerprint, &body).await {
            Ok(finding) => {
                self.comment_on_source(&problem, &finding).await;
                problem.finding_id = finding.id;
                problem.remediation_round = finding.remediation_round;
                problem.pending_verification = false;
                self.complete(problem);
            }
            Err(error) => {
                tracing::warn!(target: "remoter_agent::doctor", %error, "could not store Doctor analysis");
                self.requeue(problem);
            }
        }
    }

    async fn comment_on_source(&self, problem: &QueuedProblem, finding: &DiagnosticFinding) {
        let (Some(task_id), Some(finding_id)) = (problem.source_task_id, finding.id) else {
            return;
        };
        let text = format!(
            "Agent Doctor завершил анализ: {}. Подробнее: /diagnostics/{finding_id}.",
            model::sanitize(&problem.title)
        );
        if let Err(error) = self.client.add_comment(task_id, &text).await {
            tracing::warn!(target: "remoter_agent::doctor", task_id, %error, "could not link Doctor finding on source ticket");
        }
    }

    async fn model_failure(&self, problem: &QueuedProblem, bucket: TokenBucket, failure: CallFailure) {
        let half_open_probe = {
            let mut problem = problem.clone();
            problem.session_id = failure.session_id.clone().or(problem.session_id);
            let mut state = self.state.lock().expect("Doctor state poisoned");
            let half_open_probe = state.active_call.as_ref().is_some_and(|active| active.half_open_probe);
            state.analysis_failure(failure.class, &self.config.doctor, Utc::now());
            state.last_error = Some(model::sanitize(&failure.message));
            state.requeue(problem);
            let _ = self.persist(&state);
            half_open_probe
        };
        let reason = if failure.class == FailureClass::AuthOrQuota {
            "analysis_circuit_open"
        } else {
            "analysis_failure"
        };
        if bucket != TokenBucket::Remediation {
            self.blocked_finding(reason).await;
        }
        if half_open_probe && let Err(error) = self.publish_heartbeat().await {
            tracing::warn!(target: "remoter_agent::doctor", %error, "could not publish open circuit after failed half-open probe");
        }
    }

    async fn protocol_failure(
        &self,
        problem: QueuedProblem,
        bucket: TokenBucket,
        outcome: RunOutcome,
        message: String,
    ) {
        self.model_failure(
            &problem,
            bucket,
            CallFailure {
                message,
                class: FailureClass::Infrastructure,
                session_id: outcome.session_id,
                input_tokens: outcome.input_tokens,
                output_tokens: outcome.output_tokens,
            },
        )
        .await;
    }

    async fn model_success(&self) {
        let half_open_probe = {
            let mut state = self.state.lock().expect("Doctor state poisoned");
            let half_open_probe = state.active_call.as_ref().is_some_and(|active| active.half_open_probe);
            state.analysis_success();
            state.last_error = None;
            let _ = self.persist(&state);
            half_open_probe
        };
        if half_open_probe && let Err(error) = self.publish_heartbeat().await {
            tracing::warn!(target: "remoter_agent::doctor", %error, "could not publish closed circuit after successful half-open probe");
        }
    }

    fn complete(&self, problem: QueuedProblem) {
        let mut state = self.state.lock().expect("Doctor state poisoned");
        state.complete_problem(&problem);
        let _ = self.persist(&state);
    }

    fn complete_write(&self, problem: QueuedProblem) -> anyhow::Result<()> {
        let mut state = self.state.lock().expect("Doctor state poisoned");
        state.complete_problem(&problem);
        state.requeue(problem);
        self.persist(&state)
    }

    fn requeue(&self, problem: QueuedProblem) {
        let mut state = self.state.lock().expect("Doctor state poisoned");
        state.requeue(problem);
        let _ = self.persist(&state);
    }

    async fn confirm_half_open_probe(&self, problem: &QueuedProblem, half_open_probe: bool) -> bool {
        if !half_open_probe {
            return true;
        }
        let confirmed = match self.publish_heartbeat().await {
            Ok(status) if status.analysis_circuit == "halfOpen" => true,
            Ok(status) => {
                tracing::warn!(target: "remoter_agent::doctor", backend_circuit = %status.analysis_circuit, "delaying half-open probe because backend did not save halfOpen");
                false
            }
            Err(error) => {
                tracing::warn!(target: "remoter_agent::doctor", %error, "delaying half-open probe until its heartbeat is confirmed");
                false
            }
        };
        if !confirmed {
            self.requeue(problem.clone());
        }
        confirmed
    }

    async fn blocked_finding(&self, reason: &str) {
        let now = Utc::now();
        let should_create = {
            let state = self.state.lock().expect("Doctor state poisoned");
            state
                .daily_system_findings
                .get(reason)
                .is_none_or(|day| *day != now.date_naive())
        };
        if should_create {
            let (fingerprint, body) = model::system_finding(reason, now.date_naive());
            match self.client.put_diagnostic_finding(&fingerprint, &body).await {
                Ok(_) => {
                    let mut state = self.state.lock().expect("Doctor state poisoned");
                    state.mark_system_finding(reason, now);
                    let _ = self.persist(&state);
                }
                Err(error) => {
                    tracing::warn!(target: "remoter_agent::doctor", %error, "could not create blocked Doctor system finding");
                }
            }
        }
    }

    fn read_timeout(&self) -> Duration {
        Duration::from_secs(self.config.run_timeout_minutes.saturating_mul(60))
    }

    async fn process_next_write(&mut self) {
        if let Some(reason) = self.write_blocked_reason() {
            self.blocked_finding(reason).await;
            self.heartbeat().await;
            return;
        }
        let marker_result = {
            let active_runs = self.active_runs.lock().expect("Doctor active runs poisoned");
            if active_runs.is_empty() {
                Some(self.set_claim_pending(true))
            } else {
                None
            }
        };
        let Some(marker_result) = marker_result else {
            self.blocked_finding("conflicting_run").await;
            self.heartbeat().await;
            return;
        };
        if let Err(error) = marker_result {
            tracing::warn!(target: "remoter_agent::doctor", %error, "refusing to claim Doctor action without a persisted marker");
            self.blocked_finding("state_error").await;
            return;
        }
        let claimed = match self.client.claim_diagnostic_action().await {
            Ok(claimed) => claimed,
            Err(error) => {
                tracing::warn!(target: "remoter_agent::doctor", %error, "could not claim Doctor action");
                self.clear_claim_pending();
                return;
            }
        };
        if let Some(reason) = claimed.blocked_reason.as_deref() {
            self.blocked_finding(reason).await;
            self.heartbeat().await;
            self.clear_claim_pending();
            return;
        }
        let (Some(action), Some(attempt)) = (claimed.action, claimed.attempt) else {
            self.clear_claim_pending();
            return;
        };
        let Some(claim_token) = claimed.claim_token else {
            tracing::warn!(target: "remoter_agent::doctor", "claim-next returned an action without claimToken");
            self.fail_claim_persistence();
            return;
        };
        if claim_token.is_empty() {
            tracing::warn!(target: "remoter_agent::doctor", "claim-next returned an empty claimToken");
            self.fail_claim_persistence();
            return;
        }
        let Some(finding_id) = action.finding_id else {
            self.finish_claimed(
                attempt.id,
                &claim_token,
                "failed",
                "claimed action has no findingId".to_string(),
            )
            .await;
            return;
        };
        let Some(fingerprint) = self.finding_fingerprint(finding_id) else {
            self.finish_claimed(
                attempt.id,
                &claim_token,
                "failed",
                "claimed finding has no locally persisted fingerprint".to_string(),
            )
            .await;
            return;
        };
        let finding = match self.client.diagnostic_finding(&fingerprint).await {
            Ok(finding) => finding,
            Err(error) => {
                tracing::warn!(target: "remoter_agent::doctor", finding_id, %fingerprint, %error, "could not load claimed Doctor finding");
                self.finish_claimed(attempt.id, &claim_token, "failed", error.to_string())
                    .await;
                return;
            }
        };
        match action.kind.as_str() {
            "daemonOperation" => self.remediate(action, attempt, claim_token, finding).await,
            "createTask" => {
                self.clear_claim_pending();
                self.create_task(action, attempt, claim_token, finding).await;
            }
            _ => {
                self.finish_claimed(
                    attempt.id,
                    &claim_token,
                    "failed",
                    "action is not executable by the daemon".to_string(),
                )
                .await;
            }
        }
    }

    fn finding_fingerprint(&self, finding_id: i32) -> Option<String> {
        let state = self.state.lock().expect("Doctor state poisoned");
        state
            .recent
            .values()
            .chain(state.report_queue.iter())
            .chain(state.log_queue.iter())
            .chain(state.active_call.iter().map(|active| &active.problem))
            .find(|problem| problem.finding_id == Some(finding_id))
            .map(|problem| problem.fingerprint.clone())
    }

    fn write_blocked_reason(&self) -> Option<&'static str> {
        if !self.config.doctor.write_enabled {
            return Some("write_disabled");
        }
        if !self.active_runs.lock().expect("Doctor active runs poisoned").is_empty() {
            return Some("conflicting_run");
        }
        let now = Utc::now();
        let mut state = self.state.lock().expect("Doctor state poisoned");
        state.rollover(now);
        if state.write_circuit == WriteCircuit::Open {
            Some("write_circuit_open")
        } else if state.analysis_circuit != AnalysisCircuit::Closed {
            Some("analysis_circuit_open")
        } else if state.active_write.is_some() || !state.unknown_containers.is_empty() {
            Some("conflicting_run")
        } else if state
            .flood_cooldown_until
            .is_some_and(|until| until > Utc::now().timestamp())
        {
            Some("flood_guard")
        } else if state.remediation_tokens_used >= self.config.doctor.budget(TokenBucket::Remediation)
            || state.write_rounds_used >= self.config.doctor.daily_write_round_budget.unwrap_or(0)
        {
            Some("budget_exhausted")
        } else {
            None
        }
    }

    async fn remediate(
        &mut self,
        action: DiagnosticAction,
        attempt: DiagnosticAttempt,
        claim_token: String,
        finding: DiagnosticFinding,
    ) {
        let attempt_id = attempt.id;
        if let Some(reason) = self.write_blocked_reason() {
            self.finish_claimed(attempt_id, &claim_token, "failed", reason.to_string())
                .await;
            self.blocked_finding(reason).await;
            return;
        }
        let mut problem = self.problem_from_finding(&finding);
        if !remediation_round_within_limit(action.round, self.config.doctor.max_remediation_rounds) {
            self.finish_claimed(
                attempt_id,
                &claim_token,
                "failed",
                "maximum remediation rounds exceeded".to_string(),
            )
            .await;
            return;
        }
        if !self.active_runs.lock().expect("Doctor active runs poisoned").is_empty() {
            self.finish_claimed(attempt_id, &claim_token, "failed", "conflicting_run".to_string())
                .await;
            self.blocked_finding("conflicting_run").await;
            return;
        }
        let scope = match WriteScope::validate(&self.config, &action) {
            Ok(scope) => scope,
            Err(error) => {
                self.finish_claimed(attempt_id, &claim_token, "failed", error.to_string())
                    .await;
                return;
            }
        };
        problem.remediation_round = action.round;
        problem.pending_verification = true;
        let (begin, persist_error) = {
            let active_runs = self.active_runs.lock().expect("Doctor active runs poisoned");
            let conflicting = !active_runs.is_empty();
            let mut state = self.state.lock().expect("Doctor state poisoned");
            let begin = if conflicting {
                BeginWrite::Blocked("conflicting_run".to_string())
            } else {
                state.begin_write(
                    ActiveWrite {
                        attempt_id,
                        action_id: action.id,
                        fingerprint: problem.fingerprint.clone(),
                        source_task_id: problem.source_task_id,
                        started_at: Utc::now(),
                    },
                    &self.config.doctor,
                    Utc::now(),
                )
            };
            if matches!(begin, BeginWrite::Allowed) {
                state.arm_call(
                    &mut problem,
                    TokenBucket::Remediation,
                    self.config.doctor.unknown_usage(TokenBucket::Remediation),
                );
            }
            let persist_error = self.persist(&state).err();
            if let Some(error) = &persist_error {
                if matches!(begin, BeginWrite::Allowed) {
                    state.write_rounds_used = state.write_rounds_used.saturating_sub(1);
                }
                state.active_write = None;
                state.active_call = None;
                state.last_error = Some(format!("could not persist write launch: {error}"));
                tracing::warn!(target: "remoter_agent::doctor", %error, "could not persist write launch");
            }
            (begin, persist_error)
        };
        if let Some(error) = persist_error {
            self.finish_claimed(attempt_id, &claim_token, "failed", error.to_string())
                .await;
            return;
        }
        if let BeginWrite::Blocked(reason) = begin {
            self.finish_claimed(attempt_id, &claim_token, "failed", reason.clone())
                .await;
            self.blocked_finding(&reason).await;
            return;
        }
        let timeout = Duration::from_secs(
            action
                .timeout_secs
                .or_else(|| action.payload.get("timeoutSecs").and_then(|value| value.as_u64()))
                .unwrap_or(900)
                .max(1),
        );
        let initial_progress = self
            .client
            .diagnostic_attempt_progress(
                attempt_id,
                &DiagnosticAttemptProgress {
                    claim_token: claim_token.clone(),
                    session_id: problem.session_id.clone(),
                    transcript: self.transcript(problem.log_id).0,
                    truncated: false,
                    input_tokens: None,
                    output_tokens: None,
                    model: Some(self.config.doctor.analysis_model.clone()),
                    thinking: Some(self.config.doctor.analysis_thinking.clone()),
                },
            )
            .await;
        if let Err(error) = initial_progress {
            tracing::warn!(target: "remoter_agent::doctor", attempt_id, %error, "Doctor write lease could not be confirmed before sandbox launch");
            self.end_write(WriteEnd::Unknown);
            self.complete(problem);
            self.blocked_finding("write_circuit_open").await;
            return;
        }
        let result = self
            .invoke_model(
                &problem,
                TokenBucket::Remediation,
                model::remediation_prompt(&action),
                problem.session_id.clone(),
                false,
                timeout,
                problem.log_id,
                Some((attempt_id, claim_token.clone(), Some(&scope))),
            )
            .await;
        match result {
            Ok(outcome) => {
                problem.session_id = outcome.session_id.clone().or(problem.session_id);
                let (transcript, truncated) = self.transcript(problem.log_id);
                let finished = self
                    .client
                    .diagnostic_attempt_finish(
                        attempt_id,
                        &DiagnosticAttemptFinish {
                            claim_token: claim_token.clone(),
                            status: "succeeded".to_string(),
                            session_id: problem.session_id.clone(),
                            transcript,
                            truncated,
                            agent_summary: Some(model::sanitize(&outcome.text)),
                            verification_evidence: Some(model::sanitize(&outcome.text)),
                            input_tokens: outcome.input_tokens,
                            output_tokens: outcome.output_tokens,
                            model: Some(self.config.doctor.analysis_model.clone()),
                            thinking: Some(self.config.doctor.analysis_thinking.clone()),
                            result_error: None,
                        },
                    )
                    .await;
                if let Err(error) = finished {
                    tracing::warn!(target: "remoter_agent::doctor", attempt_id, %error, "Doctor write result is unknown because finish was not acknowledged");
                    self.end_write(WriteEnd::Unknown);
                    self.complete(problem);
                    self.blocked_finding("write_circuit_open").await;
                    return;
                }
                self.clear_claim_pending();
                self.end_write(WriteEnd::Succeeded);
                if let Err(error) = self.complete_write(problem.clone()) {
                    tracing::warn!(target: "remoter_agent::doctor", attempt_id, %error, "could not persist read-only verification after Doctor write");
                    self.end_write(WriteEnd::Unknown);
                    self.blocked_finding("write_circuit_open").await;
                    return;
                }
                self.verify_remediation(problem).await;
            }
            Err(failure) => {
                problem.session_id = failure.session_id.clone().or(problem.session_id);
                let mut unknown = matches!(failure.class, FailureClass::Timeout | FailureClass::ProcessLost)
                    || self.cancel.is_cancelled()
                    || failure.message.contains("no output");
                let (transcript, truncated) = self.transcript(problem.log_id);
                let finished = self
                    .client
                    .diagnostic_attempt_finish(
                        attempt_id,
                        &DiagnosticAttemptFinish {
                            claim_token: claim_token.clone(),
                            status: "failed".to_string(),
                            session_id: problem.session_id.clone(),
                            transcript,
                            truncated,
                            agent_summary: None,
                            verification_evidence: None,
                            input_tokens: failure.input_tokens,
                            output_tokens: failure.output_tokens,
                            model: Some(self.config.doctor.analysis_model.clone()),
                            thinking: Some(self.config.doctor.analysis_thinking.clone()),
                            result_error: Some(model::sanitize(&failure.message)),
                        },
                    )
                    .await;
                match finished {
                    Ok(()) => self.clear_claim_pending(),
                    Err(error) => {
                        unknown = true;
                        tracing::warn!(target: "remoter_agent::doctor", attempt_id, %error, "Doctor write failure was not acknowledged; result is unknown");
                    }
                }
                self.end_write(if unknown { WriteEnd::Unknown } else { WriteEnd::Abnormal });
                self.model_failure(&problem, TokenBucket::Remediation, failure).await;
                self.complete(problem);
                if unknown {
                    self.blocked_finding("write_circuit_open").await;
                }
            }
        }
    }

    async fn verify_remediation(&mut self, mut problem: QueuedProblem) {
        let allowed = {
            let mut state = self.state.lock().expect("Doctor state poisoned");
            state.take_queued(&problem.fingerprint);
            let allowed = state.begin_call(TokenBucket::Analysis, &self.config.doctor, Utc::now());
            if matches!(allowed, BeginCall::Allowed { .. }) {
                state.arm_call(
                    &mut problem,
                    TokenBucket::Analysis,
                    self.config.doctor.unknown_usage(TokenBucket::Analysis),
                );
            }
            if let Err(error) = self.persist(&state) {
                tracing::warn!(target: "remoter_agent::doctor", %error, "could not persist verification launch");
                state.requeue(problem.clone());
                return;
            }
            allowed
        };
        let BeginCall::Allowed { half_open_probe } = allowed else {
            self.requeue(problem);
            return;
        };
        if !self.confirm_half_open_probe(&problem, half_open_probe).await {
            return;
        }
        let result = self
            .invoke_model(
                &problem,
                TokenBucket::Analysis,
                model::analysis_prompt(&problem, true),
                problem.session_id.clone(),
                true,
                self.read_timeout(),
                problem.log_id,
                None,
            )
            .await;
        match result {
            Ok(outcome) => {
                problem.session_id = outcome.session_id.clone().or(problem.session_id);
                match model::parse_analysis(&outcome.text) {
                    Ok(response) => {
                        self.model_success().await;
                        self.finish_analysis(problem, response).await;
                    }
                    Err(error) => {
                        self.protocol_failure(problem, TokenBucket::Analysis, outcome, error.to_string())
                            .await;
                    }
                }
            }
            Err(failure) => self.model_failure(&problem, TokenBucket::Analysis, failure).await,
        }
    }

    fn end_write(&self, end: WriteEnd) {
        let mut state = self.state.lock().expect("Doctor state poisoned");
        state.end_write(end);
        let _ = self.persist(&state);
    }

    fn set_claim_pending(&self, pending: bool) -> anyhow::Result<()> {
        let mut state = self.state.lock().expect("Doctor state poisoned");
        state.write_claim_pending = pending;
        self.persist(&state)
    }

    fn clear_claim_pending(&self) {
        if let Err(error) = self.set_claim_pending(false) {
            tracing::warn!(target: "remoter_agent::doctor", %error, "could not clear Doctor claim marker");
            self.fail_claim_persistence();
        }
    }

    fn fail_claim_persistence(&self) {
        let mut state = self.state.lock().expect("Doctor state poisoned");
        state.write_circuit = WriteCircuit::Open;
        let _ = self.persist(&state);
    }

    async fn cleanup_unknown_container(&self, attempt_id: i32) -> bool {
        if self.config.execution.mode != crate::config::ExecutionMode::Container {
            return true;
        }
        {
            let mut state = self.state.lock().expect("Doctor state poisoned");
            state.unknown_containers.insert(attempt_id);
            let _ = self.persist(&state);
        }
        let removed = tokio::time::timeout(
            Duration::from_secs(1),
            crate::container::remove_doctor(&self.config.execution.docker_binary, attempt_id),
        )
        .await
        .unwrap_or(false);
        if removed {
            let mut state = self.state.lock().expect("Doctor state poisoned");
            state.unknown_containers.remove(&attempt_id);
            let _ = self.persist(&state);
        }
        removed
    }

    async fn finish_claimed(&self, attempt_id: i32, claim_token: &str, status: &str, reason: String) {
        let result = self
            .client
            .diagnostic_attempt_finish(
                attempt_id,
                &DiagnosticAttemptFinish {
                    claim_token: claim_token.to_string(),
                    status: status.to_string(),
                    result_error: Some(reason),
                    ..Default::default()
                },
            )
            .await;
        match result {
            Ok(()) => self.clear_claim_pending(),
            Err(error) => {
                tracing::warn!(target: "remoter_agent::doctor", attempt_id, %error, "could not finish claimed Doctor attempt");
                self.fail_claim_persistence();
            }
        }
    }

    fn problem_from_finding(&self, finding: &DiagnosticFinding) -> QueuedProblem {
        let mut state = self.state.lock().expect("Doctor state poisoned");
        if let Some(existing) = state.recent.get(&finding.fingerprint) {
            let mut problem = existing.clone();
            problem.finding_id = finding.id.or(problem.finding_id);
            problem.occurrences = finding.occurrences.max(problem.occurrences);
            problem.remediation_round = finding.remediation_round;
            return problem;
        }
        let log_id = state.allocate_log_id();
        let source = ProblemSource::from_api_str(&finding.source);
        let mut problem = QueuedProblem::new(
            source,
            finding.title.clone(),
            finding.source_excerpt.clone().unwrap_or_default(),
            finding.source_task_id,
            finding.source_run_id,
            Utc::now(),
            log_id,
        );
        problem.fingerprint = finding.fingerprint.clone();
        problem.finding_id = finding.id;
        problem.evidence = finding.evidence.clone();
        problem.occurrences = finding.occurrences.max(1);
        problem.remediation_round = finding.remediation_round;
        problem
    }

    async fn create_task(
        &self,
        action: DiagnosticAction,
        attempt: DiagnosticAttempt,
        claim_token: String,
        finding: DiagnosticFinding,
    ) {
        let result = self.client.create_diagnostic_task(&action, Some(&finding)).await;
        self.finish_attempt(
            attempt.id,
            &claim_token,
            DiagnosticAttemptFinish {
                status: if result.is_ok() { "succeeded" } else { "failed" }.to_string(),
                agent_summary: result.as_ref().ok().map(|id| format!("Created related bug #{id}")),
                result_error: result.err().map(|error| error.to_string()),
                ..Default::default()
            },
        )
        .await;
    }

    async fn finish_attempt(&self, attempt_id: i32, claim_token: &str, mut body: DiagnosticAttemptFinish) {
        body.claim_token = claim_token.to_string();
        if let Err(error) = self.client.diagnostic_attempt_finish(attempt_id, &body).await {
            tracing::warn!(target: "remoter_agent::doctor", attempt_id, %error, "could not finish Doctor attempt");
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn invoke_model(
        &self,
        _problem: &QueuedProblem,
        bucket: TokenBucket,
        prompt: String,
        resume_session: Option<String>,
        read_only: bool,
        timeout: Duration,
        log_id: i32,
        write: Option<(i32, String, Option<&WriteScope>)>,
    ) -> Result<RunOutcome, CallFailure> {
        let attempt_id = write.as_ref().map(|(id, _, _)| *id).unwrap_or(log_id);
        let startup = sandbox::start(
            &self.config,
            attempt_id,
            read_only,
            write.as_ref().and_then(|(_, _, scope)| *scope),
        );
        tokio::pin!(startup);
        let runtime = match tokio::time::timeout(timeout, async {
            tokio::select! {
                result = startup => result,
                _ = self.cancel.cancelled() => Err(anyhow::anyhow!("Doctor sandbox startup cancelled")),
            }
        })
        .await
        {
            Ok(Ok(runtime)) => runtime,
            Ok(Err(error)) => {
                self.charge(bucket, None, None);
                let cleanup_failed = write.is_some() && !self.cleanup_unknown_container(attempt_id).await;
                return Err(CallFailure {
                    message: error.to_string(),
                    class: if cleanup_failed {
                        FailureClass::ProcessLost
                    } else {
                        FailureClass::Infrastructure
                    },
                    session_id: resume_session.clone(),
                    input_tokens: None,
                    output_tokens: None,
                });
            }
            Err(_) => {
                self.charge(bucket, None, None);
                if write.is_some() {
                    self.cleanup_unknown_container(attempt_id).await;
                }
                return Err(CallFailure {
                    message: format!("Doctor sandbox startup timed out after {}s", timeout.as_secs()),
                    class: FailureClass::Timeout,
                    session_id: resume_session.clone(),
                    input_tokens: None,
                    output_tokens: None,
                });
            }
        };
        let (logger, _guard) = match self.log_store.open_run(0, log_id) {
            Ok(logger) => (
                SessionLogger::new(logger),
                Some(RunLogGuard::new(self.log_store.clone(), 0, log_id)),
            ),
            Err(_) => (SessionLogger::noop(), None),
        };
        let (model, thinking) = if bucket == TokenBucket::Triage {
            (
                self.config.doctor.triage_model.clone(),
                self.config.doctor.triage_thinking.clone(),
            )
        } else {
            (
                self.config.doctor.analysis_model.clone(),
                self.config.doctor.analysis_thinking.clone(),
            )
        };
        let spec = RunSpec {
            task_id: 0,
            run_id: log_id,
            cwd: self.config.doctor.source_dir.clone(),
            prompt,
            kind: "doctor",
            resume_session,
            fork_session: None,
            fallback_prompt: None,
            branch: String::new(),
            env: vec![
                ("CI".to_string(), "1".to_string()),
                ("REMOTER_DOCTOR".to_string(), "1".to_string()),
            ],
            exec: runtime.exec.clone(),
            config_options: vec![("model".to_string(), model), ("thinking".to_string(), thinking)],
            logger,
            phase_tx: None,
            doctor: Some(DoctorRunOptions { read_only }),
        };
        let mut run = self.driver.run(spec);
        let mut progress = tokio::time::interval(Duration::from_secs(5));
        progress.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let result = tokio::time::timeout(timeout, async {
            loop {
                tokio::select! {
                    result = &mut run => break result,
                    _ = self.cancel.cancelled() => {
                        break Err(RunFailure::new(DriverError::Stalled("Doctor run cancelled".to_string()), None));
                    }
                    _ = progress.tick(), if write.is_some() => {
                        if let Some((attempt_id, claim_token, _)) = &write {
                            let (transcript, truncated) = self.transcript(log_id);
                            let progress_result = self.client.diagnostic_attempt_progress(*attempt_id, &DiagnosticAttemptProgress {
                                claim_token: claim_token.clone(),
                                session_id: None,
                                transcript,
                                truncated,
                                input_tokens: None,
                                output_tokens: None,
                                model: None,
                                thinking: None,
                            }).await;
                            if let Err(error) = progress_result
                                && matches!(error.status, Some(reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::CONFLICT | reqwest::StatusCode::GONE))
                            {
                                break Err(RunFailure::new(
                                    DriverError::Stalled(format!("Doctor write lease was lost: {error}")),
                                    None,
                                ));
                            }
                        }
                    }
                }
            }
        })
        .await;
        drop(run);
        let teardown = runtime.teardown();
        tokio::pin!(teardown);
        let teardown_result = tokio::time::timeout(timeout, async {
            tokio::select! {
                result = teardown => result,
                _ = self.cancel.cancelled() => Err(anyhow::anyhow!("Doctor sandbox teardown cancelled")),
            }
        })
        .await;
        let teardown_failure = match teardown_result {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some((error.to_string(), FailureClass::ProcessLost)),
            Err(_) => Some((
                format!("Doctor sandbox teardown timed out after {}s", timeout.as_secs()),
                FailureClass::Timeout,
            )),
        };
        if let Some((message, class)) = teardown_failure {
            self.charge(bucket, None, None);
            if write.is_some() {
                self.cleanup_unknown_container(attempt_id).await;
            }
            return Err(CallFailure {
                message,
                class,
                session_id: None,
                input_tokens: None,
                output_tokens: None,
            });
        }
        let result = match result {
            Ok(result) => result,
            Err(_) => {
                self.charge(bucket, None, None);
                return Err(CallFailure {
                    message: format!("Doctor ACP call timed out after {}s", timeout.as_secs()),
                    class: FailureClass::Timeout,
                    session_id: None,
                    input_tokens: None,
                    output_tokens: None,
                });
            }
        };
        match result {
            Ok(outcome) => {
                self.charge(bucket, outcome.input_tokens, outcome.output_tokens);
                Ok(outcome)
            }
            Err(failure) => {
                self.charge(bucket, failure.input_tokens, failure.output_tokens);
                Err(CallFailure {
                    class: failure_class(&failure.source),
                    message: failure.source.to_string(),
                    session_id: failure.session_id,
                    input_tokens: failure.input_tokens,
                    output_tokens: failure.output_tokens,
                })
            }
        }
    }

    fn charge(&self, bucket: TokenBucket, input: Option<i64>, output: Option<i64>) {
        let mut state = self.state.lock().expect("Doctor state poisoned");
        state.charge(bucket, input, output, self.config.doctor.unknown_usage(bucket));
        if let Err(error) = self.persist(&state) {
            state.last_error = Some(format!("could not persist Doctor token usage: {error}"));
        }
    }

    fn transcript(&self, log_id: i32) -> (Vec<serde_json::Value>, bool) {
        read_transcript(&self.log_store, log_id)
    }

    async fn heartbeat(&self) {
        if let Err(error) = self.publish_heartbeat().await {
            tracing::debug!(target: "remoter_agent::doctor", %error, "could not publish Doctor heartbeat");
        }
    }

    async fn publish_heartbeat(&self) -> Result<DoctorStatus, crate::client::ClientError> {
        let now = Utc::now();
        let update = {
            let active_runs = self.active_runs.lock().expect("Doctor active runs poisoned");
            let has_active_run = !active_runs.is_empty();
            let mut state = self.state.lock().expect("Doctor state poisoned");
            let previous_day = state.utc_day;
            state.rollover(now);
            if state.utc_day != previous_day {
                let _ = self.persist(&state);
            }
            let (triage_tokens_used, triage_token_limit) =
                doctor_budget_usage(state.triage_tokens_used, self.config.doctor.budget(TokenBucket::Triage));
            let (analysis_tokens_used, analysis_token_limit) = doctor_budget_usage(
                state.analysis_tokens_used,
                self.config.doctor.budget(TokenBucket::Analysis),
            );
            let (remediation_tokens_used, remediation_token_limit) = doctor_budget_usage(
                state.remediation_tokens_used,
                self.config.doctor.budget(TokenBucket::Remediation),
            );
            let (write_rounds_used, write_round_limit) = doctor_budget_usage(
                state.write_rounds_used,
                self.config.doctor.daily_write_round_budget.unwrap_or(0),
            );
            DoctorStatusUpdate {
                budget_day: state.utc_day,
                triage_tokens_used,
                triage_token_limit,
                analysis_tokens_used,
                analysis_token_limit,
                remediation_tokens_used,
                remediation_token_limit,
                write_rounds_used,
                write_round_limit,
                pending_analysis: state.report_queue.len() + state.log_queue.len(),
                pending_writes: self
                    .backend_pending_writes
                    .lock()
                    .expect("Doctor pending writes poisoned")
                    .unwrap_or(usize::from(state.active_write.is_some() || state.write_claim_pending)),
                analysis_circuit: match state.analysis_circuit {
                    AnalysisCircuit::Closed => "closed",
                    AnalysisCircuit::Open => "open",
                    AnalysisCircuit::HalfOpen => "halfOpen",
                }
                .to_string(),
                write_circuit: match state.write_circuit {
                    WriteCircuit::Closed => "closed",
                    WriteCircuit::Open => "open",
                }
                .to_string(),
                blocked_reason: if !self.config.doctor.write_enabled {
                    Some("write_disabled".to_string())
                } else if has_active_run {
                    Some("conflicting_run".to_string())
                } else {
                    blocked_reason(&state, &self.config, now)
                },
                last_error: state.last_error.as_deref().map(model::sanitize),
                cooldown_until: cooldown(&state, &self.config.doctor),
                analysis_reset_applied: state.applied_analysis_reset_generation,
                write_reset_applied: state.applied_write_reset_generation,
            }
        };
        let status = self.client.put_doctor_status(&update).await?;
        if let Some(reason) = update.blocked_reason.as_deref()
            && !matches!(reason, "write_disabled" | "conflicting_run" | "state_error")
        {
            self.blocked_finding(reason).await;
        }
        Ok(status)
    }
}

fn read_transcript(log_store: &LogStore, log_id: i32) -> (Vec<serde_json::Value>, bool) {
    let Ok(total) = log_store.count_entries(0, log_id) else {
        return (Vec::new(), false);
    };
    let from_seq = (total - 1000).max(0);
    let Ok((entries, _)) = log_store.read(0, log_id, Some(from_seq), None, Some(1000)) else {
        return (Vec::new(), false);
    };
    let truncated = total > entries.len() as i64;
    let entries = entries
        .into_iter()
        .map(|entry| {
            serde_json::to_value(entry)
                .map(model::sanitize_value)
                .unwrap_or(serde_json::Value::Null)
        })
        .collect();
    (entries, truncated)
}

fn cooldown(state: &DoctorState, config: &crate::doctor_config::DoctorConfig) -> Option<DateTime<Utc>> {
    if state.analysis_human_reset_required {
        return None;
    }
    let timestamp = match state.analysis_circuit {
        AnalysisCircuit::Open => state
            .analysis_opened_at?
            .saturating_add(i64::try_from(config.analysis_circuit_cooldown_secs).unwrap_or(i64::MAX)),
        _ => state.flood_cooldown_until?,
    };
    DateTime::from_timestamp(timestamp, 0)
}

fn blocked_reason(state: &DoctorState, config: &Config, now: DateTime<Utc>) -> Option<String> {
    if state.write_circuit == WriteCircuit::Open {
        return Some("write_circuit_open".to_string());
    }
    if state.analysis_circuit != AnalysisCircuit::Closed {
        return Some("analysis_circuit_open".to_string());
    }
    if state.active_write.is_some() || state.write_claim_pending || !state.unknown_containers.is_empty() {
        return Some("conflicting_run".to_string());
    }
    if state.flood_cooldown_until.is_some_and(|until| until > now.timestamp()) {
        return Some("flood_guard".to_string());
    }
    for bucket in [TokenBucket::Triage, TokenBucket::Analysis, TokenBucket::Remediation] {
        if state.used(bucket) >= config.doctor.budget(bucket) {
            return Some("budget_exhausted".to_string());
        }
    }
    if state.write_rounds_used >= config.doctor.daily_write_round_budget.unwrap_or(0) {
        return Some("budget_exhausted".to_string());
    }
    if !config.doctor.write_enabled {
        return Some("write_disabled".to_string());
    }
    state.last_error.as_ref().map(|_| "state_error".to_string())
}

fn remediation_round_within_limit(round: u32, max_rounds: u32) -> bool {
    round <= max_rounds
}

fn failure_class(error: &DriverError) -> FailureClass {
    match error {
        DriverError::Stalled(_) => FailureClass::Timeout,
        DriverError::Permanent(message)
            if {
                let lower = message.to_lowercase();
                lower.contains("quota")
                    || lower.contains("authentication")
                    || lower.contains("invalid api key")
                    || lower.contains("http 401")
            } =>
        {
            FailureClass::AuthOrQuota
        }
        DriverError::Permanent(_) => FailureClass::Infrastructure,
        DriverError::Transient(_) => FailureClass::ProcessLost,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use wiremock::ResponseTemplate;

    #[derive(Clone, Default)]
    struct CountDriver(Arc<std::sync::atomic::AtomicUsize>);

    #[async_trait::async_trait]
    impl AgentDriver for CountDriver {
        async fn run(&self, _spec: RunSpec) -> Result<RunOutcome, RunFailure> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(RunOutcome {
                session_id: None,
                text: String::new(),
                input_tokens: Some(0),
                output_tokens: Some(0),
                model: None,
                thinking: None,
            })
        }
    }

    #[derive(Clone)]
    struct KnownFailureDriver;

    #[async_trait::async_trait]
    impl AgentDriver for KnownFailureDriver {
        async fn run(&self, _spec: RunSpec) -> Result<RunOutcome, RunFailure> {
            Err(RunFailure {
                source: DriverError::Permanent("approved command exited 1".to_string()),
                session_id: Some("session-1".to_string()),
                input_tokens: Some(1),
                output_tokens: Some(1),
            })
        }
    }

    #[derive(Clone)]
    struct PermanentWriteDriver {
        marker: PathBuf,
    }

    #[async_trait::async_trait]
    impl AgentDriver for PermanentWriteDriver {
        async fn run(&self, _spec: RunSpec) -> Result<RunOutcome, RunFailure> {
            std::fs::write(&self.marker, "mutation").unwrap();
            Err(RunFailure {
                source: DriverError::Permanent("agent ended the turn with no output".to_string()),
                session_id: Some("session-1".to_string()),
                input_tokens: Some(1),
                output_tokens: Some(2),
            })
        }
    }

    #[derive(Clone, Default)]
    struct ScriptedDriver {
        outcomes: Arc<Mutex<std::collections::VecDeque<String>>>,
        read_only_calls: Arc<Mutex<Vec<bool>>>,
        prompts: Arc<Mutex<Vec<String>>>,
    }

    impl ScriptedDriver {
        fn new(outcomes: impl IntoIterator<Item = String>) -> Self {
            Self {
                outcomes: Arc::new(Mutex::new(outcomes.into_iter().collect())),
                read_only_calls: Arc::new(Mutex::new(Vec::new())),
                prompts: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait::async_trait]
    impl AgentDriver for ScriptedDriver {
        async fn run(&self, spec: RunSpec) -> Result<RunOutcome, RunFailure> {
            let read_only = spec.doctor.expect("Doctor run options").read_only;
            self.read_only_calls.lock().unwrap().push(read_only);
            self.prompts.lock().unwrap().push(spec.prompt);
            let text = self.outcomes.lock().unwrap().pop_front().expect("scripted outcome");
            Ok(RunOutcome {
                session_id: Some("session-1".to_string()),
                text,
                input_tokens: Some(1),
                output_tokens: Some(2),
                model: None,
                thinking: None,
            })
        }
    }

    #[derive(Clone)]
    struct BlockingDriver {
        outcomes: Arc<Mutex<std::collections::VecDeque<Result<String, DriverError>>>>,
        started: Arc<tokio::sync::Semaphore>,
        release: Arc<tokio::sync::Semaphore>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
        read_only_calls: Arc<Mutex<Vec<bool>>>,
    }

    impl BlockingDriver {
        fn new(outcomes: impl IntoIterator<Item = Result<String, DriverError>>) -> Self {
            Self {
                outcomes: Arc::new(Mutex::new(outcomes.into_iter().collect())),
                started: Arc::new(tokio::sync::Semaphore::new(0)),
                release: Arc::new(tokio::sync::Semaphore::new(0)),
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                read_only_calls: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait::async_trait]
    impl AgentDriver for BlockingDriver {
        async fn run(&self, spec: RunSpec) -> Result<RunOutcome, RunFailure> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.read_only_calls
                .lock()
                .unwrap()
                .push(spec.doctor.expect("Doctor run options").read_only);
            self.started.add_permits(1);
            if call == 0 {
                self.release.acquire().await.expect("probe release closed").forget();
            }
            let outcome = self.outcomes.lock().unwrap().pop_front().expect("scripted outcome");
            match outcome {
                Ok(text) => Ok(RunOutcome {
                    session_id: Some("session-1".to_string()),
                    text,
                    input_tokens: Some(1),
                    output_tokens: Some(2),
                    model: None,
                    thinking: None,
                }),
                Err(source) => Err(RunFailure {
                    source,
                    session_id: Some("session-1".to_string()),
                    input_tokens: Some(1),
                    output_tokens: Some(2),
                }),
            }
        }
    }

    fn blocked_worker(
        dir: &Path,
        server_url: &str,
        write_enabled: bool,
    ) -> (Worker, SharedState, Arc<Mutex<HashSet<i32>>>) {
        let toml = format!(
            "api_url = \"{server_url}\"\nworkspace_root = \"{}\"\n\n[doctor]\nwrite_enabled = {write_enabled}\nremediation_daily_token_budget = 100\ndaily_write_round_budget = 1\n\n[driver]\nkind = \"stub\"",
            dir.display()
        );
        let config = Arc::new(Config::from_toml_str(&toml, Some("token".to_string())).unwrap());
        let log_store = LogStore::new(&crate::config::LogsConfig {
            dir: Some(dir.join("logs")),
            retention_days: 7,
        })
        .unwrap();
        let state = Arc::new(Mutex::new(DoctorState::default()));
        let active_runs = Arc::new(Mutex::new(HashSet::new()));
        let worker = Worker {
            config,
            client: RemoterClient::new(server_url, "token", None),
            driver: Arc::new(crate::driver::stub::StubDriver::new(0, false)),
            log_store,
            state: state.clone(),
            active_runs: active_runs.clone(),
            path: dir.join("doctor-state.json"),
            cancel: CancellationToken::new(),
            backend_pending_writes: Mutex::new(None),
        };
        (worker, state, active_runs)
    }

    fn sandbox_worker(dir: &Path, server_url: &str, driver: Arc<dyn AgentDriver>) -> (Worker, SharedState, PathBuf) {
        let source = dir.join("source");
        let scratch = dir.join("scratch");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        let toml = format!(
            "api_url = \"{server_url}\"\nworkspace_root = \"{}\"\n\n[execution]\nmode = \"bwrap\"\n\n[doctor]\nwrite_enabled = true\nsource_dir = \"{}\"\nallowed_write_roots = [\"{}\"]\ntriage_daily_token_budget = 100\nanalysis_daily_token_budget = 100\nremediation_daily_token_budget = 100\ndaily_write_round_budget = 1\n\n[driver]\nkind = \"stub\"",
            dir.display(),
            source.display(),
            scratch.display()
        );
        let config = Arc::new(Config::from_toml_str(&toml, Some("token".to_string())).unwrap());
        let log_store = LogStore::new(&crate::config::LogsConfig {
            dir: Some(dir.join("logs")),
            retention_days: 7,
        })
        .unwrap();
        let state = Arc::new(Mutex::new(DoctorState::default()));
        let worker = Worker {
            config,
            client: RemoterClient::new(server_url, "token", None),
            driver,
            log_store,
            state: state.clone(),
            active_runs: Arc::new(Mutex::new(HashSet::new())),
            path: dir.join("doctor-state.json"),
            cancel: CancellationToken::new(),
            backend_pending_writes: Mutex::new(None),
        };
        (worker, state, scratch)
    }

    fn queue_two_findings_behind_open_circuit(state: &SharedState) {
        let mut state = state.lock().unwrap();
        state.analysis_circuit = AnalysisCircuit::Open;
        state.analysis_opened_at = Some(Utc::now().timestamp() - 1801);
        for title in ["first finding", "second finding"] {
            state.log_queue.push_back(QueuedProblem::new(
                ProblemSource::DaemonLog,
                title.to_string(),
                "excerpt".to_string(),
                None,
                None,
                Utc::now(),
                -1,
            ));
        }
    }

    fn saved_doctor_status(request: &wiremock::Request) -> ResponseTemplate {
        let status = serde_json::from_slice::<serde_json::Value>(&request.body).unwrap();
        ResponseTemplate::new(200).set_body_json(status)
    }

    struct EchoDoctorStatus;

    impl wiremock::Respond for EchoDoctorStatus {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            saved_doctor_status(request)
        }
    }

    struct OpenDoctorStatus;

    impl wiremock::Respond for OpenDoctorStatus {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let mut status = serde_json::from_slice::<serde_json::Value>(&request.body).unwrap();
            status["analysisCircuit"] = serde_json::json!("open");
            ResponseTemplate::new(200).set_body_json(status)
        }
    }

    struct ApiPutResponder;

    impl wiremock::Respond for ApiPutResponder {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            if request.url.path() == "/api/v1/agent/doctor-status" {
                saved_doctor_status(request)
            } else {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"fingerprint": "blocked"}))
            }
        }
    }

    fn heartbeat_circuits(requests: &[wiremock::Request]) -> Vec<String> {
        requests
            .iter()
            .filter(|request| request.url.path() == "/api/v1/agent/doctor-status")
            .map(|request| {
                serde_json::from_slice::<serde_json::Value>(&request.body).unwrap()["analysisCircuit"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    #[tokio::test]
    async fn half_open_failure_keeps_second_probe_blocked() {
        use wiremock::{
            Mock, MockServer,
            matchers::{method, path, path_regex},
        };

        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/api/v1/agent/doctor-status"))
            .respond_with(EchoDoctorStatus)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path_regex("^/api/v1/agent/diagnostic-findings/"))
            .respond_with(ApiPutResponder)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-half-open-failure-{}", std::process::id()));
        let driver = BlockingDriver::new([Err(DriverError::Transient("probe failed".to_string()))]);
        let (worker, state, _) = sandbox_worker(&dir, &server.uri(), Arc::new(driver.clone()));
        queue_two_findings_behind_open_circuit(&state);
        let worker = Arc::new(worker);

        worker.heartbeat().await;
        let first = {
            let worker = worker.clone();
            tokio::spawn(async move { worker.process_next_problem().await })
        };
        tokio::time::timeout(Duration::from_secs(5), driver.started.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        worker.process_next_problem().await;
        assert_eq!(driver.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        {
            let state = state.lock().unwrap();
            assert_eq!(state.analysis_circuit, AnalysisCircuit::HalfOpen);
            assert!(state.active_call.as_ref().is_some_and(|active| active.half_open_probe));
            assert_eq!(state.log_queue.len(), 1);
        }

        driver.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .unwrap()
            .unwrap();
        worker.process_next_problem().await;
        assert_eq!(driver.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(state.lock().unwrap().analysis_circuit, AnalysisCircuit::Open);
        assert_eq!(driver.read_only_calls.lock().unwrap().as_slice(), [true]);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(heartbeat_circuits(&requests), ["open", "halfOpen", "open"]);
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn half_open_success_publishes_closed_before_draining_queue() {
        use wiremock::{
            Mock, MockServer,
            matchers::{method, path, path_regex},
        };

        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/api/v1/agent/doctor-status"))
            .respond_with(EchoDoctorStatus)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path_regex("^/api/v1/agent/diagnostic-findings/"))
            .respond_with(ApiPutResponder)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-half-open-success-{}", std::process::id()));
        let driver = BlockingDriver::new([
            Ok("{\"outcome\":\"notImportant\",\"resolution\":\"recovered\"}".to_string()),
            Ok("{\"outcome\":\"ignore\"}".to_string()),
        ]);
        let (worker, state, _) = sandbox_worker(&dir, &server.uri(), Arc::new(driver.clone()));
        queue_two_findings_behind_open_circuit(&state);
        let worker = Arc::new(worker);

        worker.heartbeat().await;
        let first = {
            let worker = worker.clone();
            tokio::spawn(async move { worker.process_next_problem().await })
        };
        tokio::time::timeout(Duration::from_secs(5), driver.started.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        worker.process_next_problem().await;
        assert_eq!(driver.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(state.lock().unwrap().active_call.is_some());

        driver.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.lock().unwrap().analysis_circuit, AnalysisCircuit::Closed);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(heartbeat_circuits(&requests), ["open", "halfOpen", "closed"]);

        worker.process_next_problem().await;
        assert_eq!(driver.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(driver.read_only_calls.lock().unwrap().as_slice(), [true, true]);
        assert!(state.lock().unwrap().log_queue.is_empty());
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn unconfirmed_half_open_heartbeat_never_starts_probe() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/api/v1/agent/doctor-status"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-half-open-heartbeat-{}", std::process::id()));
        let driver = BlockingDriver::new([Ok("{\"outcome\":\"notImportant\"}".to_string())]);
        let (worker, state, _) = sandbox_worker(&dir, &server.uri(), Arc::new(driver.clone()));
        queue_two_findings_behind_open_circuit(&state);

        worker.process_next_problem().await;
        assert_eq!(driver.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(driver.read_only_calls.lock().unwrap().is_empty());
        let state = state.lock().unwrap();
        assert_eq!(state.analysis_circuit, AnalysisCircuit::Open);
        assert!(state.active_call.is_none());
        assert_eq!(state.log_queue.len(), 2);
        drop(state);
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn backend_open_response_to_half_open_heartbeat_never_starts_probe() {
        use wiremock::{
            Mock, MockServer,
            matchers::{method, path},
        };

        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/api/v1/agent/doctor-status"))
            .respond_with(OpenDoctorStatus)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-half-open-backend-open-{}", std::process::id()));
        let driver = BlockingDriver::new([Ok("{\"outcome\":\"notImportant\"}".to_string())]);
        let (worker, state, _) = sandbox_worker(&dir, &server.uri(), Arc::new(driver.clone()));
        queue_two_findings_behind_open_circuit(&state);

        worker.process_next_problem().await;
        assert_eq!(driver.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(driver.read_only_calls.lock().unwrap().is_empty());
        assert_eq!(state.lock().unwrap().analysis_circuit, AnalysisCircuit::Open);
        assert_eq!(state.lock().unwrap().log_queue.len(), 2);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(heartbeat_circuits(&requests), ["halfOpen"]);
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn needs_action_round_zero_write_and_read_only_verification_complete() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_json, method, path},
        };

        let server = MockServer::start().await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-e2e-{}", std::process::id()));
        let source = dir.join("source");
        let scratch = dir.join("scratch");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        let toml = format!(
            "api_url = \"{}\"\nworkspace_root = \"{}\"\n\n[execution]\nmode = \"bwrap\"\n\n[doctor]\nwrite_enabled = true\nsource_dir = \"{}\"\nallowed_write_roots = [\"{}\"]\ntriage_daily_token_budget = 100\nanalysis_daily_token_budget = 100\nremediation_daily_token_budget = 100\ndaily_write_round_budget = 1\n\n[driver]\nkind = \"stub\"",
            server.uri(),
            dir.display(),
            source.display(),
            scratch.display()
        );
        let config = Arc::new(Config::from_toml_str(&toml, Some("token".to_string())).unwrap());
        let log_store = LogStore::new(&crate::config::LogsConfig {
            dir: Some(dir.join("logs")),
            retention_days: 7,
        })
        .unwrap();
        let state = Arc::new(Mutex::new(DoctorState::default()));
        let driver = ScriptedDriver::new([
            "write completed".to_string(),
            "{\"outcome\":\"resolved\",\"verificationEvidence\":\"cargo test passed\"}".to_string(),
        ]);
        let mut worker = Worker {
            config,
            client: RemoterClient::new(&server.uri(), "token", None),
            driver: Arc::new(driver.clone()),
            log_store,
            state: state.clone(),
            active_runs: Arc::new(Mutex::new(HashSet::new())),
            path: dir.join("doctor-state.json"),
            cancel: CancellationToken::new(),
            backend_pending_writes: Mutex::new(None),
        };
        let mut problem = QueuedProblem::new(
            ProblemSource::Report,
            "Build fails".to_string(),
            "exit 1".to_string(),
            None,
            None,
            Utc::now(),
            -1,
        );
        problem.finding_id = Some(41);
        let action = serde_json::json!({
            "key": "repair",
            "kind": "daemonOperation",
            "title": "Repair build",
            "objective": "Fix the build",
            "proposedCommands": ["cargo test"],
            "expectedOutcome": "Build passes",
            "verificationPlan": "Run cargo test",
            "risk": "low",
            "writablePaths": [scratch.to_string_lossy()],
            "timeoutSecs": 60
        });
        let needs_action = AnalysisResponse {
            outcome: AnalysisOutcome::NeedsAction,
            title: Some("Build failure".to_string()),
            body: Some("Reproducible failure".to_string()),
            resolution: None,
            severity: Some("warning".to_string()),
            actions: vec![action],
            verification_evidence: None,
        };
        let finding_path = format!("/api/v1/agent/diagnostic-findings/{}", problem.fingerprint);
        let needs_body = model::finding_body(&problem, "needsAction", Some(&needs_action));
        Mock::given(method("PUT"))
            .and(path(&finding_path))
            .and(body_json(needs_body))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 41,
                "fingerprint": problem.fingerprint,
                "source": "report",
                "status": "open"
            })))
            .expect(1)
            .mount(&server)
            .await;
        worker.finish_analysis(problem.clone(), needs_action).await;

        Mock::given(method("POST"))
            .and(path("/api/v1/agent/diagnostic-actions/claim-next"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "action": {
                    "id": 31,
                    "findingId": 41,
                    "kind": "daemonOperation",
                    "round": 0,
                    "payload": {"objective": "proposed", "risk": "proposed-risk"},
                    "approvedObjective": "Fix the build",
                    "approvedRisk": "low",
                    "approvedTimeoutSecs": 60,
                    "approvedWritablePaths": [scratch.to_string_lossy()]
                },
                "attempt": {"id": 51, "actionId": 31, "attempt": 1, "status": "running"},
                "claimToken": "lease-token",
                "blockedReason": null
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(&finding_path))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 41,
                "fingerprint": problem.fingerprint,
                "source": "report",
                "status": "open",
                "title": "Build failure",
                "sourceExcerpt": "exit 1",
                "occurrences": 1
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/agent/diagnostic-attempts/51/progress"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::Value::Null))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/agent/diagnostic-attempts/51/finish"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::Value::Null))
            .expect(1)
            .mount(&server)
            .await;
        let resolved = AnalysisResponse {
            outcome: AnalysisOutcome::Resolved,
            title: None,
            body: None,
            resolution: None,
            severity: None,
            actions: Vec::new(),
            verification_evidence: Some(serde_json::json!("cargo test passed")),
        };
        let resolved_body = model::finding_body(&problem, "resolved", Some(&resolved));
        Mock::given(method("PUT"))
            .and(path(&finding_path))
            .and(body_json(resolved_body))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 41,
                "fingerprint": problem.fingerprint,
                "source": "report",
                "status": "resolved"
            })))
            .expect(1)
            .mount(&server)
            .await;

        worker.process_next_write().await;
        assert_eq!(driver.read_only_calls.lock().unwrap().as_slice(), [false, true]);
        let state = state.lock().unwrap();
        assert_eq!(state.write_circuit, WriteCircuit::Closed);
        assert!(state.active_write.is_none());
        assert!(!state.write_claim_pending);
        assert!(state.active_call.is_none());
        assert!(state.report_queue.is_empty());
        assert!(state.log_queue.is_empty());
        assert_eq!(state.write_rounds_used, 1);
        assert_eq!(state.remediation_tokens_used, 3);
        assert_eq!(state.analysis_tokens_used, 3);
        assert!(!state.recent[&problem.fingerprint].pending_verification);
        drop(state);
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn permanent_write_failure_opens_circuit_and_preserves_session() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/agent/diagnostic-attempts/51/progress"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::Value::Null))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/agent/diagnostic-attempts/51/finish"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::Value::Null))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ApiPutResponder)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-permanent-{}", std::process::id()));
        let marker = dir.join("mutation");
        let (mut worker, state, scratch) = sandbox_worker(
            &dir,
            &server.uri(),
            Arc::new(PermanentWriteDriver { marker: marker.clone() }),
        );
        let mut problem = QueuedProblem::new(
            ProblemSource::Report,
            "title".to_string(),
            "excerpt".to_string(),
            None,
            None,
            Utc::now(),
            -1,
        );
        problem.finding_id = Some(41);
        state
            .lock()
            .unwrap()
            .recent
            .insert(problem.fingerprint.clone(), problem.clone());
        let action = DiagnosticAction {
            id: 31,
            finding_id: Some(41),
            kind: "daemonOperation".to_string(),
            round: 0,
            payload: serde_json::json!({"objective": "repair", "risk": "low"}),
            writable_paths: vec![scratch.to_string_lossy().into_owned()],
            timeout_secs: Some(60),
            ..Default::default()
        };
        let attempt = DiagnosticAttempt {
            id: 51,
            action_id: 31,
            attempt: 1,
            status: "running".to_string(),
            ..Default::default()
        };
        let finding = DiagnosticFinding {
            id: Some(41),
            fingerprint: problem.fingerprint.clone(),
            source: "report".to_string(),
            title: "title".to_string(),
            source_excerpt: Some("excerpt".to_string()),
            occurrences: 1,
            ..Default::default()
        };
        worker
            .remediate(action, attempt, "lease-token".to_string(), finding)
            .await;
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "mutation");
        let mut state = state.lock().unwrap();
        assert_eq!(state.write_circuit, WriteCircuit::Open);
        assert_eq!(
            state.recent[&problem.fingerprint].session_id.as_deref(),
            Some("session-1")
        );
        assert_eq!(
            state.begin_write(
                ActiveWrite {
                    attempt_id: 99,
                    action_id: 99,
                    fingerprint: "next".to_string(),
                    source_task_id: None,
                    started_at: Utc::now(),
                },
                &worker.config.doctor,
                Utc::now(),
            ),
            BeginWrite::Blocked("write_circuit_open".to_string())
        );
        drop(state);
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn hanging_container_teardown_times_out_and_opens_circuit() {
        use wiremock::{Mock, MockServer, matchers::method};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::Value::Null))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ApiPutResponder)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-hanging-rm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let docker = dir.join("docker.sh");
        crate::testutil::write_executable_script(
            &docker,
            "#!/bin/sh\ncase \"$1\" in run) exit 0 ;; *) sleep 30 ;; esac\n",
        );
        let driver = CountDriver::default();
        let (mut worker, state, scratch) = sandbox_worker(&dir, &server.uri(), Arc::new(driver.clone()));
        {
            let config = Arc::get_mut(&mut worker.config).unwrap();
            config.execution.mode = crate::config::ExecutionMode::Container;
            config.execution.docker_binary = docker.to_string_lossy().into_owned();
            config.doctor.container_image = Some("doctor:test".to_string());
        }
        let mut problem = QueuedProblem::new(
            ProblemSource::Report,
            "title".to_string(),
            "excerpt".to_string(),
            None,
            None,
            Utc::now(),
            -1,
        );
        problem.finding_id = Some(41);
        state
            .lock()
            .unwrap()
            .recent
            .insert(problem.fingerprint.clone(), problem.clone());
        let action = DiagnosticAction {
            id: 31,
            finding_id: Some(41),
            kind: "daemonOperation".to_string(),
            round: 0,
            payload: serde_json::json!({"objective": "repair", "risk": "low"}),
            writable_paths: vec![scratch.to_string_lossy().into_owned()],
            timeout_secs: Some(1),
            ..Default::default()
        };
        let attempt = DiagnosticAttempt {
            id: 51,
            action_id: 31,
            attempt: 1,
            status: "running".to_string(),
            ..Default::default()
        };
        let finding = DiagnosticFinding {
            id: Some(41),
            fingerprint: problem.fingerprint,
            source: "report".to_string(),
            title: "title".to_string(),
            source_excerpt: Some("excerpt".to_string()),
            occurrences: 1,
            ..Default::default()
        };
        worker
            .remediate(action, attempt, "lease-token".to_string(), finding)
            .await;
        assert_eq!(driver.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(state.lock().unwrap().write_circuit, WriteCircuit::Open);
        assert!(state.lock().unwrap().unknown_containers.contains(&51));
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn hanging_container_start_times_out_before_model_call() {
        use wiremock::{Mock, MockServer, matchers::method};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::Value::Null))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ApiPutResponder)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-hanging-docker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let docker = dir.join("docker.sh");
        crate::testutil::write_executable_script(&docker, "#!/bin/sh\nsleep 30\n");
        let driver = CountDriver::default();
        let (mut worker, state, scratch) = sandbox_worker(&dir, &server.uri(), Arc::new(driver.clone()));
        {
            let config = Arc::get_mut(&mut worker.config).unwrap();
            config.execution.mode = crate::config::ExecutionMode::Container;
            config.execution.docker_binary = docker.to_string_lossy().into_owned();
            config.doctor.container_image = Some("doctor:test".to_string());
        }
        let mut problem = QueuedProblem::new(
            ProblemSource::Report,
            "title".to_string(),
            "excerpt".to_string(),
            None,
            None,
            Utc::now(),
            -1,
        );
        problem.finding_id = Some(41);
        state
            .lock()
            .unwrap()
            .recent
            .insert(problem.fingerprint.clone(), problem.clone());
        let action = DiagnosticAction {
            id: 31,
            finding_id: Some(41),
            kind: "daemonOperation".to_string(),
            round: 0,
            payload: serde_json::json!({"objective": "repair", "risk": "low"}),
            writable_paths: vec![scratch.to_string_lossy().into_owned()],
            timeout_secs: Some(1),
            ..Default::default()
        };
        let attempt = DiagnosticAttempt {
            id: 51,
            action_id: 31,
            attempt: 1,
            status: "running".to_string(),
            ..Default::default()
        };
        let finding = DiagnosticFinding {
            id: Some(41),
            fingerprint: problem.fingerprint,
            source: "report".to_string(),
            title: "title".to_string(),
            source_excerpt: Some("excerpt".to_string()),
            occurrences: 1,
            ..Default::default()
        };
        let started = std::time::Instant::now();
        worker
            .remediate(action, attempt, "lease-token".to_string(), finding)
            .await;
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(driver.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(state.lock().unwrap().write_circuit, WriteCircuit::Open);
        assert!(state.lock().unwrap().unknown_containers.contains(&51));
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn round_zero_opens_circuit_before_sandbox_when_lease_is_not_found() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/agent/diagnostic-attempts/51/progress"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ApiPutResponder)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-lease-{}", std::process::id()));
        let source = dir.join("source");
        let scratch = dir.join("scratch");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        let toml = format!(
            "api_url = \"{}\"\nworkspace_root = \"{}\"\n\n[execution]\nmode = \"bwrap\"\n\n[doctor]\nwrite_enabled = true\nsource_dir = \"{}\"\nallowed_write_roots = [\"{}\"]\nremediation_daily_token_budget = 100\ndaily_write_round_budget = 1\n\n[driver]\nkind = \"stub\"",
            server.uri(),
            dir.display(),
            source.display(),
            scratch.display()
        );
        let config = Arc::new(Config::from_toml_str(&toml, Some("token".to_string())).unwrap());
        let log_store = LogStore::new(&crate::config::LogsConfig {
            dir: Some(dir.join("logs")),
            retention_days: 7,
        })
        .unwrap();
        let state = Arc::new(Mutex::new(DoctorState::default()));
        let mut problem = QueuedProblem::new(
            ProblemSource::Report,
            "title".to_string(),
            "excerpt".to_string(),
            None,
            None,
            Utc::now(),
            -1,
        );
        problem.finding_id = Some(41);
        state
            .lock()
            .unwrap()
            .recent
            .insert(problem.fingerprint.clone(), problem.clone());
        let driver = CountDriver::default();
        let mut worker = Worker {
            config,
            client: RemoterClient::new(&server.uri(), "token", None),
            driver: Arc::new(driver.clone()),
            log_store,
            state: state.clone(),
            active_runs: Arc::new(Mutex::new(HashSet::new())),
            path: dir.join("doctor-state.json"),
            cancel: CancellationToken::new(),
            backend_pending_writes: Mutex::new(None),
        };
        let action = DiagnosticAction {
            id: 31,
            finding_id: Some(41),
            kind: "daemonOperation".to_string(),
            round: 0,
            payload: serde_json::json!({"objective": "repair", "risk": "low"}),
            writable_paths: vec![scratch.to_string_lossy().into_owned()],
            timeout_secs: Some(60),
            ..Default::default()
        };
        let attempt = DiagnosticAttempt {
            id: 51,
            action_id: 31,
            attempt: 1,
            status: "running".to_string(),
            ..Default::default()
        };
        let finding = DiagnosticFinding {
            id: Some(41),
            fingerprint: problem.fingerprint,
            source: "report".to_string(),
            title: "title".to_string(),
            source_excerpt: Some("excerpt".to_string()),
            occurrences: 1,
            ..Default::default()
        };
        worker
            .remediate(action, attempt, "lease-token".to_string(), finding)
            .await;
        assert_eq!(driver.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        let state = state.lock().unwrap();
        assert_eq!(state.write_circuit, WriteCircuit::Open);
        assert_eq!(state.write_rounds_used, 1);
        drop(state);
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn report_placeholder_backlog_outlives_analysis_queue_limit() {
        use wiremock::{Mock, MockServer, matchers::method};

        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "fingerprint": "placeholder"
            })))
            .expect(2)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-placeholder-backlog-{}", std::process::id()));
        let (mut worker, state, _) = sandbox_worker(&dir, &server.uri(), Arc::new(CountDriver::default()));
        Arc::get_mut(&mut worker.config)
            .unwrap()
            .doctor
            .max_pending_report_problems = 1;
        for (task_id, title) in [(1, "first"), (2, "second")] {
            let problem = QueuedProblem::new(
                ProblemSource::Report,
                title.to_string(),
                "reproducible failure".to_string(),
                Some(task_id),
                Some(100 + task_id),
                Utc::now(),
                -task_id,
            );
            state
                .lock()
                .unwrap()
                .enqueue(problem, &worker.config.doctor, Utc::now());
        }
        worker.flush_report_placeholders().await;
        {
            let state = state.lock().unwrap();
            assert_eq!(state.report_queue.len(), 1);
            assert_eq!(state.placeholder_queue.len(), 2);
            assert!(
                state
                    .placeholder_queue
                    .iter()
                    .all(|problem| problem.placeholder_created)
            );
            assert_eq!(state.placeholder_queue[1].source_task_id, Some(2));
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["severity"], "info");
            assert_eq!(body["outcome"], "analyzing");
        }
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn conflict_after_claim_finishes_without_mutation_or_lease_wait() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/agent/diagnostic-attempts/51/finish"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::Value::Null))
            .expect(1)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-conflict-claim-{}", std::process::id()));
        let driver = CountDriver::default();
        let (mut worker, state, scratch) = sandbox_worker(&dir, &server.uri(), Arc::new(driver.clone()));
        state.lock().unwrap().write_claim_pending = true;
        worker.active_runs.lock().unwrap().insert(999);
        let mut problem = QueuedProblem::new(
            ProblemSource::Report,
            "title".to_string(),
            "excerpt".to_string(),
            None,
            None,
            Utc::now(),
            -1,
        );
        problem.finding_id = Some(41);
        state
            .lock()
            .unwrap()
            .recent
            .insert(problem.fingerprint.clone(), problem.clone());
        let action = DiagnosticAction {
            id: 31,
            finding_id: Some(41),
            kind: "daemonOperation".to_string(),
            round: 0,
            payload: serde_json::json!({"objective": "repair", "risk": "low"}),
            writable_paths: vec![scratch.to_string_lossy().into_owned()],
            timeout_secs: Some(60),
            ..Default::default()
        };
        let attempt = DiagnosticAttempt {
            id: 51,
            action_id: 31,
            attempt: 1,
            status: "running".to_string(),
            ..Default::default()
        };
        let finding = DiagnosticFinding {
            id: Some(41),
            fingerprint: problem.fingerprint,
            source: "report".to_string(),
            title: "title".to_string(),
            source_excerpt: Some("excerpt".to_string()),
            occurrences: 1,
            ..Default::default()
        };
        worker
            .remediate(action, attempt, "lease-token".to_string(), finding)
            .await;
        assert_eq!(driver.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!state.lock().unwrap().write_claim_pending);
        let requests = server.received_requests().await.unwrap();
        let finish: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(finish["status"], "failed");
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn blocked_write_never_claims_an_action() {
        use wiremock::{Mock, MockServer, matchers::method};

        #[derive(Clone, Copy)]
        enum Case {
            Disabled,
            Budget,
            Circuit,
            ConflictingRun,
        }
        for (name, case) in [
            ("disabled", Case::Disabled),
            ("budget", Case::Budget),
            ("circuit", Case::Circuit),
            ("conflict", Case::ConflictingRun),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("PUT"))
                .respond_with(ApiPutResponder)
                .mount(&server)
                .await;
            let dir = std::env::temp_dir().join(format!("remoter-doctor-preflight-{name}-{}", std::process::id()));
            let write_enabled = !matches!(case, Case::Disabled);
            let (mut worker, state, active_runs) = blocked_worker(&dir, &server.uri(), write_enabled);
            match case {
                Case::Disabled => {}
                Case::Budget => state.lock().unwrap().remediation_tokens_used = 100,
                Case::Circuit => state.lock().unwrap().write_circuit = WriteCircuit::Open,
                Case::ConflictingRun => {
                    active_runs.lock().unwrap().insert(280);
                }
            }
            worker.process_next_write().await;
            let requests = server.received_requests().await.unwrap();
            assert!(
                requests
                    .iter()
                    .any(|request| request.url.path() == "/api/v1/agent/doctor-status"),
                "{name}: blockedReason was not published"
            );
            assert!(
                requests
                    .iter()
                    .all(|request| request.url.path() != "/api/v1/agent/diagnostic-actions/claim-next"),
                "{name}: claim-next was called while blocked"
            );
            drop(worker);
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[tokio::test]
    async fn active_question_guard_blocks_doctor_write_claiming() {
        use wiremock::{Mock, MockServer, matchers::method};

        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ApiPutResponder)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-question-conflict-{}", std::process::id()));
        let (mut worker, state, active_runs) = blocked_worker(&dir, &server.uri(), true);
        let doctor = crate::doctor::DoctorHandle::for_test(DoctorState::default(), active_runs);
        let _question_guard = doctor.acquire_run(7, CancellationToken::new()).await.unwrap();

        worker.process_next_write().await;

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .any(|request| request.url.path() == "/api/v1/agent/doctor-status"),
            "active Q&A must publish conflicting_run"
        );
        assert!(
            requests
                .iter()
                .all(|request| request.url.path() != "/api/v1/agent/diagnostic-actions/claim-next"),
            "Doctor claimed a write during active Q&A"
        );
        assert!(!state.lock().unwrap().write_claim_pending);
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn transcript_returns_the_actual_tail_and_truncation_flag() {
        let dir = std::env::temp_dir().join(format!("remoter-doctor-transcript-{}", std::process::id()));
        let store = LogStore::new(&crate::config::LogsConfig {
            dir: Some(dir.clone()),
            retention_days: 7,
        })
        .unwrap();
        let logger = store.open_run(0, -1).unwrap();
        for index in 0..1005 {
            logger.log(crate::logstore::NewLogEntry::message(format!("message {index}")));
        }
        let (entries, truncated) = read_transcript(&store, -1);
        assert!(truncated);
        assert_eq!(entries.len(), 1000);
        assert_eq!(entries.first().unwrap()["text"], "message 5");
        assert_eq!(entries.last().unwrap()["text"], "message 1004");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn transcript_redacts_sensitive_structured_text() {
        let dir = std::env::temp_dir().join(format!("remoter-doctor-transcript-secret-{}", std::process::id()));
        let store = LogStore::new(&crate::config::LogsConfig {
            dir: Some(dir.clone()),
            retention_days: 7,
        })
        .unwrap();
        let logger = store.open_run(0, -1).unwrap();
        logger.log(crate::logstore::NewLogEntry::message(
            r#"{"password":"hunter2","authorization":"Basic zulu"}"#,
        ));
        let (entries, _) = read_transcript(&store, -1);
        let text = entries[0]["text"].as_str().unwrap();
        assert!(!text.contains("hunter2"));
        assert!(!text.contains("zulu"));
        assert!(text.contains("[redacted]"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn transient_verification_put_failure_keeps_verification_stage() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_json, method, path},
        };

        for source in [ProblemSource::Report, ProblemSource::DaemonLog] {
            let server = MockServer::start().await;
            let dir = std::env::temp_dir().join(format!(
                "remoter-doctor-verification-retry-{}-{}",
                source.as_str(),
                std::process::id()
            ));
            let driver = ScriptedDriver::new([
                "{\"outcome\":\"resolved\",\"verificationEvidence\":\"cargo test passed\"}".to_string(),
            ]);
            let (worker, state, _) = sandbox_worker(&dir, &server.uri(), Arc::new(driver.clone()));
            let mut problem = QueuedProblem::new(
                source,
                "title".to_string(),
                "excerpt".to_string(),
                None,
                None,
                Utc::now(),
                -1,
            );
            problem.finding_id = Some(41);
            problem.placeholder_created = true;
            problem.pending_verification = true;
            let response = AnalysisResponse {
                outcome: AnalysisOutcome::Resolved,
                title: None,
                body: None,
                resolution: None,
                severity: None,
                actions: Vec::new(),
                verification_evidence: Some(serde_json::json!("cargo test passed")),
            };
            let finding_path = format!("/api/v1/agent/diagnostic-findings/{}", problem.fingerprint);
            let body = model::finding_body(&problem, "resolved", Some(&response));
            Mock::given(method("PUT"))
                .and(path(&finding_path))
                .and(body_json(body.clone()))
                .respond_with(ResponseTemplate::new(500))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("PUT"))
                .and(path(&finding_path))
                .and(body_json(body))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": 41,
                    "fingerprint": problem.fingerprint,
                    "source": source.as_api_str(),
                    "status": "resolved"
                })))
                .expect(1)
                .mount(&server)
                .await;
            worker.finish_analysis(problem.clone(), response.clone()).await;
            let pending_verification = if source == ProblemSource::Report {
                state.lock().unwrap().report_queue[0].pending_verification
            } else {
                state.lock().unwrap().log_queue[0].pending_verification
            };
            assert!(pending_verification);
            worker.process_next_problem().await;
            let prompts = driver.prompts.lock().unwrap();
            assert_eq!(prompts.len(), 1);
            assert!(
                prompts[0].contains("single approved remediation round has finished"),
                "{source:?}"
            );
            assert!(!state.lock().unwrap().recent[&problem.fingerprint].pending_verification);
            drop(prompts);
            drop(worker);
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[tokio::test]
    async fn blocked_system_finding_is_retried_after_transient_failure() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        let server = MockServer::start().await;
        let (fingerprint, _) = model::system_finding("budget_exhausted", Utc::now().date_naive());
        let finding_path = format!("/api/v1/agent/diagnostic-findings/{fingerprint}");
        Mock::given(method("PUT"))
            .and(path(&finding_path))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(&finding_path))
            .respond_with(ApiPutResponder)
            .expect(1)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-blocked-retry-{}", std::process::id()));
        let (worker, state, _) = blocked_worker(&dir, &server.uri(), false);
        worker.blocked_finding("budget_exhausted").await;
        worker.blocked_finding("budget_exhausted").await;
        let put_requests = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.method == "PUT")
            .count();
        assert_eq!(put_requests, 2);
        assert!(
            state
                .lock()
                .unwrap()
                .daily_system_findings
                .contains_key("budget_exhausted")
        );
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn restored_log_not_important_is_dismissed_on_backend_once() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_json, method, path},
        };

        let server = MockServer::start().await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-dismiss-{}", std::process::id()));
        let (worker, state, _) = blocked_worker(&dir, &server.uri(), false);
        let mut problem = QueuedProblem::new(
            ProblemSource::DaemonLog,
            "retry".to_string(),
            "expected failure".to_string(),
            None,
            None,
            Utc::now(),
            -1,
        );
        problem.finding_id = Some(41);
        problem.placeholder_created = true;
        let response = AnalysisResponse {
            outcome: AnalysisOutcome::NotImportant,
            title: None,
            body: None,
            resolution: Some("Expected retry".to_string()),
            severity: None,
            actions: Vec::new(),
            verification_evidence: None,
        };
        let body = model::finding_body(&problem, "notImportant", Some(&response));
        let finding_path = format!("/api/v1/agent/diagnostic-findings/{}", problem.fingerprint);
        Mock::given(method("PUT"))
            .and(path(&finding_path))
            .and(body_json(body))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 41,
                "fingerprint": problem.fingerprint,
                "source": "daemonLog",
                "status": "dismissed"
            })))
            .expect(1)
            .mount(&server)
            .await;
        worker.finish_analysis(problem.clone(), response.clone()).await;
        problem.finding_id = None;
        problem.placeholder_created = false;
        worker.finish_analysis(problem, response).await;
        let put_requests = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.method == "PUT")
            .count();
        assert_eq!(put_requests, 1);
        assert!(state.lock().unwrap().active_call.is_none());
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn claim_recovery_uses_the_persisted_fingerprint() {
        let dir = std::env::temp_dir().join(format!("remoter-doctor-fingerprint-{}", std::process::id()));
        let (worker, state, _) = blocked_worker(&dir, "http://localhost", false);
        let mut problem = QueuedProblem::new(
            ProblemSource::Report,
            "title".to_string(),
            "excerpt".to_string(),
            Some(1),
            Some(2),
            Utc::now(),
            -1,
        );
        problem.fingerprint = "real-fingerprint".to_string();
        problem.finding_id = Some(41);
        state
            .lock()
            .unwrap()
            .recent
            .insert(problem.fingerprint.clone(), problem);
        assert_eq!(worker.finding_fingerprint(41).as_deref(), Some("real-fingerprint"));
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn failed_finish_keeps_claim_marker_and_opens_write_circuit() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/agent/diagnostic-attempts/51/finish"))
            .respond_with(ResponseTemplate::new(409))
            .expect(1)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-failed-finish-{}", std::process::id()));
        let (worker, state, _) = blocked_worker(&dir, &server.uri(), true);
        state.lock().unwrap().write_claim_pending = true;
        worker
            .finish_claimed(51, "lease-token", "failed", "conflicting_run".to_string())
            .await;
        let state = state.lock().unwrap();
        assert!(state.write_claim_pending);
        assert_eq!(state.write_circuit, WriteCircuit::Open);
        drop(state);
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn unpersisted_claim_marker_prevents_backend_claim() {
        use wiremock::{Mock, MockServer, matchers::method};

        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ApiPutResponder)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-claim-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (mut worker, state, _) = blocked_worker(&dir, &server.uri(), true);
        worker.path = dir.join("state-is-a-directory");
        std::fs::create_dir(&worker.path).unwrap();
        worker.process_next_write().await;
        assert!(state.lock().unwrap().write_claim_pending);
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|request| request.url.path() != "/api/v1/agent/diagnostic-actions/claim-next")
        );
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn completed_write_persists_verification_for_restart() {
        let dir = std::env::temp_dir().join(format!("remoter-doctor-verification-restart-{}", std::process::id()));
        let (worker, state, _) = blocked_worker(&dir, "http://localhost", true);
        let mut problem = QueuedProblem::new(
            ProblemSource::Report,
            "title".to_string(),
            "excerpt".to_string(),
            Some(280),
            Some(1700),
            Utc::now(),
            -1,
        );
        problem.pending_verification = true;
        problem.placeholder_created = true;
        worker.complete_write(problem.clone()).unwrap();
        drop(state);
        drop(worker);
        let restored = DoctorState::load(&dir.join("doctor-state.json"), Utc::now()).unwrap();
        assert!(restored.active_call.is_none());
        assert_eq!(restored.report_queue.len(), 1);
        assert!(restored.report_queue[0].pending_verification);
        assert_eq!(restored.report_queue[0].source_task_id, Some(280));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn heartbeat_preserves_backend_pending_write_count_during_circuit_open() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/agent/doctor-controls"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "analysisResetGeneration": 0,
                "writeResetGeneration": 0,
                "pendingWrites": 3
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ApiPutResponder)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-pending-writes-{}", std::process::id()));
        let (worker, state, _) = blocked_worker(&dir, &server.uri(), true);
        state.lock().unwrap().write_circuit = WriteCircuit::Open;
        worker.apply_controls().await;
        worker.heartbeat().await;
        let requests = server.received_requests().await.unwrap();
        let status = requests
            .iter()
            .find(|request| request.url.path() == "/api/v1/agent/doctor-status")
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&status.body).unwrap();
        assert_eq!(body["pendingWrites"], 3);
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn known_write_failures_open_circuit_only_after_two_abnormal_rounds() {
        use wiremock::{Mock, MockServer, matchers::method};

        async fn fail_round(worker: &mut Worker, scratch: &Path, round: u32) {
            let action = DiagnosticAction {
                id: 31,
                finding_id: Some(41),
                kind: "daemonOperation".to_string(),
                round,
                payload: serde_json::json!({"objective": "repair", "risk": "low"}),
                writable_paths: vec![scratch.to_string_lossy().into_owned()],
                timeout_secs: Some(60),
                ..Default::default()
            };
            let attempt = DiagnosticAttempt {
                id: 51 + round as i32,
                action_id: 31,
                attempt: 1,
                status: "running".to_string(),
                ..Default::default()
            };
            let finding = DiagnosticFinding {
                id: Some(41),
                fingerprint: "known-abnormal".to_string(),
                source: "report".to_string(),
                title: "title".to_string(),
                source_excerpt: Some("excerpt".to_string()),
                occurrences: 1,
                ..Default::default()
            };
            worker
                .remediate(action, attempt, "lease-token".to_string(), finding)
                .await;
        }

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::Value::Null))
            .expect(4)
            .mount(&server)
            .await;
        let dir = std::env::temp_dir().join(format!("remoter-doctor-two-abnormal-{}", std::process::id()));
        let (mut worker, state, scratch) = sandbox_worker(&dir, &server.uri(), Arc::new(KnownFailureDriver));
        Arc::get_mut(&mut worker.config)
            .unwrap()
            .doctor
            .daily_write_round_budget = Some(2);
        fail_round(&mut worker, &scratch, 0).await;
        {
            let state = state.lock().unwrap();
            assert_eq!(state.consecutive_abnormal_writes, 1);
            assert_eq!(state.write_circuit, WriteCircuit::Closed);
            assert!(!state.write_claim_pending);
        }
        fail_round(&mut worker, &scratch, 1).await;
        {
            let state = state.lock().unwrap();
            assert_eq!(state.consecutive_abnormal_writes, 2);
            assert_eq!(state.write_circuit, WriteCircuit::Open);
            assert!(!state.write_claim_pending);
        }
        drop(worker);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn initial_remediation_round_is_allowed() {
        assert!(remediation_round_within_limit(0, 5));
        assert!(remediation_round_within_limit(5, 5));
        assert!(!remediation_round_within_limit(6, 5));
    }

    #[test]
    fn transient_process_loss_is_distinct_from_command_failures() {
        assert_eq!(
            failure_class(&DriverError::Transient("agent process exited".to_string())),
            FailureClass::ProcessLost
        );
        assert_eq!(
            failure_class(&DriverError::Stalled("timeout".to_string())),
            FailureClass::Timeout
        );
    }
}
