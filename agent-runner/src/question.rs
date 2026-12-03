//! User Q&A runs (`question`): fork the source ACP conversation when the agent
//! supports `session/fork`, or use a fresh, self-contained read-only session.
//! Question runs never move the ticket, write workflow comments/outcomes, push,
//! or create PRs. The only backend writes are the atomic question start and the
//! question-run completion.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::{
    client::{
        AgentQuestionDto, AgentRunDto, FinishRunBody, ProjectRepoConfig, RemoterClient, StartedQuestion, TaskDetail,
        TaskSummary,
    },
    config::Config,
    driver::{AgentDriver, DriverError, RunFailure, RunOutcome, RunSpec},
    logstore::LogStore,
    ports::PortBlock,
    run::{self, RunLogGuard},
    session_log::SessionLogger,
    workspace,
};

pub const QUESTION_RUN_KIND: &str = "question";

const MAX_ARTIFACT_BYTES: usize = 16 * 1024;
const MAX_DIFF_BYTES: usize = 64 * 1024;
const MAX_SOURCE_LOG_BYTES: usize = 96 * 1024;
const MAX_HISTORY_BYTES: usize = 32 * 1024;
const QUESTION_OWNERSHIP_DIR: &str = "question-ownership";
const START_PENDING: &str = "start-pending";

fn ownership_path(config: &Config, question_id: i32) -> PathBuf {
    config
        .workspace_root
        .join(QUESTION_OWNERSHIP_DIR)
        .join(format!("{question_id}.run"))
}

fn write_ownership(config: &Config, question_id: i32, run_id: Option<i32>) -> std::io::Result<()> {
    let path = ownership_path(config, question_id);
    let parent = path.parent().expect("ownership path has a parent");
    std::fs::create_dir_all(parent)?;
    let temporary = path.with_extension("tmp");
    let contents = run_id.map_or_else(|| START_PENDING.to_string(), |id| id.to_string());
    std::fs::write(&temporary, contents)?;
    std::fs::rename(temporary, path)
}

fn record_question_start(config: &Config, question_id: i32) -> std::io::Result<()> {
    write_ownership(config, question_id, None)
}

pub(crate) fn record_question_run(config: &Config, question_id: i32, run_id: i32) -> std::io::Result<()> {
    write_ownership(config, question_id, Some(run_id))
}

fn forget_question_run(config: &Config, question_id: i32) {
    let path = ownership_path(config, question_id);
    if let Err(e) = std::fs::remove_file(&path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(question_id, path = %path.display(), error = %e, "question: could not remove ownership record");
    }
}

fn owns_question_run(config: &Config, question_id: i32, run_id: i32) -> bool {
    let path = ownership_path(config, question_id);
    match std::fs::read_to_string(&path) {
        Ok(contents) => contents.trim().parse::<i32>().ok() == Some(run_id),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            tracing::warn!(question_id, path = %path.display(), error = %e, "question: could not read ownership record");
            false
        }
    }
}

#[derive(Debug, Clone)]
pub struct QuestionTrigger {
    pub question: AgentQuestionDto,
    pub task: TaskSummary,
}

#[derive(Debug, Default)]
pub struct QuestionPoll {
    pub pending: Vec<QuestionTrigger>,
    pub cancellations: Vec<AgentQuestionDto>,
    pub running: Vec<AgentQuestionDto>,
}

#[derive(Default)]
pub struct Questioner {
    unsupported_backend: bool,
}

impl Questioner {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn poll(&mut self, client: &RemoterClient) -> QuestionPoll {
        if self.unsupported_backend {
            return QuestionPoll::default();
        }
        let pending = match client.agent_question_queue("pending").await {
            Ok(q) => q,
            Err(e) if unsupported_endpoint(&e) => {
                self.unsupported_backend = true;
                tracing::info!("agent questions are not supported by this backend; question polling disabled");
                return QuestionPoll::default();
            }
            Err(e) => {
                tracing::warn!(error = %e, "question: could not list pending queue");
                Vec::new()
            }
        };
        let cancellations = match client.agent_question_queue("cancel_requested").await {
            Ok(q) => q,
            Err(e) if unsupported_endpoint(&e) => {
                self.unsupported_backend = true;
                tracing::info!("agent questions are not supported by this backend; question polling disabled");
                return QuestionPoll::default();
            }
            Err(e) => {
                tracing::warn!(error = %e, "question: could not list cancellation queue");
                Vec::new()
            }
        };

        let tasks = match client.my_tasks(None).await {
            Ok(t) => t.into_iter().map(|t| (t.id, t)).collect::<HashMap<i32, TaskSummary>>(),
            Err(e) => {
                tracing::warn!(error = %e, "question: could not list assigned tasks");
                return QuestionPoll {
                    pending: Vec::new(),
                    cancellations,
                    running: Vec::new(),
                };
            }
        };
        let mut running = Vec::new();
        let mut task_ids: Vec<i32> = tasks
            .values()
            .filter(|task| matches!(task.task_status.as_str(), "plan_review" | "review"))
            .map(|task| task.id)
            .collect();
        task_ids.sort_unstable();
        for task_id in task_ids {
            let history = match client.task_agent_questions(task_id).await {
                Ok(history) => history,
                Err(e) => {
                    tracing::warn!(task_id, error = %e, "question: could not read task history for reconciliation");
                    continue;
                }
            };
            let candidates: Vec<AgentQuestionDto> = history
                .into_iter()
                .filter(|question| question.status == "running" && question.run_id.is_some())
                .collect();
            if candidates.is_empty() {
                continue;
            }
            let runs = match client.list_runs(task_id).await {
                Ok(runs) => runs,
                Err(e) => {
                    tracing::warn!(task_id, error = %e, "question: could not list runs for reconciliation");
                    continue;
                }
            };
            running.extend(candidates.into_iter().filter(|question| {
                runs.iter().any(|run| {
                    Some(run.id) == question.run_id && run.kind == QUESTION_RUN_KIND && run.status == "running"
                })
            }));
        }

        let mut pending = pending;
        pending.sort_by_key(|q| q.id);
        let pending = pending
            .into_iter()
            .filter_map(|question| {
                let task = tasks.get(&question.task_id)?.clone();
                matches!(task.task_status.as_str(), "plan_review" | "review")
                    .then_some(QuestionTrigger { question, task })
            })
            .collect();
        QuestionPoll {
            pending,
            cancellations,
            running,
        }
    }
}

pub async fn reconcile_orphan(client: &RemoterClient, config: &Config, question: &AgentQuestionDto) {
    let Some(run_id) = question.run_id else {
        return;
    };
    if !owns_question_run(config, question.id, run_id) {
        tracing::debug!(
            question_id = question.id,
            run_id,
            "question: skipping run owned by another daemon"
        );
        return;
    }
    let body = if question.status == "cancel_requested" {
        FinishRunBody::failed("cancelled by user".to_string())
    } else {
        FinishRunBody::failed("question run has no active daemon task".to_string())
    };
    match client.finish_run(run_id, &body).await {
        Ok(_) => forget_question_run(config, question.id),
        Err(e) => {
            tracing::warn!(
                question_id = question.id,
                run_id,
                error = %e,
                "question: orphan reconciliation failed; a later poll will retry"
            );
        }
    }
}

pub async fn reconcile_run(client: &RemoterClient, config: &Config, task_id: i32, run_id: i32) {
    let question = match client.task_agent_questions(task_id).await {
        Ok(questions) => questions.into_iter().find(|q| q.run_id == Some(run_id)),
        Err(e) => {
            tracing::warn!(task_id, run_id, error = %e, "question: could not resolve run ownership");
            None
        }
    };
    if let Some(question) = question {
        reconcile_orphan(client, config, &question).await;
    }
}

fn unsupported_endpoint(e: &crate::client::ClientError) -> bool {
    matches!(
        e.status,
        Some(
            reqwest::StatusCode::NOT_FOUND
                | reqwest::StatusCode::METHOD_NOT_ALLOWED
                | reqwest::StatusCode::NOT_IMPLEMENTED
        )
    )
}

pub struct QuestionContext {
    pub client: RemoterClient,
    pub config: Arc<Config>,
    pub driver: Arc<dyn AgentDriver>,
    pub trigger: QuestionTrigger,
    pub project: ProjectRepoConfig,
    pub port_block: Option<PortBlock>,
    pub image_locks: crate::image::ImageLocks,
    pub cancel: CancellationToken,
    pub log_store: LogStore,
}

pub async fn execute(qc: QuestionContext) {
    let task_id = qc.trigger.task.id;
    let question_id = qc.trigger.question.id;
    if let Err(e) = record_question_start(&qc.config, question_id) {
        tracing::warn!(task_id, question_id, error = %e, "question: could not persist run ownership; start deferred");
        return;
    }
    let ownership_config = qc.config.clone();
    let mut confirmed_run_id = None;
    let started = match qc
        .client
        .start_agent_question(&qc.trigger.question, |run_id| {
            confirmed_run_id = Some(run_id);
            if let Err(e) = record_question_run(&ownership_config, question_id, run_id) {
                tracing::warn!(task_id, question_id, run_id, error = %e,
                    "question: could not persist started run ID; recovery disabled for this attempt");
            }
        })
        .await
    {
        Ok(started) => started,
        Err(e) if e.is_conflict() => {
            forget_question_run(&qc.config, question_id);
            tracing::info!(task_id, question_id, "question already started; skipping duplicate");
            return;
        }
        Err(e) => {
            tracing::warn!(task_id, question_id, error = %e, "question: could not start run");
            if confirmed_run_id.is_none() && e.status.is_some_and(|status| status.is_client_error()) {
                forget_question_run(&qc.config, question_id);
                return;
            }
            if let Some(started) = recover_committed_start(&qc, question_id).await {
                finish_failure(&qc, &started, format!("question start resolution failed: {e}"), None).await;
            }
            return;
        }
    };
    let run_id = started.run.id;
    tracing::info!(task_id, question_id, run_id, "question run started");
    let (logger, _log_guard) = match qc.log_store.open_run(task_id, run_id) {
        Ok(run_logger) => {
            let guard = RunLogGuard::new(qc.log_store.clone(), task_id, run_id);
            (SessionLogger::new(run_logger), Some(guard))
        }
        Err(e) => {
            tracing::warn!(task_id, run_id, error = %e, "question: could not open ACP log; logging disabled");
            (SessionLogger::noop(), None)
        }
    };

    let source_cwd = question_cwd(&qc);
    let isolated = match QuestionWorktree::create(
        &source_cwd,
        &qc.config.workspace_root,
        qc.project.project_id,
        started.run.id,
    )
    .await
    {
        Ok(worktree) => worktree,
        Err(e) => {
            finish_failure(&qc, &started, format!("question worktree isolation: {e}"), None).await;
            return;
        }
    };
    let cwd = isolated.path.clone();
    let before = match WorktreeSnapshot::capture_isolated(&cwd).await {
        Ok(snapshot) => snapshot,
        Err(e) => {
            finish_failure(&qc, &started, format!("worktree snapshot before question: {e}"), None).await;
            return;
        }
    };
    let prepared = match prepare_prompts(&qc, &started).await {
        Ok(prepared) => prepared,
        Err(e) => {
            finish_failure(&qc, &started, format!("question context: {e}"), None).await;
            return;
        }
    };

    let result = run_attempt(&qc, &started, &prepared, &cwd, &logger).await;
    let after = WorktreeSnapshot::capture_isolated(&cwd).await;
    let changed = match &after {
        Ok(after) => before.changed_since(after),
        Err(_) => true,
    };
    if changed && let Err(rollback) = before.restore(&cwd).await {
        let original = if qc.cancel.is_cancelled() {
            "question cancelled".to_string()
        } else {
            match &result {
                Ok(_) => "question completed".to_string(),
                Err(failure) => failure.to_string(),
            }
        };
        let failure = RunFailure::new(
            DriverError::Permanent(format!(
                "question worktree rollback failed: {rollback}; original question result: {original}"
            )),
            result.as_ref().ok().and_then(|o| o.session_id.clone()),
        );
        finish_failure(&qc, &started, failure.to_string(), Some(&failure)).await;
        return;
    }
    if qc.cancel.is_cancelled() {
        finish_cancelled(&qc, &started, result.err()).await;
        return;
    }
    if changed {
        let detail = match after {
            Ok(_) => "HEAD, branch refs, or worktree changed; changes were rolled back".to_string(),
            Err(e) => {
                format!("worktree snapshot after question failed: {e}; state was restored from the initial snapshot")
            }
        };
        let message = match &result {
            Ok(_) => format!("question run modified the worktree unexpectedly: {detail}"),
            Err(original) => format!("{original}; question run also modified the worktree unexpectedly: {detail}"),
        };
        let failure = RunFailure::new(
            DriverError::Permanent(message),
            result.as_ref().ok().and_then(|o| o.session_id.clone()),
        );
        finish_failure(&qc, &started, failure.to_string(), Some(&failure)).await;
        return;
    }

    match result {
        Ok(outcome) => {
            let mut body = FinishRunBody::succeeded();
            body.session_id = outcome.session_id;
            body.summary = Some(outcome.text);
            body.input_tokens = outcome.input_tokens;
            body.output_tokens = outcome.output_tokens;
            body.model = outcome.model;
            body.thinking = outcome.thinking;
            match finish_run_with_retry(&qc, run_id, &body).await {
                Ok(()) => tracing::info!(task_id, question_id, run_id, "question run succeeded"),
                Err(e) => {
                    tracing::warn!(task_id, question_id, run_id, error = %e, "question: could not record answer")
                }
            }
        }
        Err(failure) => finish_failure(&qc, &started, failure.to_string(), Some(&failure)).await,
    }
}

async fn recover_committed_start(qc: &QuestionContext, question_id: i32) -> Option<StartedQuestion> {
    let task_id = qc.trigger.task.id;
    let question = qc
        .client
        .task_agent_questions(task_id)
        .await
        .ok()?
        .into_iter()
        .find(|q| {
            q.id == question_id && q.run_id.is_some() && matches!(q.status.as_str(), "running" | "cancel_requested")
        })?;
    if !owns_question_run(&qc.config, question_id, question.run_id?) {
        return None;
    }
    let runs = qc.client.list_runs(task_id).await.ok()?;
    let run = runs
        .iter()
        .find(|r| Some(r.id) == question.run_id && r.kind == QUESTION_RUN_KIND && r.status == "running")
        .cloned()?;
    let source_run = question
        .source_run_id
        .and_then(|source_id| runs.iter().find(|r| r.id == source_id).cloned());
    tracing::info!(
        task_id,
        question_id,
        run_id = run.id,
        "recovered committed question run after start resolution failure"
    );
    Some(StartedQuestion {
        question,
        run,
        source_run,
    })
}

fn question_cwd(qc: &QuestionContext) -> PathBuf {
    let root = &qc.config.workspace_root;
    let worktree = workspace::worktree_dir(root, qc.project.project_id, qc.trigger.task.id);
    if worktree.exists() {
        worktree
    } else {
        workspace::repo_dir(root, qc.project.project_id)
    }
}

struct PreparedPrompt {
    prompt: String,
    fallback_prompt: String,
    fork_session: Option<String>,
}

async fn prepare_prompts(qc: &QuestionContext, started: &StartedQuestion) -> Result<PreparedPrompt, String> {
    let detail = qc
        .client
        .task_detail(qc.trigger.task.id)
        .await
        .map_err(|e| e.to_string())?;
    let history = qc
        .client
        .task_agent_questions(qc.trigger.task.id)
        .await
        .map_err(|e| e.to_string())?;
    let runs = qc
        .client
        .list_runs(qc.trigger.task.id)
        .await
        .map_err(|e| e.to_string())?;
    let source =
        followup_source(&history, &runs, started.question.source_run_id).or_else(|| started.source_run.clone());
    let artifacts = current_artifacts(qc, &detail, &runs).await;
    let prompt = render_answer_prompt(&qc.trigger.question, &artifacts);
    let fallback_prompt = render_fallback_prompt(qc, &detail, &history, source.as_ref(), &artifacts);
    Ok(PreparedPrompt {
        prompt,
        fallback_prompt,
        fork_session: source.and_then(|r| r.session_id),
    })
}

/// Follow-ups fork the latest successful Q&A fork for the same source, not the original source.
/// The first question for each source uses the backend-selected plan/implement run.
fn followup_source(
    history: &[AgentQuestionDto],
    runs: &[AgentRunDto],
    source_run_id: Option<i32>,
) -> Option<AgentRunDto> {
    let source_run_id = source_run_id?;
    let mut succeeded: Vec<&AgentQuestionDto> = history
        .iter()
        .filter(|q| q.status == "succeeded" && q.source_run_id == Some(source_run_id))
        .collect();
    succeeded.sort_by_key(|q| q.id);
    succeeded.into_iter().rev().find_map(|question| {
        let run_id = question.run_id?;
        runs.iter()
            .find(|r| r.id == run_id && r.kind == QUESTION_RUN_KIND && r.session_id.is_some())
            .cloned()
    })
}

struct ArtifactContext {
    plan: Option<String>,
    report: Option<String>,
    diff: String,
}

async fn current_artifacts(qc: &QuestionContext, detail: &TaskDetail, runs: &[AgentRunDto]) -> ArtifactContext {
    let plan = runs
        .iter()
        .find(|r| r.kind == "plan" && r.status == "succeeded")
        .and_then(|r| r.plan.clone())
        .map(|p| run::truncate_with_marker(&p, MAX_ARTIFACT_BYTES));
    let report = detail
        .report
        .as_deref()
        .map(|r| run::truncate_with_marker(r, MAX_ARTIFACT_BYTES));
    let cwd = question_cwd(qc);
    let configured_base = match qc.project.base_branch.clone() {
        Some(base) => Some(base),
        None => match workspace::remote_default_branch(&cwd).await {
            Ok(base) => Some(base),
            Err(e) => {
                tracing::warn!(error = %e, "question: could not resolve the remote default branch");
                None
            }
        },
    };
    let base = match configured_base.as_deref() {
        Some(base) if workspace::local_branch_exists(&cwd, base).await => Some(base.to_string()),
        Some(base) if workspace::remote_tracking_branch_exists(&cwd, base).await => Some(format!("origin/{base}")),
        Some(_) | None => None,
    };
    let diff = match base {
        Some(base) => workspace::diff(&cwd, &format!("{base}...HEAD"))
            .await
            .unwrap_or_else(|e| format!("_Could not compute diff against {base}: {e}_")),
        None => workspace::diff(&cwd, "HEAD")
            .await
            .unwrap_or_else(|e| format!("_Could not compute worktree diff: {e}_")),
    };
    ArtifactContext {
        plan,
        report,
        diff: run::truncate_with_marker(&diff, MAX_DIFF_BYTES),
    }
}

fn render_answer_prompt(question: &AgentQuestionDto, artifacts: &ArtifactContext) -> String {
    let mut prompt = format!("## Current user question\n{}\n\n", question.body);
    push_current_artifacts(&mut prompt, artifacts);
    prompt.push_str(ANSWER_ONLY_INSTRUCTIONS);
    prompt
}

fn render_fallback_prompt(
    qc: &QuestionContext,
    detail: &TaskDetail,
    history: &[AgentQuestionDto],
    source: Option<&AgentRunDto>,
    artifacts: &ArtifactContext,
) -> String {
    let mut prompt = format!(
        "## Ticket\nTicket #{}\n\n{}\n\n{}\n\n",
        detail.id,
        detail.title,
        run::truncate_with_marker(&detail.description, MAX_ARTIFACT_BYTES)
    );
    prompt.push_str("## Source run\n");
    match source {
        Some(run) => prompt.push_str(&format!("Run #{} ({})\n\n", run.id, run.kind)),
        None => prompt.push_str("_No source session/run is available._\n\n"),
    }
    prompt.push_str("### Original prompt and conversation log\n\n");
    if let Some(run) = source {
        match qc.log_store.read(detail.id, run.id, None, None, Some(1000)) {
            Ok((entries, _)) => {
                let mut used = 0usize;
                for entry in entries {
                    let text = entry.text.unwrap_or_else(|| {
                        entry
                            .tool_title
                            .map(|title| format!("{}: {title}", entry.kind.as_str()))
                            .unwrap_or_else(|| entry.kind.as_str().to_string())
                    });
                    let line = format!("\n[{}]\n{}\n", entry.kind.as_str(), text);
                    if used + line.len() > MAX_SOURCE_LOG_BYTES {
                        prompt.push_str("\n_[source log truncated at byte budget]_\n");
                        break;
                    }
                    used += line.len();
                    prompt.push_str(&line);
                }
            }
            Err(e) => prompt.push_str(&format!("_Source log unavailable: {e}_\n")),
        }
    }
    prompt.push_str("\n## Previous Q&A\n");
    let mut used = 0usize;
    for question in history.iter().filter(|q| q.id != qc.trigger.question.id) {
        let item = format!(
            "\n### Question #{}\n{}\n\nStatus: {}\nAnswer: {}\nError: {}\n",
            question.id,
            question.body,
            question.status,
            question.answer.as_deref().unwrap_or(""),
            question.error.as_deref().unwrap_or("")
        );
        if used + item.len() > MAX_HISTORY_BYTES {
            prompt.push_str("\n_[Q&A history truncated at byte budget]_\n");
            break;
        }
        used += item.len();
        prompt.push_str(&item);
    }
    prompt.push_str("\n## Current user question\n");
    prompt.push_str(&qc.trigger.question.body);
    prompt.push_str("\n\n");
    push_current_artifacts(&mut prompt, artifacts);
    prompt.push_str(ANSWER_ONLY_INSTRUCTIONS);
    prompt
}

fn push_current_artifacts(prompt: &mut String, artifacts: &ArtifactContext) {
    prompt.push_str("## Current artifacts\nThese are authoritative when they differ from the source session.\n\n");
    prompt.push_str("### Plan\n");
    prompt.push_str(artifacts.plan.as_deref().unwrap_or("_No successful plan run._"));
    prompt.push_str("\n\n### Implementation report\n");
    prompt.push_str(artifacts.report.as_deref().unwrap_or("_No implementation report._"));
    prompt.push_str("\n\n### Current diff\n```diff\n");
    prompt.push_str(&artifacts.diff);
    prompt.push_str("\n```\n\n");
}

const ANSWER_ONLY_INSTRUCTIONS: &str = "## Instructions\nAnswer only the current user question. Use the source \
conversation and current artifacts as context. This is strictly READ-ONLY: do not create, edit, delete, or move \
files; do not run git mutations; do not change the ticket, plan, report, review, actions, comments, attachments, \
PR, branch, or worktree. Do not call mutating MCP tools. Do not create commits or push. Return the complete answer \
as your final message and nothing else.\n";

async fn run_attempt(
    qc: &QuestionContext,
    started: &StartedQuestion,
    prepared: &PreparedPrompt,
    cwd: &Path,
    logger: &SessionLogger,
) -> Result<RunOutcome, RunFailure> {
    let env = question_env(qc);
    let branch = workspace::existing_branch(&qc.config.workspace_root, qc.project.project_id, qc.trigger.task.id)
        .await
        .unwrap_or_default();
    let containers = match run::start_container_runtime(
        &qc.config,
        &qc.image_locks,
        &qc.project,
        qc.trigger.task.id,
        started.run.id,
        cwd,
        false,
        &env,
        &[],
    )
    .await
    {
        Ok(runtime) => runtime,
        Err(failure) => return Err(failure),
    };
    let exec = match &containers {
        Some(_) => run::exec_env(&qc.config, started.run.id, false),
        None => workspace::ExecEnv::host(false),
    };
    let spec = RunSpec {
        task_id: qc.trigger.task.id,
        run_id: started.run.id,
        cwd: cwd.to_path_buf(),
        prompt: prepared.prompt.clone(),
        kind: QUESTION_RUN_KIND,
        resume_session: None,
        fork_session: prepared.fork_session.clone(),
        fallback_prompt: Some(prepared.fallback_prompt.clone()),
        branch,
        env,
        exec,
        config_options: qc.config.driver.config_options_for(QUESTION_RUN_KIND),
        logger: logger.clone(),
        phase_tx: None,
        doctor: None,
    };
    let timeout = Duration::from_secs(qc.config.run_timeout_minutes * 60);
    tokio::select! {
        _ = qc.cancel.cancelled() => Err(RunFailure::new(
            DriverError::Transient("question cancelled".to_string()),
            None,
        )),
        result = tokio::time::timeout(timeout, qc.driver.run(spec)) => {
            result.unwrap_or_else(|_| Err(RunFailure::new(
                DriverError::Transient(format!("timeout after {} minutes", qc.config.run_timeout_minutes)),
                None,
            )))
        }
    }
}

fn question_env(qc: &QuestionContext) -> Vec<(String, String)> {
    if qc.config.execution.is_container() {
        return crate::container::container_env(qc.trigger.task.id);
    }
    if qc.config.execution.is_bwrap() {
        return crate::bwrap::run_env(qc.trigger.task.id);
    }
    run::host_run_env(&qc.config, qc.trigger.task.id, qc.port_block.as_ref())
}

async fn finish_run_with_retry(
    qc: &QuestionContext,
    run_id: i32,
    body: &FinishRunBody,
) -> Result<(), crate::client::ClientError> {
    let mut backoff = Duration::from_secs(qc.config.retry_backoff_secs.max(1));
    loop {
        match qc.client.finish_run(run_id, body).await {
            Ok(_) => {
                forget_question_run(&qc.config, qc.trigger.question.id);
                return Ok(());
            }
            Err(e) if e.is_transient() => {
                tracing::warn!(run_id, error = %e, backoff_secs = backoff.as_secs(),
                    "question: transient finish failure; retrying");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
            Err(e) => return Err(e),
        }
    }
}

async fn finish_failure(qc: &QuestionContext, started: &StartedQuestion, error: String, failure: Option<&RunFailure>) {
    let mut body = FinishRunBody::failed(error);
    if let Some(failure) = failure {
        body.session_id = failure.session_id.clone();
        body.input_tokens = failure.input_tokens;
        body.output_tokens = failure.output_tokens;
    }
    if let Err(e) = finish_run_with_retry(qc, started.run.id, &body).await {
        tracing::warn!(run_id = started.run.id, error = %e, "question: could not record failure");
    }
}

async fn finish_cancelled(qc: &QuestionContext, started: &StartedQuestion, failure: Option<RunFailure>) {
    let requested = qc
        .client
        .task_agent_questions(qc.trigger.task.id)
        .await
        .ok()
        .and_then(|questions| questions.into_iter().find(|q| q.id == started.question.id))
        .is_some_and(|q| q.status == "cancel_requested");
    let mut body = if requested {
        FinishRunBody::failed("cancelled by user".to_string())
    } else {
        FinishRunBody::failed("cancelled (human intervention or daemon shutdown)".to_string())
    };
    if let Some(failure) = failure {
        body.session_id = failure.session_id;
        body.input_tokens = failure.input_tokens;
        body.output_tokens = failure.output_tokens;
    }
    if let Err(e) = finish_run_with_retry(qc, started.run.id, &body).await {
        tracing::warn!(run_id = started.run.id, error = %e, "question: could not record cancellation");
    }
}

#[derive(Debug)]
pub struct WorktreeSnapshot {
    head: String,
    symbolic_head: Vec<u8>,
    head_reflog: Vec<u8>,
    isolated_refs: bool,
    initial_local_refs: std::collections::BTreeMap<Vec<u8>, Vec<u8>>,
    status: Vec<u8>,
    staged_diff: Vec<u8>,
    diff: Vec<u8>,
    untracked: Vec<WorktreeFile>,
    backup: SnapshotBackup,
}

#[derive(Debug)]
struct SnapshotBackup {
    path: PathBuf,
}

impl SnapshotBackup {
    fn create() -> Result<Self, String> {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        loop {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("remoter-question-backup-{}-{id}", std::process::id()));
            match create_snapshot_backup_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("create snapshot backup {}: {e}", path.display())),
            }
        }
    }
}

fn create_snapshot_backup_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn create_snapshot_backup_file(path: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map(drop)
}

#[cfg(unix)]
fn worktree_file_mode(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn worktree_file_mode(_metadata: &std::fs::Metadata) -> u32 {
    0
}

impl Drop for SnapshotBackup {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.path.display(), error = %e, "question: could not remove snapshot backup");
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct WorktreeFile {
    name: Vec<u8>,
    hash: [u8; 32],
    symlink: bool,
    mode: u32,
}

impl PartialEq for WorktreeSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.head == other.head
            && self.symbolic_head == other.symbolic_head
            && self.status == other.status
            && self.staged_diff == other.staged_diff
            && self.diff == other.diff
            && self.untracked == other.untracked
            && (!(self.isolated_refs || other.isolated_refs) || self.initial_local_refs == other.initial_local_refs)
    }
}

impl Eq for WorktreeSnapshot {}

impl WorktreeSnapshot {
    fn changed_since(&self, after: &Self) -> bool {
        self != after || self.head_reflog != after.head_reflog
    }

    pub async fn capture(cwd: &Path) -> Result<Self, String> {
        Self::capture_with_ref_isolation(cwd, false).await
    }

    async fn capture_isolated(cwd: &Path) -> Result<Self, String> {
        Self::capture_with_ref_isolation(cwd, true).await
    }

    async fn capture_with_ref_isolation(cwd: &Path, isolated_refs: bool) -> Result<Self, String> {
        use sha2::{Digest, Sha256};

        let backup = SnapshotBackup::create()?;
        let head = git_output(cwd, &["rev-parse", "HEAD"]).await?;
        let symbolic_head = git_output(cwd, &["symbolic-ref", "--quiet", "HEAD"])
            .await
            .unwrap_or_default();
        let head_reflog = git_output(cwd, &["reflog", "show", "--format=%gs", "HEAD"]).await?;
        let initial_local_refs = local_branch_refs(cwd).await?;
        let status = git_output(cwd, &["status", "--porcelain=v1", "-z", "--untracked-files=all"]).await?;
        let staged_diff = git_output(cwd, &["diff", "--binary", "--cached", "HEAD"]).await?;
        let diff = git_output(cwd, &["diff", "--binary"]).await?;
        let names = git_output(cwd, &["ls-files", "--others", "-z"]).await?;
        let mut untracked = Vec::new();
        for name in names.split(|b| *b == 0).filter(|name| !name.is_empty()) {
            let path = cwd.join(path_from_git_name(name));
            let metadata =
                std::fs::symlink_metadata(&path).map_err(|e| format!("stat untracked file {}: {e}", path.display()))?;
            let symlink = metadata.file_type().is_symlink();
            let contents = if symlink {
                path_to_bytes(
                    &std::fs::read_link(&path)
                        .map_err(|e| format!("read untracked symlink {}: {e}", path.display()))?,
                )
            } else {
                tokio::fs::read(&path)
                    .await
                    .map_err(|e| format!("read untracked file {}: {e}", path.display()))?
            };
            let backup_path = backup.path.join(untracked.len().to_string());
            create_snapshot_backup_file(&backup_path)
                .map_err(|e| format!("create backup for untracked file {}: {e}", path.display()))?;
            tokio::fs::write(&backup_path, &contents)
                .await
                .map_err(|e| format!("back up untracked file {}: {e}", path.display()))?;
            untracked.push(WorktreeFile {
                name: name.to_vec(),
                hash: Sha256::digest(&contents).into(),
                symlink,
                mode: worktree_file_mode(&metadata),
            });
        }
        Ok(Self {
            head: String::from_utf8_lossy(&head).trim().to_string(),
            symbolic_head,
            head_reflog,
            isolated_refs,
            initial_local_refs,
            status,
            staged_diff,
            diff,
            untracked,
            backup,
        })
    }

    pub async fn restore(&self, cwd: &Path) -> Result<(), String> {
        let symbolic_head = std::str::from_utf8(&self.symbolic_head)
            .map_err(|e| format!("original symbolic HEAD is not UTF-8: {e}"))?
            .trim();
        let current_head = String::from_utf8_lossy(&git_output(cwd, &["rev-parse", "HEAD"]).await?)
            .trim()
            .to_string();
        let current_symbolic_head = git_output(cwd, &["symbolic-ref", "--quiet", "HEAD"])
            .await
            .unwrap_or_default();
        let current_symbolic_head = std::str::from_utf8(&current_symbolic_head)
            .map_err(|e| format!("current symbolic HEAD is not UTF-8: {e}"))?
            .trim();
        let current_refs = local_branch_refs(cwd).await?;
        let current_reflog = git_output(cwd, &["reflog", "show", "--format=%gs", "HEAD"]).await?;
        let new_reflog = current_reflog
            .strip_suffix(self.head_reflog.as_slice())
            .ok_or_else(|| "HEAD reflog no longer contains the question snapshot history".to_string())?;
        let mut touched_refs = std::collections::BTreeSet::new();
        if !symbolic_head.is_empty() {
            touched_refs.insert(symbolic_head.as_bytes().to_vec());
        }
        if !current_symbolic_head.is_empty() {
            touched_refs.insert(current_symbolic_head.as_bytes().to_vec());
        }
        if self.isolated_refs {
            touched_refs.extend(self.initial_local_refs.keys().cloned());
            touched_refs.extend(current_refs.keys().cloned());
        }
        for line in new_reflog.split(|b| *b == b'\n') {
            let Some(movement) = line.strip_prefix(b"checkout: moving from ") else {
                continue;
            };
            let Some(separator) = movement.windows(4).position(|window| window == b" to ") else {
                continue;
            };
            for name in [&movement[..separator], &movement[separator + 4..]] {
                let full_name = if name.starts_with(b"refs/heads/") {
                    name.to_vec()
                } else {
                    [b"refs/heads/".as_slice(), name].concat()
                };
                if current_refs.contains_key(&full_name) || self.initial_local_refs.contains_key(&full_name) {
                    touched_refs.insert(full_name);
                }
            }
        }

        for name in &touched_refs {
            let Some(initial_head) = self.initial_local_refs.get(name) else {
                continue;
            };
            let name_text = std::str::from_utf8(name).map_err(|e| format!("branch name is not UTF-8: {e}"))?;
            let initial_head = std::str::from_utf8(initial_head)
                .map_err(|e| format!("branch {name_text} snapshot commit is not UTF-8: {e}"))?;
            match current_refs.get(name) {
                Some(current_head) if current_head != initial_head.as_bytes() => {
                    let current_head = std::str::from_utf8(current_head)
                        .map_err(|e| format!("branch {name_text} current commit is not UTF-8: {e}"))?;
                    git_output(cwd, &["update-ref", name_text, initial_head, current_head]).await?;
                }
                Some(_) => {}
                None => {
                    git_output(cwd, &["update-ref", name_text, initial_head, ""]).await?;
                }
            }
        }
        if symbolic_head.is_empty() {
            git_output(cwd, &["update-ref", "--no-deref", "HEAD", &self.head, &current_head]).await?;
        } else {
            git_output(cwd, &["symbolic-ref", "HEAD", symbolic_head]).await?;
        }
        for name in &touched_refs {
            if self.initial_local_refs.contains_key(name) {
                continue;
            }
            let Some(current_head) = current_refs.get(name) else {
                continue;
            };
            let name_text = std::str::from_utf8(name).map_err(|e| format!("branch name is not UTF-8: {e}"))?;
            let current_head = std::str::from_utf8(current_head)
                .map_err(|e| format!("branch {name_text} current commit is not UTF-8: {e}"))?;
            git_output(cwd, &["update-ref", "-d", name_text, current_head]).await?;
        }

        self.restore_worktree(cwd).await?;
        let restored = Self::capture_with_ref_isolation(cwd, self.isolated_refs).await?;
        if restored != *self {
            return Err("restored HEAD, index, or worktree differs from the original snapshot".to_string());
        }
        Ok(())
    }

    async fn restore_worktree(&self, cwd: &Path) -> Result<(), String> {
        git_output(cwd, &["reset", "--hard", &self.head]).await?;
        git_output(cwd, &["clean", "-ffdx"]).await?;
        if !self.staged_diff.is_empty() {
            git_apply(cwd, &["apply", "--index", "--binary", "-"], &self.staged_diff).await?;
        }
        if !self.diff.is_empty() {
            git_apply(cwd, &["apply", "--binary", "-"], &self.diff).await?;
        }
        for (index, file) in self.untracked.iter().enumerate() {
            let path = cwd.join(path_from_git_name(&file.name));
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| format!("create parent for {}: {e}", path.display()))?;
            }
            let contents = tokio::fs::read(self.backup.path.join(index.to_string()))
                .await
                .map_err(|e| format!("read backup for {}: {e}", path.display()))?;
            restore_untracked_file(&path, &contents, file.symlink, file.mode)?;
        }
        Ok(())
    }
}

#[doc(hidden)]
pub struct QuestionWorktree {
    path: PathBuf,
    _temp_dir: SnapshotBackup,
}

impl QuestionWorktree {
    #[doc(hidden)]
    pub async fn create(source: &Path, workspace_root: &Path, project_id: i32, run_id: i32) -> Result<Self, String> {
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT_ID: AtomicU64 = AtomicU64::new(0);

        let snapshot = WorktreeSnapshot::capture(source).await?;
        let parent = workspace_root.join(format!("p{project_id}"));
        std::fs::create_dir_all(&parent)
            .map_err(|e| format!("create question clone parent {}: {e}", parent.display()))?;
        let temp_dir = loop {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!("question-{run_id}-{}-{id}", std::process::id()));
            match create_snapshot_backup_dir(&path) {
                Ok(()) => break SnapshotBackup { path },
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("create question clone directory {}: {e}", path.display())),
            }
        };
        let path = temp_dir.path.clone();
        git_output(
            source,
            &[
                "clone",
                "--shared",
                "--no-checkout",
                &source.to_string_lossy(),
                &path.to_string_lossy(),
            ],
        )
        .await?;
        for (name, commit) in &snapshot.initial_local_refs {
            let name = std::str::from_utf8(name).map_err(|e| format!("branch name is not UTF-8: {e}"))?;
            let commit =
                std::str::from_utf8(commit).map_err(|e| format!("branch {name} snapshot commit is not UTF-8: {e}"))?;
            git_output(&path, &["update-ref", name, commit]).await?;
        }
        let symbolic_head = std::str::from_utf8(&snapshot.symbolic_head)
            .map_err(|e| format!("original symbolic HEAD is not UTF-8: {e}"))?
            .trim();
        if symbolic_head.is_empty() {
            git_output(&path, &["update-ref", "--no-deref", "HEAD", &snapshot.head]).await?;
        } else {
            git_output(&path, &["update-ref", symbolic_head, &snapshot.head]).await?;
            git_output(&path, &["symbolic-ref", "HEAD", symbolic_head]).await?;
        }
        snapshot.restore_worktree(&path).await?;
        let cloned = WorktreeSnapshot::capture_isolated(&path).await?;
        if cloned != snapshot {
            return Err("isolated question worktree differs from the source snapshot".to_string());
        }
        Ok(Self {
            path,
            _temp_dir: temp_dir,
        })
    }

    #[doc(hidden)]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

async fn local_branch_refs(cwd: &Path) -> Result<std::collections::BTreeMap<Vec<u8>, Vec<u8>>, String> {
    let output = git_output(
        cwd,
        &["for-each-ref", "--format=%(refname)%00%(objectname)", "refs/heads"],
    )
    .await?;
    let mut refs = std::collections::BTreeMap::new();
    for line in output.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
        let separator = line
            .iter()
            .position(|b| *b == 0)
            .ok_or_else(|| "git for-each-ref returned a malformed local branch".to_string())?;
        let (name, commit) = line.split_at(separator);
        let commit = &commit[1..];
        refs.insert(name.to_vec(), commit.to_vec());
    }
    Ok(refs)
}

#[cfg(unix)]
fn path_from_git_name(name: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    PathBuf::from(std::ffi::OsString::from_vec(name.to_vec()))
}

#[cfg(not(unix))]
fn path_from_git_name(name: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(name).into_owned())
}

#[cfg(unix)]
fn path_to_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn path_to_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().as_bytes().to_vec()
}

#[cfg(unix)]
fn restore_untracked_file(path: &Path, contents: &[u8], symlink: bool, mode: u32) -> Result<(), String> {
    if symlink {
        std::os::unix::fs::symlink(path_from_git_name(contents), path)
            .map_err(|e| format!("restore untracked symlink {}: {e}", path.display()))
    } else {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, contents).map_err(|e| format!("restore untracked file {}: {e}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| format!("restore untracked file mode {}: {e}", path.display()))
    }
}

#[cfg(not(unix))]
fn restore_untracked_file(path: &Path, contents: &[u8], symlink: bool, _mode: u32) -> Result<(), String> {
    if symlink {
        Err(format!(
            "cannot restore untracked symlink {} on this platform",
            path.display()
        ))
    } else {
        std::fs::write(path, contents).map_err(|e| format!("restore untracked file {}: {e}", path.display()))
    }
}

async fn git_output(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = tokio::process::Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .await
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

async fn git_apply(cwd: &Path, args: &[&str], input: &[u8]) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;

    let mut child = tokio::process::Command::new("git")
        .current_dir(cwd)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    let mut stdin = child.stdin.take().expect("piped git stdin");
    let write = async move {
        stdin.write_all(input).await?;
        stdin.shutdown().await
    };
    let (write_result, output) = tokio::join!(write, child.wait_with_output());
    write_result.map_err(|e| format!("git {} stdin: {e}", args.join(" ")))?;
    let output = output.map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: i32, kind: &str, session: Option<&str>) -> AgentRunDto {
        AgentRunDto {
            id,
            task_id: 7,
            agent_user_id: 1,
            kind: kind.to_string(),
            status: "succeeded".to_string(),
            session_id: session.map(str::to_string),
            branch: None,
            plan: None,
            summary: None,
            error: None,
            pr_url: None,
            pr_error: None,
            input_tokens: None,
            output_tokens: None,
            attempt: 1,
            phase: None,
            created_at: None,
        }
    }

    fn question(id: i32, status: &str, run_id: Option<i32>) -> AgentQuestionDto {
        AgentQuestionDto {
            id,
            task_id: 7,
            body: format!("question {id}"),
            status: status.to_string(),
            answer: None,
            error: None,
            run_id,
            source_run_id: None,
            created_at: None,
        }
    }

    fn question_for_source(id: i32, status: &str, run_id: Option<i32>, source_run_id: i32) -> AgentQuestionDto {
        AgentQuestionDto {
            source_run_id: Some(source_run_id),
            ..question(id, status, run_id)
        }
    }

    #[test]
    fn followup_forks_latest_successful_question() {
        let history = vec![
            question_for_source(1, "succeeded", Some(10), 1),
            question_for_source(2, "failed", Some(11), 1),
            question_for_source(3, "succeeded", Some(12), 1),
            question_for_source(4, "pending", None, 1),
        ];
        let runs = vec![
            run(12, "question", Some("fork-two")),
            run(11, "question", Some("failed-fork")),
            run(10, "question", Some("fork-one")),
            run(1, "implement", Some("source")),
        ];
        assert_eq!(
            followup_source(&history, &runs, Some(1)).and_then(|r| r.session_id),
            Some("fork-two".to_string())
        );
    }

    #[test]
    fn first_question_has_no_followup_source() {
        assert!(
            followup_source(
                &[question_for_source(1, "pending", None, 1)],
                &[run(1, "implement", Some("source"))],
                Some(1),
            )
            .is_none()
        );
    }

    #[test]
    fn answer_prompt_is_read_only_and_carries_current_artifacts() {
        let prompt = render_answer_prompt(
            &question(9, "pending", None),
            &ArtifactContext {
                plan: Some("current plan".to_string()),
                report: Some("current report".to_string()),
                diff: "current diff".to_string(),
            },
        );
        assert!(prompt.contains("question 9"));
        assert!(prompt.contains("current plan"));
        assert!(prompt.contains("current report"));
        assert!(prompt.contains("current diff"));
        assert!(prompt.contains("strictly READ-ONLY"));
        assert!(!prompt.contains("set_task_status"));
    }

    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn spawn_backend(responses: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<String>>>) {
        spawn_backend_impl(responses, false).await
    }

    async fn spawn_full_backend(responses: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<String>>>) {
        spawn_backend_impl(responses, true).await
    }

    async fn spawn_backend_impl(
        responses: Vec<(u16, String)>,
        full_requests: bool,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        tokio::spawn(async move {
            for (status, body) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0u8; 2048];
                loop {
                    let header_end = request.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
                    let content_length = header_end
                        .and_then(|end| {
                            String::from_utf8_lossy(&request[..end]).lines().find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                        })
                        .unwrap_or(0);
                    if header_end.is_some_and(|end| request.len() >= end + content_length) {
                        break;
                    }
                    match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&chunk[..n]),
                    }
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                let unsupported_queue = request.lines().next().is_some_and(|line| {
                    line.starts_with("GET /api/v1/agent-questions?assignee=me&status=")
                        && !line.starts_with("GET /api/v1/agent-questions?assignee=me&status=pending ")
                        && !line.starts_with("GET /api/v1/agent-questions?assignee=me&status=cancel_requested ")
                });
                let entry = if full_requests {
                    request
                } else {
                    request.lines().next().unwrap_or_default().to_string()
                };
                recorded.lock().unwrap().push(entry);
                let (status, body) = if unsupported_queue {
                    (400, "{}".to_string())
                } else {
                    (status, body)
                };
                let response = format!(
                    "HTTP/1.1 {status} Reason\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (format!("http://{addr}"), requests)
    }

    fn run_json(id: i32, kind: &str, status: &str, session: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "task_id": 7,
            "agent_user_id": 1,
            "kind": kind,
            "status": status,
            "session_id": session,
            "branch": null,
            "plan": null,
            "summary": null,
            "error": null,
            "pr_url": null,
            "pr_error": null,
            "input_tokens": null,
            "output_tokens": null,
            "attempt": 1
        })
    }

    fn question_json(id: i32, status: &str, run_id: Option<i32>) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "taskId": 7,
            "body": format!("question {id}"),
            "status": status,
            "answer": null,
            "error": null,
            "runId": run_id,
            "sourceRunId": 10
        })
    }

    fn task_summary(id: i32, status: &str) -> TaskSummary {
        TaskSummary {
            id,
            project_id: 1,
            project_name: "project".to_string(),
            feature_id: 1,
            feature_description: "feature".to_string(),
            title: format!("task {id}"),
            description: "description".to_string(),
            task_status: status.to_string(),
            task_priority: None,
            actions_total: 0,
            actions_completed: 0,
            time_spent: 0,
            blocked: false,
            agent_review_requested: false,
            goal_id: None,
        }
    }

    #[tokio::test]
    async fn poll_is_fifo_and_only_launches_in_qa_statuses() {
        let pending = serde_json::json!([
            {"id":9,"taskId":8,"body":"new","status":"pending"},
            {"id":5,"taskId":6,"body":"wrong task state","status":"pending"},
            {"id":2,"taskId":7,"body":"old","status":"pending"}
        ]);
        let tasks = serde_json::json!([
            {"id":7,"projectId":1,"projectName":"p","featureId":1,"featureDescription":"f","title":"seven","description":"d","taskStatus":"plan_review","actionsTotal":0,"actionsCompleted":0,"timeSpent":0},
            {"id":8,"projectId":1,"projectName":"p","featureId":1,"featureDescription":"f","title":"eight","description":"d","taskStatus":"review","actionsTotal":0,"actionsCompleted":0,"timeSpent":0},
            {"id":6,"projectId":1,"projectName":"p","featureId":1,"featureDescription":"f","title":"six","description":"d","taskStatus":"implement","actionsTotal":0,"actionsCompleted":0,"timeSpent":0}
        ]);
        let (url, _) = spawn_backend(vec![
            (200, pending.to_string()),
            (200, "[]".to_string()),
            (200, tasks.to_string()),
            (200, "[]".to_string()),
            (200, "[]".to_string()),
        ])
        .await;
        let client = RemoterClient::new(&url, "tok", None);
        let result = Questioner::new().poll(&client).await;
        let ids: Vec<i32> = result.pending.iter().map(|t| t.question.id).collect();
        assert_eq!(ids, [2, 9]);
    }

    #[tokio::test]
    async fn old_backend_disables_question_polling_without_repeated_requests() {
        let (url, requests) = spawn_backend(vec![(404, "{}".to_string())]).await;
        let client = RemoterClient::new(&url, "tok", None);
        let mut questioner = Questioner::new();
        assert!(questioner.poll(&client).await.pending.is_empty());
        assert!(questioner.poll(&client).await.pending.is_empty());
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    fn init_repo(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
        std::fs::write(path.join("tracked.txt"), "before\n").unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", "tracked.txt"],
            vec![
                "-c",
                "user.email=test@remoter",
                "-c",
                "user.name=test",
                "commit",
                "-qm",
                "initial",
            ],
        ] {
            let status = std::process::Command::new("git")
                .current_dir(path)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
        }
    }

    #[tokio::test]
    async fn snapshot_detects_head_and_worktree_changes() {
        let dir = std::env::temp_dir().join(format!("remoter-question-snapshot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_repo(&dir);
        let before = WorktreeSnapshot::capture(&dir).await.unwrap();
        assert_eq!(before, WorktreeSnapshot::capture(&dir).await.unwrap());
        std::fs::write(dir.join("tracked.txt"), "after\n").unwrap();
        assert_ne!(before, WorktreeSnapshot::capture(&dir).await.unwrap());
        std::fs::write(dir.join("tracked.txt"), "before\n").unwrap();
        std::fs::write(dir.join("untracked.txt"), "new\n").unwrap();
        let with_untracked = WorktreeSnapshot::capture(&dir).await.unwrap();
        assert_ne!(before, with_untracked);
        std::fs::write(dir.join("untracked.txt"), "changed\n").unwrap();
        assert_ne!(with_untracked, WorktreeSnapshot::capture(&dir).await.unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn snapshot_detects_branch_change_at_the_same_commit() {
        let dir = std::env::temp_dir().join(format!("remoter-question-branch-snapshot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_repo(&dir);
        let before = WorktreeSnapshot::capture(&dir).await.unwrap();
        let status = std::process::Command::new("git")
            .current_dir(&dir)
            .args(["checkout", "-q", "-b", "question-side-effect"])
            .status()
            .unwrap();
        assert!(status.success());
        let after = WorktreeSnapshot::capture(&dir).await.unwrap();
        assert_eq!(before.head, after.head);
        assert_ne!(before, after);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn snapshot_restores_dirty_worktree_commit_and_branch_byte_for_byte() {
        let dir = std::env::temp_dir().join(format!("remoter-question-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_repo(&dir);
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .current_dir(&dir)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        std::fs::write(dir.join(".gitignore"), ".cache/\n").unwrap();
        git(&["add", ".gitignore"]);
        git(&[
            "-c",
            "user.email=test@remoter",
            "-c",
            "user.name=test",
            "commit",
            "-qm",
            "ignore cache",
        ]);
        std::fs::write(dir.join("tracked.txt"), "staged before\n").unwrap();
        git(&["add", "tracked.txt"]);
        std::fs::write(dir.join("tracked.txt"), "unstaged before\n").unwrap();
        std::fs::write(dir.join("untracked.txt"), "untracked before\0bytes\n").unwrap();
        std::fs::create_dir(dir.join(".cache")).unwrap();
        std::fs::write(dir.join(".cache/answer.tmp"), "ignored before\0bytes\n").unwrap();
        let before = WorktreeSnapshot::capture(&dir).await.unwrap();

        std::fs::write(dir.join("tracked.txt"), "question commit\n").unwrap();
        std::fs::write(dir.join("untracked.txt"), "question changed\n").unwrap();
        std::fs::write(dir.join("new-untracked.txt"), "question created\n").unwrap();
        std::fs::write(dir.join(".cache/answer.tmp"), "question changed\n").unwrap();
        std::fs::write(dir.join(".cache/new.tmp"), "question created\n").unwrap();
        git(&["checkout", "-q", "-b", "question-side-effect"]);
        git(&["add", "tracked.txt"]);
        git(&[
            "-c",
            "user.email=test@remoter",
            "-c",
            "user.name=test",
            "commit",
            "-qm",
            "question side effect",
        ]);

        before.restore(&dir).await.unwrap();

        assert_eq!(before, WorktreeSnapshot::capture(&dir).await.unwrap());
        assert_eq!(std::fs::read(dir.join("tracked.txt")).unwrap(), b"unstaged before\n");
        assert_eq!(
            std::fs::read(dir.join("untracked.txt")).unwrap(),
            b"untracked before\0bytes\n"
        );
        assert_eq!(
            std::fs::read(dir.join(".cache/answer.tmp")).unwrap(),
            b"ignored before\0bytes\n"
        );
        assert!(!dir.join("new-untracked.txt").exists());
        assert!(!dir.join(".cache/new.tmp").exists());
        let staged = std::process::Command::new("git")
            .current_dir(&dir)
            .args(["show", ":tracked.txt"])
            .output()
            .unwrap();
        assert!(staged.status.success());
        assert_eq!(staged.stdout, b"staged before\n");
        let branch = std::process::Command::new("git")
            .current_dir(&dir)
            .args(["symbolic-ref", "--short", "HEAD"])
            .output()
            .unwrap();
        assert!(branch.status.success());
        assert_eq!(
            String::from_utf8_lossy(&branch.stdout).trim(),
            String::from_utf8_lossy(&before.symbolic_head)
                .trim()
                .trim_start_matches("refs/heads/")
        );
        assert!(
            !std::process::Command::new("git")
                .current_dir(&dir)
                .args(["show-ref", "--verify", "--quiet", "refs/heads/question-side-effect"])
                .status()
                .unwrap()
                .success()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn snapshot_ignores_and_preserves_parallel_ticket_branch_updates() {
        let dir = std::env::temp_dir().join(format!("remoter-question-parallel-refs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_repo(&dir);
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .current_dir(&dir)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        let git_output = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(&dir)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        let before = WorktreeSnapshot::capture(&dir).await.unwrap();
        let tree = git_output(&["rev-parse", "HEAD^{tree}"]);
        let commit = |parent: &str, message: &str| {
            git_output(&[
                "-c",
                "user.email=test@remoter",
                "-c",
                "user.name=test",
                "commit-tree",
                &tree,
                "-p",
                parent,
                "-m",
                message,
            ])
        };

        let other_v1 = commit(&before.head, "other ticket v1");
        git(&["update-ref", "refs/heads/other-ticket", &other_v1]);
        assert_eq!(before, WorktreeSnapshot::capture(&dir).await.unwrap());

        std::fs::write(dir.join("tracked.txt"), "question commit\n").unwrap();
        git(&["checkout", "-q", "-b", "question-side-effect"]);
        git(&["add", "tracked.txt"]);
        git(&[
            "-c",
            "user.email=test@remoter",
            "-c",
            "user.name=test",
            "commit",
            "-qm",
            "question side effect",
        ]);
        let other_v2 = commit(&other_v1, "other ticket v2");
        git(&["update-ref", "refs/heads/other-ticket", &other_v2, &other_v1]);
        let other_new = commit(&other_v2, "other ticket new branch");
        git(&["update-ref", "refs/heads/other-ticket-new", &other_new]);

        before.restore(&dir).await.unwrap();

        assert_eq!(before, WorktreeSnapshot::capture(&dir).await.unwrap());
        assert_eq!(git_output(&["rev-parse", "refs/heads/other-ticket"]), other_v2);
        assert_eq!(git_output(&["rev-parse", "refs/heads/other-ticket-new"]), other_new);
        assert!(
            !std::process::Command::new("git")
                .current_dir(&dir)
                .args(["show-ref", "--verify", "--quiet", "refs/heads/question-side-effect"])
                .status()
                .unwrap()
                .success()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn snapshot_restores_preexisting_question_head_and_preserves_independent_ref() {
        let dir = std::env::temp_dir().join(format!("remoter-question-existing-head-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_repo(&dir);
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .current_dir(&dir)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        let git_output = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(&dir)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        git(&["branch", "second-ticket"]);
        let before = WorktreeSnapshot::capture(&dir).await.unwrap();
        let tree = git_output(&["rev-parse", "HEAD^{tree}"]);
        let commit = |parent: &str, message: &str| {
            git_output(&[
                "-c",
                "user.email=test@remoter",
                "-c",
                "user.name=test",
                "commit-tree",
                &tree,
                "-p",
                parent,
                "-m",
                message,
            ])
        };
        let third_v1 = commit(&before.head, "third ticket v1");
        git(&["update-ref", "refs/heads/third-ticket", &third_v1]);

        git(&["checkout", "-q", "second-ticket"]);
        std::fs::write(dir.join("tracked.txt"), "question commit\n").unwrap();
        git(&["add", "tracked.txt"]);
        git(&[
            "-c",
            "user.email=test@remoter",
            "-c",
            "user.name=test",
            "commit",
            "-qm",
            "question on existing branch",
        ]);
        assert_ne!(git_output(&["rev-parse", "refs/heads/second-ticket"]), before.head);
        let third_v2 = commit(&third_v1, "third ticket v2");
        git(&["update-ref", "refs/heads/third-ticket", &third_v2, &third_v1]);

        before.restore(&dir).await.unwrap();

        assert_eq!(before, WorktreeSnapshot::capture(&dir).await.unwrap());
        assert_eq!(git_output(&["rev-parse", "refs/heads/second-ticket"]), before.head);
        assert_eq!(git_output(&["rev-parse", "refs/heads/third-ticket"]), third_v2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn git_test(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn git_test_output(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn commit_test_tree(dir: &Path, parent: &str, message: &str) -> String {
        let tree = git_test_output(dir, &["rev-parse", "HEAD^{tree}"]);
        git_test_output(
            dir,
            &[
                "-c",
                "user.email=test@remoter",
                "-c",
                "user.name=test",
                "commit-tree",
                &tree,
                "-p",
                parent,
                "-m",
                message,
            ],
        )
    }

    fn original_test_branch(snapshot: &WorktreeSnapshot) -> String {
        String::from_utf8(snapshot.symbolic_head.clone())
            .unwrap()
            .trim()
            .trim_start_matches("refs/heads/")
            .to_string()
    }

    #[tokio::test]
    async fn snapshot_detects_new_branch_after_returning_to_original_head() {
        let dir = std::env::temp_dir().join(format!("remoter-question-return-new-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_repo(&dir);
        let before = WorktreeSnapshot::capture(&dir).await.unwrap();
        let original = original_test_branch(&before);
        git_test(&dir, &["checkout", "-q", "-b", "question-side-effect"]);
        std::fs::write(dir.join("tracked.txt"), "question commit\n").unwrap();
        git_test(&dir, &["add", "tracked.txt"]);
        git_test(
            &dir,
            &[
                "-c",
                "user.email=test@remoter",
                "-c",
                "user.name=test",
                "commit",
                "-qm",
                "question side effect",
            ],
        );
        git_test(&dir, &["checkout", "-q", &original]);

        let after = WorktreeSnapshot::capture(&dir).await.unwrap();
        assert_eq!(before, after);
        assert!(before.changed_since(&after));
        before.restore(&dir).await.unwrap();

        assert_eq!(before, WorktreeSnapshot::capture(&dir).await.unwrap());
        assert!(
            !std::process::Command::new("git")
                .current_dir(&dir)
                .args(["show-ref", "--verify", "--quiet", "refs/heads/question-side-effect"])
                .status()
                .unwrap()
                .success()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn snapshot_restores_preexisting_branch_after_returning_to_original_head() {
        let dir = std::env::temp_dir().join(format!("remoter-question-return-existing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_repo(&dir);
        git_test(&dir, &["branch", "second-ticket"]);
        let before = WorktreeSnapshot::capture(&dir).await.unwrap();
        let original = original_test_branch(&before);
        let third_v1 = commit_test_tree(&dir, &before.head, "third ticket v1");
        git_test(&dir, &["update-ref", "refs/heads/third-ticket", &third_v1]);
        git_test(&dir, &["checkout", "-q", "second-ticket"]);
        std::fs::write(dir.join("tracked.txt"), "question commit\n").unwrap();
        git_test(&dir, &["add", "tracked.txt"]);
        git_test(
            &dir,
            &[
                "-c",
                "user.email=test@remoter",
                "-c",
                "user.name=test",
                "commit",
                "-qm",
                "question on existing branch",
            ],
        );
        git_test(&dir, &["checkout", "-q", &original]);
        let third_v2 = commit_test_tree(&dir, &third_v1, "third ticket v2");
        git_test(&dir, &["update-ref", "refs/heads/third-ticket", &third_v2, &third_v1]);

        let after = WorktreeSnapshot::capture(&dir).await.unwrap();
        assert_eq!(before, after);
        assert!(before.changed_since(&after));
        before.restore(&dir).await.unwrap();

        assert_eq!(before, WorktreeSnapshot::capture(&dir).await.unwrap());
        assert_eq!(
            git_test_output(&dir, &["rev-parse", "refs/heads/second-ticket"]),
            before.head
        );
        assert_eq!(
            git_test_output(&dir, &["rev-parse", "refs/heads/third-ticket"]),
            third_v2
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn snapshot_restores_original_ref_changed_while_detached() {
        let dir = std::env::temp_dir().join(format!("remoter-question-detached-ref-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_repo(&dir);
        let before = WorktreeSnapshot::capture(&dir).await.unwrap();
        let original = original_test_branch(&before);
        let original_ref = format!("refs/heads/{original}");
        git_test(&dir, &["checkout", "-q", "--detach"]);
        let side_commit = commit_test_tree(&dir, &before.head, "detached side effect");
        git_test(&dir, &["update-ref", &original_ref, &side_commit, &before.head]);

        before.restore(&dir).await.unwrap();

        assert_eq!(before, WorktreeSnapshot::capture(&dir).await.unwrap());
        assert_eq!(git_test_output(&dir, &["rev-parse", &original_ref]), before.head);
        assert_eq!(git_test_output(&dir, &["symbolic-ref", "--short", "HEAD"]), original);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn snapshot_restores_original_ref_changed_while_other_branch_is_active() {
        let dir = std::env::temp_dir().join(format!("remoter-question-other-head-ref-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_repo(&dir);
        git_test(&dir, &["branch", "second-ticket"]);
        let before = WorktreeSnapshot::capture(&dir).await.unwrap();
        let original = original_test_branch(&before);
        let original_ref = format!("refs/heads/{original}");
        let side_commit = commit_test_tree(&dir, &before.head, "other branch side effect");
        git_test(&dir, &["checkout", "-q", "second-ticket"]);
        git_test(&dir, &["update-ref", &original_ref, &side_commit, &before.head]);

        before.restore(&dir).await.unwrap();

        assert_eq!(before, WorktreeSnapshot::capture(&dir).await.unwrap());
        assert_eq!(git_test_output(&dir, &["rev-parse", &original_ref]), before.head);
        assert_eq!(
            git_test_output(&dir, &["rev-parse", "refs/heads/second-ticket"]),
            before.head
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn isolated_snapshot_rolls_back_direct_new_branch_without_checkout() {
        let dir = std::env::temp_dir().join(format!("remoter-question-direct-branch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_repo(&dir);
        let isolated = QuestionWorktree::create(&dir, &dir.join("workspace"), 1, 40)
            .await
            .unwrap();
        let before = WorktreeSnapshot::capture_isolated(&isolated.path).await.unwrap();

        git_test(&isolated.path, &["branch", "question-side-effect"]);
        git_test(&dir, &["branch", "parallel-ticket"]);
        let after = WorktreeSnapshot::capture_isolated(&isolated.path).await.unwrap();
        assert!(before.changed_since(&after));

        before.restore(&isolated.path).await.unwrap();

        assert_eq!(
            before,
            WorktreeSnapshot::capture_isolated(&isolated.path).await.unwrap()
        );
        for (cwd, branch, expected) in [
            (&isolated.path, "question-side-effect", false),
            (&dir, "question-side-effect", false),
            (&dir, "parallel-ticket", true),
        ] {
            let exists = std::process::Command::new("git")
                .current_dir(cwd)
                .args(["show-ref", "--verify", "--quiet"])
                .arg(format!("refs/heads/{branch}"))
                .status()
                .unwrap()
                .success();
            assert_eq!(exists, expected, "{branch} in {}", cwd.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn isolated_snapshot_rolls_back_direct_update_ref_without_checkout() {
        let dir = std::env::temp_dir().join(format!("remoter-question-direct-update-ref-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_repo(&dir);
        git_test(&dir, &["branch", "other-ticket"]);
        let isolated = QuestionWorktree::create(&dir, &dir.join("workspace"), 1, 40)
            .await
            .unwrap();
        let before = WorktreeSnapshot::capture_isolated(&isolated.path).await.unwrap();
        let third_v1 = commit_test_tree(&dir, &before.head, "third ticket v1");
        git_test(&dir, &["update-ref", "refs/heads/third-ticket", &third_v1]);
        let side_commit = commit_test_tree(&isolated.path, &before.head, "direct ref side effect");
        git_test(
            &isolated.path,
            &["update-ref", "refs/heads/other-ticket", &side_commit, &before.head],
        );
        let third_v2 = commit_test_tree(&dir, &third_v1, "third ticket v2");
        git_test(&dir, &["update-ref", "refs/heads/third-ticket", &third_v2, &third_v1]);

        let after = WorktreeSnapshot::capture_isolated(&isolated.path).await.unwrap();
        assert!(before.changed_since(&after));
        before.restore(&isolated.path).await.unwrap();

        assert_eq!(
            before,
            WorktreeSnapshot::capture_isolated(&isolated.path).await.unwrap()
        );
        assert_eq!(
            git_test_output(&isolated.path, &["rev-parse", "refs/heads/other-ticket"]),
            before.head
        );
        assert_eq!(
            git_test_output(&dir, &["rev-parse", "refs/heads/other-ticket"]),
            before.head
        );
        assert_eq!(
            git_test_output(&dir, &["rev-parse", "refs/heads/third-ticket"]),
            third_v2
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn test_context(api_url: &str, root: &Path, question: AgentQuestionDto) -> QuestionContext {
        let toml = format!(
            "api_url = \"{api_url}\"\nworkspace_root = \"{}\"\n[driver]\nkind = \"stub\"\n",
            root.display()
        );
        let config = Arc::new(Config::from_toml_str(&toml, Some("tok".to_string())).unwrap());
        let log_store = LogStore::new(&config.logs).unwrap();
        QuestionContext {
            client: RemoterClient::new(api_url, "tok", None),
            config,
            driver: Arc::new(crate::driver::stub::StubDriver::new(0, false)),
            trigger: QuestionTrigger {
                question,
                task: task_summary(7, "review"),
            },
            project: ProjectRepoConfig {
                project_id: 1,
                repo_url: "https://example.invalid/repo.git".to_string(),
                base_branch: None,
                staging_auto_start: false,
                reference_repos: Vec::new(),
            },
            port_block: None,
            image_locks: crate::image::ImageLocks::default(),
            cancel: CancellationToken::new(),
            log_store,
        }
    }

    async fn prepared_fork_session(
        root: &Path,
        current: AgentQuestionDto,
        source_run: AgentRunDto,
        history: Vec<AgentQuestionDto>,
        runs: serde_json::Value,
    ) -> Option<String> {
        let detail = serde_json::json!({
            "id":7,"projectId":1,"projectName":"p","featureId":1,"featureDescription":"f",
            "title":"seven","description":"d","taskStatus":"review"
        });
        let history = serde_json::to_value(history).unwrap();
        let (url, _) = spawn_backend(vec![
            (200, detail.to_string()),
            (200, history.to_string()),
            (200, runs.to_string()),
        ])
        .await;
        let started = StartedQuestion {
            run: run(current.run_id.unwrap(), QUESTION_RUN_KIND, None),
            question: current.clone(),
            source_run: Some(source_run),
        };
        let qc = test_context(&url, root, current);
        prepare_prompts(&qc, &started).await.unwrap().fork_session
    }

    #[tokio::test]
    async fn pr_questions_fork_implement_then_their_own_question_session() {
        let root = std::env::temp_dir().join(format!("remoter-question-source-transition-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let plan_qa = question_for_source(1, "succeeded", Some(11), 10);
        let mut first_pr = question_for_source(2, "running", Some(30), 20);
        let first_fork = prepared_fork_session(
            &root,
            first_pr.clone(),
            run(20, "implement", Some("implement-session")),
            vec![plan_qa.clone(), first_pr.clone()],
            serde_json::json!([
                run_json(30, "question", "running", None),
                run_json(20, "implement", "succeeded", Some("implement-session")),
                run_json(11, "question", "succeeded", Some("plan-qa-session")),
                run_json(10, "plan", "succeeded", Some("plan-session"))
            ]),
        )
        .await;
        assert_eq!(first_fork.as_deref(), Some("implement-session"));

        first_pr.status = "succeeded".to_string();
        let second_pr = question_for_source(3, "running", Some(31), 20);
        let second_fork = prepared_fork_session(
            &root,
            second_pr.clone(),
            run(20, "implement", Some("implement-session")),
            vec![plan_qa, first_pr, second_pr],
            serde_json::json!([
                run_json(31, "question", "running", None),
                run_json(30, "question", "succeeded", Some("first-pr-qa-session")),
                run_json(20, "implement", "succeeded", Some("implement-session")),
                run_json(11, "question", "succeeded", Some("plan-qa-session")),
                run_json(10, "plan", "succeeded", Some("plan-session"))
            ]),
        )
        .await;
        assert_eq!(second_fork.as_deref(), Some("first-pr-qa-session"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn replan_question_does_not_fork_previous_plan_question_session() {
        let root = std::env::temp_dir().join(format!("remoter-question-replan-source-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let old_plan_qa = question_for_source(1, "succeeded", Some(11), 10);
        let new_plan_question = question_for_source(2, "running", Some(30), 20);
        let fork = prepared_fork_session(
            &root,
            new_plan_question.clone(),
            run(20, "plan", Some("new-plan-session")),
            vec![old_plan_qa, new_plan_question],
            serde_json::json!([
                run_json(30, "question", "running", None),
                run_json(20, "plan", "succeeded", Some("new-plan-session")),
                run_json(11, "question", "succeeded", Some("old-plan-qa-session")),
                run_json(10, "plan", "succeeded", Some("old-plan-session"))
            ]),
        )
        .await;
        assert_eq!(fork.as_deref(), Some("new-plan-session"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[derive(Default)]
    struct CaptureDriver {
        spec: Mutex<Option<RunSpec>>,
    }

    #[async_trait::async_trait]
    impl AgentDriver for CaptureDriver {
        async fn run(&self, spec: RunSpec) -> Result<RunOutcome, RunFailure> {
            self.spec.lock().unwrap().replace(spec);
            Ok(RunOutcome {
                session_id: Some("question-fork".to_string()),
                text: "answer".to_string(),
                input_tokens: None,
                output_tokens: None,
                model: None,
                thinking: None,
            })
        }
    }

    #[derive(Default)]
    struct MutatingDriver {
        pending: bool,
        fail: bool,
        mutated: tokio::sync::Notify,
    }

    impl MutatingDriver {
        fn mutate(cwd: &Path) {
            std::fs::write(cwd.join("tracked.txt"), "question write\n").unwrap();
            std::fs::write(cwd.join("untracked.txt"), "question untracked\n").unwrap();
            std::fs::create_dir_all(cwd.join(".cache")).unwrap();
            std::fs::write(cwd.join(".cache/question.tmp"), "question ignored\n").unwrap();
            for args in [
                vec!["checkout", "-q", "-b", "question-side-effect"],
                vec!["add", "tracked.txt"],
                vec![
                    "-c",
                    "user.email=test@remoter",
                    "-c",
                    "user.name=test",
                    "commit",
                    "-qm",
                    "question commit",
                ],
            ] {
                let status = std::process::Command::new("git")
                    .current_dir(cwd)
                    .args(args)
                    .status()
                    .unwrap();
                assert!(status.success());
            }
        }
    }

    #[async_trait::async_trait]
    impl AgentDriver for MutatingDriver {
        async fn run(&self, spec: RunSpec) -> Result<RunOutcome, RunFailure> {
            Self::mutate(&spec.cwd);
            self.mutated.notify_one();
            if self.pending {
                std::future::pending::<()>().await;
            }
            if self.fail {
                return Err(RunFailure::new(
                    DriverError::Permanent("agent exploded".to_string()),
                    None,
                ));
            }
            Ok(RunOutcome {
                session_id: Some("question-fork".to_string()),
                text: "answer".to_string(),
                input_tokens: None,
                output_tokens: None,
                model: None,
                thinking: None,
            })
        }
    }

    struct PendingDriver;

    #[async_trait::async_trait]
    impl AgentDriver for PendingDriver {
        async fn run(&self, _spec: RunSpec) -> Result<RunOutcome, RunFailure> {
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    #[derive(Default)]
    struct GatedDriver {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl AgentDriver for GatedDriver {
        async fn run(&self, _spec: RunSpec) -> Result<RunOutcome, RunFailure> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(RunOutcome {
                session_id: Some("question-fork".to_string()),
                text: "answer from daemon A".to_string(),
                input_tokens: None,
                output_tokens: None,
                model: None,
                thinking: None,
            })
        }
    }

    #[tokio::test]
    async fn bwrap_question_run_uses_bwrap_exec_instead_of_host() {
        let root = std::env::temp_dir().join(format!("remoter-question-bwrap-exec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let worktree = workspace::worktree_dir(&root, 1, 7);
        init_repo(&worktree);
        let mut qc = test_context("http://127.0.0.1:9", &root, question(4, "pending", None));
        let toml = format!(
            "api_url = \"http://127.0.0.1:9\"\nworkspace_root = \"{}\"\n[execution]\nmode = \"bwrap\"\n[driver]\nkind = \"stub\"\n",
            root.display()
        );
        qc.config = Arc::new(Config::from_toml_str(&toml, Some("tok".to_string())).unwrap());
        let driver = Arc::new(CaptureDriver::default());
        qc.driver = driver.clone();
        let started = StartedQuestion {
            question: question(4, "running", Some(40)),
            run: run(40, QUESTION_RUN_KIND, None),
            source_run: None,
        };
        let prepared = PreparedPrompt {
            prompt: "question".to_string(),
            fallback_prompt: "fallback".to_string(),
            fork_session: None,
        };

        run_attempt(&qc, &started, &prepared, &worktree, &SessionLogger::noop())
            .await
            .unwrap();

        let spec = driver.spec.lock().unwrap().take().unwrap();
        assert!(matches!(&spec.exec, workspace::ExecEnv::Bwrap(_)), "{:?}", spec.exec);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn host_question_uses_the_same_kimi_home_as_main_runs() {
        let root = std::env::temp_dir().join(format!("remoter-question-kimi-home-{}", std::process::id()));
        let mut qc = test_context("http://127.0.0.1:9", &root, question(4, "pending", None));
        let toml = format!(
            "api_url = \"http://127.0.0.1:9\"\nworkspace_root = \"{}\"\n[execution]\nagent_home = \"{}\"\n[driver]\nkind = \"kimi-acp\"\nremoter_mcp_command = \"/opt/remoter-mcp\"\n",
            root.display(),
            root.join("daemon-home").display()
        );
        qc.config = Arc::new(Config::from_toml_str(&toml, Some("tok".to_string())).unwrap());

        let env = question_env(&qc);
        let expected_home = root.join("daemon-home/.kimi-code").to_string_lossy().into_owned();
        assert_eq!(
            env.iter().find(|(key, _)| key == "KIMI_CODE_HOME"),
            Some(&("KIMI_CODE_HOME".to_string(), expected_home))
        );
        assert_eq!(env, run::host_run_env(&qc.config, 7, None));
    }

    #[tokio::test]
    async fn default_base_diff_includes_committed_pr_changes() {
        let root = std::env::temp_dir().join(format!("remoter-question-default-base-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let worktree = workspace::worktree_dir(&root, 1, 7);
        init_repo(&worktree);
        let origin = root.join("origin.git");
        let git = |dir: &Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .current_dir(dir)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&root, &["init", "--bare", "-q", origin.to_str().unwrap()]);
        git(&worktree, &["remote", "add", "origin", origin.to_str().unwrap()]);
        git(&worktree, &["push", "-q", "origin", "HEAD:main"]);
        git(&worktree, &["remote", "set-head", "origin", "main"]);
        git(&worktree, &["checkout", "-q", "-b", "agent/task-7"]);
        std::fs::write(worktree.join("tracked.txt"), "committed after\n").unwrap();
        git(&worktree, &["add", "tracked.txt"]);
        git(
            &worktree,
            &[
                "-c",
                "user.email=test@remoter",
                "-c",
                "user.name=test",
                "commit",
                "-qm",
                "PR change",
            ],
        );
        assert!(workspace::diff(&worktree, "HEAD").await.unwrap().is_empty());

        let qc = test_context("http://127.0.0.1:9", &root, question(4, "pending", None));
        let detail: TaskDetail = serde_json::from_value(serde_json::json!({
            "id":7,"projectId":1,"projectName":"p","featureId":1,"featureDescription":"f",
            "title":"seven","description":"d","taskStatus":"review"
        }))
        .unwrap();
        let artifacts = current_artifacts(&qc, &detail, &[]).await;
        assert!(artifacts.diff.contains("tracked.txt"), "{}", artifacts.diff);
        assert!(artifacts.diff.contains("+committed after"), "{}", artifacts.diff);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn stub_question_finishes_without_side_effect_calls_or_worktree_changes() {
        let root = std::env::temp_dir().join(format!("remoter-question-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let worktree = workspace::worktree_dir(&root, 1, 7);
        init_repo(&worktree);
        let before = WorktreeSnapshot::capture(&worktree).await.unwrap();
        let current = question_json(4, "running", Some(40));
        let detail = serde_json::json!({
            "id":7,"projectId":1,"projectName":"p","featureId":1,"featureDescription":"f",
            "title":"seven","description":"d","taskStatus":"review","report":"implementation report"
        });
        let runs = serde_json::json!([
            run_json(40, "question", "running", None),
            run_json(10, "implement", "succeeded", Some("source-session"))
        ]);
        let (url, requests) = spawn_backend(vec![
            (200, current.to_string()),
            (200, runs.to_string()),
            (200, runs.to_string()),
            (200, detail.to_string()),
            (200, serde_json::json!([current]).to_string()),
            (200, runs.to_string()),
            (500, "{}".to_string()),
            (
                200,
                run_json(40, "question", "succeeded", Some("stub-question")).to_string(),
            ),
        ])
        .await;
        let mut pending = question(4, "pending", None);
        pending.source_run_id = Some(10);
        execute(test_context(&url, &root, pending)).await;

        assert_eq!(before, WorktreeSnapshot::capture(&worktree).await.unwrap());
        let calls = requests.lock().unwrap().clone();
        assert_eq!(calls.len(), 8, "{calls:?}");
        assert!(calls[0].starts_with("POST /api/v1/agent-questions/4/run "));
        assert_eq!(calls[1], "GET /api/v1/tasks/7/agent-runs HTTP/1.1");
        assert_eq!(calls[2], "GET /api/v1/tasks/7/agent-runs HTTP/1.1");
        assert!(calls[3].starts_with("GET /api/v1/tasks/7?include="));
        assert_eq!(calls[4], "GET /api/v1/tasks/7/agent-questions HTTP/1.1");
        assert_eq!(calls[5], "GET /api/v1/tasks/7/agent-runs HTTP/1.1");
        assert_eq!(calls[6], "PATCH /api/v1/agent-runs/40 HTTP/1.1");
        assert_eq!(calls[7], "PATCH /api/v1/agent-runs/40 HTTP/1.1");
        assert!(
            calls
                .iter()
                .all(|c| !c.contains("/status") && !c.contains("/comments") && !c.contains("forge"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    async fn assert_mutating_question_rolls_back(cancelled: bool, agent_fails: bool) {
        let mode = if cancelled {
            "cancel"
        } else if agent_fails {
            "failure"
        } else {
            "success"
        };
        let root = std::env::temp_dir().join(format!("remoter-question-rollback-{mode}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let worktree = workspace::worktree_dir(&root, 1, 7);
        init_repo(&worktree);
        std::fs::write(worktree.join(".gitignore"), ".cache/\n").unwrap();
        for args in [
            vec!["add", ".gitignore"],
            vec![
                "-c",
                "user.email=test@remoter",
                "-c",
                "user.name=test",
                "commit",
                "-qm",
                "ignore cache",
            ],
        ] {
            let status = std::process::Command::new("git")
                .current_dir(&worktree)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let before = WorktreeSnapshot::capture(&worktree).await.unwrap();
        let current = question_json(4, "running", Some(40));
        let detail = serde_json::json!({
            "id":7,"projectId":1,"projectName":"p","featureId":1,"featureDescription":"f",
            "title":"seven","description":"d","taskStatus":"review"
        });
        let runs = serde_json::json!([
            run_json(40, "question", "running", None),
            run_json(10, "implement", "succeeded", Some("source-session"))
        ]);
        let mut responses = vec![
            (200, current.to_string()),
            (200, runs.to_string()),
            (200, runs.to_string()),
            (200, detail.to_string()),
            (200, serde_json::json!([current]).to_string()),
            (200, runs.to_string()),
        ];
        if cancelled {
            responses.push((
                200,
                serde_json::json!([question_json(4, "cancel_requested", Some(40))]).to_string(),
            ));
        }
        responses.push((200, run_json(40, "question", "failed", None).to_string()));
        let (url, requests) = spawn_full_backend(responses).await;
        let driver = Arc::new(MutatingDriver {
            pending: cancelled,
            fail: agent_fails,
            mutated: tokio::sync::Notify::new(),
        });
        let mut qc = test_context(&url, &root, question(4, "pending", None));
        qc.driver = driver.clone();

        if cancelled {
            let cancel = qc.cancel.clone();
            let task = tokio::spawn(execute(qc));
            tokio::time::timeout(Duration::from_secs(5), driver.mutated.notified())
                .await
                .expect("question driver must mutate the worktree");
            cancel.cancel();
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("cancelled question must roll back and finish")
                .unwrap();
        } else {
            execute(qc).await;
        }

        let calls = requests.lock().unwrap().clone();
        assert_eq!(before, WorktreeSnapshot::capture(&worktree).await.unwrap(), "{calls:?}");
        let patch = calls.last().unwrap();
        assert!(patch.starts_with("PATCH /api/v1/agent-runs/40 "), "{patch}");
        let body = patch.split_once("\r\n\r\n").unwrap().1;
        let json: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(json["status"], "failed");
        if cancelled {
            assert!(body.contains("cancelled by user"), "{body}");
        } else {
            assert!(body.contains("changes were rolled back"), "{body}");
        }
        if agent_fails {
            assert!(body.contains("agent exploded"), "{body}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn successful_question_with_write_commit_and_branch_changes_is_failed_and_rolled_back() {
        assert_mutating_question_rolls_back(false, false).await;
    }

    #[tokio::test]
    async fn failed_question_rolls_back_without_hiding_agent_error() {
        assert_mutating_question_rolls_back(false, true).await;
    }

    #[tokio::test]
    async fn cancelled_question_rolls_back_write_commit_and_branch_changes() {
        assert_mutating_question_rolls_back(true, false).await;
    }

    async fn assert_terminal_patch_omits_source_session(cancel: bool) {
        let mode = if cancel { "cancel" } else { "timeout" };
        let root = std::env::temp_dir().join(format!("remoter-question-{mode}-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let worktree = workspace::worktree_dir(&root, 1, 7);
        init_repo(&worktree);
        let current = question_json(4, "running", Some(40));
        let detail = serde_json::json!({
            "id":7,"projectId":1,"projectName":"p","featureId":1,"featureDescription":"f",
            "title":"seven","description":"d","taskStatus":"review"
        });
        let runs = serde_json::json!([
            run_json(40, "question", "running", None),
            run_json(10, "implement", "succeeded", Some("source-session"))
        ]);
        let mut responses = vec![
            (200, current.to_string()),
            (200, runs.to_string()),
            (200, runs.to_string()),
            (200, detail.to_string()),
            (200, serde_json::json!([current]).to_string()),
            (200, runs.to_string()),
        ];
        if cancel {
            responses.push((
                200,
                serde_json::json!([question_json(4, "cancel_requested", Some(40))]).to_string(),
            ));
        }
        responses.push((200, run_json(40, "question", "failed", None).to_string()));
        let (url, requests) = spawn_full_backend(responses).await;
        let mut pending = question(4, "pending", None);
        pending.source_run_id = Some(10);
        let mut qc = test_context(&url, &root, pending);
        qc.driver = Arc::new(PendingDriver);
        if cancel {
            qc.cancel.cancel();
        } else {
            let toml = format!(
                "api_url = \"{url}\"\nworkspace_root = \"{}\"\nrun_timeout_minutes = 0\n[driver]\nkind = \"stub\"\n",
                root.display()
            );
            qc.config = Arc::new(Config::from_toml_str(&toml, Some("tok".to_string())).unwrap());
        }

        execute(qc).await;

        let calls = requests.lock().unwrap().clone();
        assert_eq!(calls.len(), if cancel { 8 } else { 7 }, "{calls:?}");
        let patch = calls.last().unwrap();
        assert!(patch.starts_with("PATCH /api/v1/agent-runs/40 "), "{patch}");
        let body = patch.split_once("\r\n\r\n").unwrap().1;
        let json: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(json["status"], "failed");
        assert!(json.get("sessionId").is_none(), "{json}");
        assert!(!body.contains("source-session"), "{body}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn cancelled_question_patch_omits_source_session_id() {
        assert_terminal_patch_omits_source_session(true).await;
    }

    #[tokio::test]
    async fn timed_out_question_patch_omits_source_session_id() {
        assert_terminal_patch_omits_source_session(false).await;
    }

    #[tokio::test]
    async fn other_daemon_start_failure_and_poll_do_not_finish_active_question_and_owner_succeeds() {
        let root_a = std::env::temp_dir().join(format!("remoter-question-daemon-a-{}", std::process::id()));
        let root_b = std::env::temp_dir().join(format!("remoter-question-daemon-b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root_a);
        let _ = std::fs::remove_dir_all(&root_b);
        init_repo(&workspace::worktree_dir(&root_a, 1, 7));
        let current = question_json(4, "running", Some(40));
        let runs = serde_json::json!([
            run_json(40, "question", "running", None),
            run_json(10, "implement", "succeeded", Some("source-session"))
        ]);
        let detail = serde_json::json!({
            "id":7,"projectId":1,"projectName":"p","featureId":1,"featureDescription":"f",
            "title":"seven","description":"d","taskStatus":"review"
        });
        let task = serde_json::json!([{
            "id":7,"projectId":1,"projectName":"p","featureId":1,"featureDescription":"f",
            "title":"seven","description":"d","taskStatus":"review","actionsTotal":0,
            "actionsCompleted":0,"timeSpent":0,"blocked":false
        }]);
        let (url, requests) = spawn_full_backend(vec![
            (200, current.to_string()),
            (200, runs.to_string()),
            (200, runs.to_string()),
            (200, detail.to_string()),
            (200, serde_json::json!([current]).to_string()),
            (200, runs.to_string()),
            (500, "{}".to_string()),
            (200, serde_json::json!([current]).to_string()),
            (200, "[]".to_string()),
            (200, "[]".to_string()),
            (200, task.to_string()),
            (200, serde_json::json!([current]).to_string()),
            (200, runs.to_string()),
            (
                200,
                run_json(40, "question", "succeeded", Some("question-fork")).to_string(),
            ),
        ])
        .await;
        let driver = Arc::new(GatedDriver::default());
        let mut qc_a = test_context(&url, &root_a, question(4, "pending", None));
        qc_a.driver = driver.clone();
        let config_a = qc_a.config.clone();
        let daemon_a = tokio::spawn(execute(qc_a));
        tokio::time::timeout(Duration::from_secs(5), driver.started.notified())
            .await
            .expect("daemon A must claim and start its driver");

        execute(test_context(&url, &root_b, question(4, "pending", None))).await;
        let daemon_b = test_context(&url, &root_b, question(4, "pending", None));
        assert!(!owns_question_run(&daemon_b.config, 4, 40));
        let poll = Questioner::new().poll(&daemon_b.client).await;
        assert_eq!(poll.running.len(), 1);
        reconcile_orphan(&daemon_b.client, &daemon_b.config, &poll.running[0]).await;
        let calls = requests.lock().unwrap().clone();
        assert_eq!(calls.len(), 13, "{calls:?}");
        assert!(calls[6].starts_with("POST /api/v1/agent-questions/4/run "), "{calls:?}");
        assert_eq!(
            calls[7].lines().next().unwrap(),
            "GET /api/v1/tasks/7/agent-questions HTTP/1.1"
        );
        assert!(calls.iter().all(|call| !call.starts_with("PATCH ")), "{calls:?}");

        driver.release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), daemon_a)
            .await
            .expect("daemon A must finish")
            .unwrap();
        let calls = requests.lock().unwrap().clone();
        assert_eq!(calls.len(), 14, "{calls:?}");
        let patch = calls.last().unwrap();
        assert!(patch.starts_with("PATCH /api/v1/agent-runs/40 "), "{patch}");
        let body: serde_json::Value = serde_json::from_str(patch.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["status"], "succeeded");
        assert_eq!(body["summary"], "answer from daemon A");
        assert!(!ownership_path(&config_a, 4).exists());
        let _ = std::fs::remove_dir_all(&root_a);
        let _ = std::fs::remove_dir_all(&root_b);
    }

    #[tokio::test]
    async fn committed_start_resolution_failure_finishes_recovered_run() {
        let root = std::env::temp_dir().join(format!("remoter-question-start-recovery-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let current = question_json(4, "running", Some(40));
        let runs = serde_json::json!([
            run_json(40, "question", "running", None),
            run_json(10, "implement", "succeeded", Some("source-session"))
        ]);
        let (url, requests) = spawn_backend(vec![
            (200, current.to_string()),
            (500, "{}".to_string()),
            (200, serde_json::json!([current]).to_string()),
            (200, runs.to_string()),
            (200, run_json(40, "question", "failed", None).to_string()),
        ])
        .await;
        let mut pending = question(4, "pending", None);
        pending.source_run_id = Some(10);
        execute(test_context(&url, &root, pending)).await;

        let calls = requests.lock().unwrap().clone();
        assert_eq!(calls.len(), 5, "{calls:?}");
        assert!(calls[0].starts_with("POST /api/v1/agent-questions/4/run "));
        assert_eq!(calls[1], "GET /api/v1/tasks/7/agent-runs HTTP/1.1");
        assert_eq!(calls[2], "GET /api/v1/tasks/7/agent-questions HTTP/1.1");
        assert_eq!(calls[3], "GET /api/v1/tasks/7/agent-runs HTTP/1.1");
        assert_eq!(calls[4], "PATCH /api/v1/agent-runs/40 HTTP/1.1");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn committed_start_is_recovered_after_restart_when_initial_recovery_fails() {
        let root = std::env::temp_dir().join(format!("remoter-question-start-repoll-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let current = question_json(4, "running", Some(40));
        let task = serde_json::json!([{
            "id":7,"projectId":1,"projectName":"p","featureId":1,"featureDescription":"f",
            "title":"seven","description":"d","taskStatus":"review","actionsTotal":0,
            "actionsCompleted":0,"timeSpent":0,"blocked":false
        }]);
        let running_runs = serde_json::json!([run_json(40, "question", "running", None)]);
        let (url, requests) = spawn_backend(vec![
            (200, current.to_string()),
            (500, "{}".to_string()),
            (500, "{}".to_string()),
            (200, "[]".to_string()),
            (200, "[]".to_string()),
            (200, task.to_string()),
            (200, serde_json::json!([current]).to_string()),
            (200, running_runs.to_string()),
            (200, run_json(40, "question", "failed", None).to_string()),
        ])
        .await;
        let mut pending = question(4, "pending", None);
        pending.source_run_id = Some(10);
        execute(test_context(&url, &root, pending)).await;

        let restarted = test_context(&url, &root, question(4, "pending", None));
        let client = restarted.client.clone();
        let poll = Questioner::new().poll(&client).await;
        assert!(poll.pending.is_empty());
        assert_eq!(poll.running.len(), 1);
        assert_eq!(poll.running[0].run_id, Some(40));
        reconcile_orphan(&client, &restarted.config, &poll.running[0]).await;

        let calls = requests.lock().unwrap().clone();
        assert_eq!(calls.len(), 9, "{calls:?}");
        assert!(calls[0].starts_with("POST /api/v1/agent-questions/4/run "));
        assert_eq!(calls[1], "GET /api/v1/tasks/7/agent-runs HTTP/1.1");
        assert_eq!(calls[2], "GET /api/v1/tasks/7/agent-questions HTTP/1.1");
        assert!(calls[3].starts_with("GET /api/v1/agent-questions?assignee=me&status=pending "));
        assert!(calls[4].starts_with("GET /api/v1/agent-questions?assignee=me&status=cancel_requested "));
        assert_eq!(calls[6], "GET /api/v1/tasks/7/agent-questions HTTP/1.1");
        assert_eq!(calls[7], "GET /api/v1/tasks/7/agent-runs HTTP/1.1");
        assert!(calls[8].starts_with("PATCH /api/v1/agent-runs/40 HTTP/1.1"));
        assert!(calls.iter().all(|call| !call.contains("status=running")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn snapshot_detects_ignored_file_creation_and_modification() {
        let dir = std::env::temp_dir().join(format!("remoter-question-ignored-snapshot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_repo(&dir);
        std::fs::write(dir.join(".gitignore"), ".cache/\n").unwrap();
        for args in [
            vec!["add", ".gitignore"],
            vec![
                "-c",
                "user.email=test@remoter",
                "-c",
                "user.name=test",
                "commit",
                "-qm",
                "ignore cache",
            ],
        ] {
            let status = std::process::Command::new("git")
                .current_dir(&dir)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let before = WorktreeSnapshot::capture(&dir).await.unwrap();
        std::fs::create_dir(dir.join(".cache")).unwrap();
        std::fs::write(dir.join(".cache/answer.tmp"), "created\n").unwrap();
        let created = WorktreeSnapshot::capture(&dir).await.unwrap();
        assert_ne!(before, created);
        std::fs::write(dir.join(".cache/answer.tmp"), "modified\n").unwrap();
        assert_ne!(created, WorktreeSnapshot::capture(&dir).await.unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn snapshot_restores_untracked_modes_and_secures_backup() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("remoter-question-file-modes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_repo(&dir);
        std::fs::write(dir.join(".gitignore"), ".cache/\n").unwrap();
        for args in [
            vec!["add", ".gitignore"],
            vec![
                "-c",
                "user.email=test@remoter",
                "-c",
                "user.name=test",
                "commit",
                "-qm",
                "ignore cache",
            ],
        ] {
            let status = std::process::Command::new("git")
                .current_dir(&dir)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let untracked = dir.join("untracked.txt");
        let ignored = dir.join(".cache/secret.tmp");
        std::fs::write(&untracked, "untracked\n").unwrap();
        std::fs::create_dir(dir.join(".cache")).unwrap();
        std::fs::write(&ignored, "secret\n").unwrap();
        std::fs::set_permissions(&untracked, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&ignored, std::fs::Permissions::from_mode(0o755)).unwrap();
        let before = WorktreeSnapshot::capture(&dir).await.unwrap();

        assert_eq!(
            std::fs::metadata(&before.backup.path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for entry in std::fs::read_dir(&before.backup.path).unwrap() {
            assert_eq!(entry.unwrap().metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }

        std::fs::set_permissions(&untracked, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&ignored, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_ne!(before, WorktreeSnapshot::capture(&dir).await.unwrap());

        before.restore(&dir).await.unwrap();

        assert_eq!(
            std::fs::metadata(&untracked).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::metadata(&ignored).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read(&untracked).unwrap(), b"untracked\n");
        assert_eq!(std::fs::read(&ignored).unwrap(), b"secret\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn duplicate_question_start_conflict_does_not_run_driver_or_finish_run() {
        let root = std::env::temp_dir().join(format!("remoter-question-duplicate-{}", std::process::id()));
        let (url, requests) = spawn_backend(vec![(409, "{}".to_string())]).await;
        execute(test_context(&url, &root, question(4, "pending", None))).await;
        let calls = requests.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].starts_with("POST /api/v1/agent-questions/4/run "));
        let _ = std::fs::remove_dir_all(&root);
    }
}
