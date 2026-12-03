//! Typed HTTP client of the Remoter backend (mirrors the mcp-server client's
//! shape, extended with the agent-run endpoints). Holds only a base URL and the
//! agent token — no DB credentials (spec §2.2).

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// API call failure. `status` is `None` for transport-level errors (connect,
/// timeout, body decode) — those are always transient.
#[derive(Debug)]
pub struct ClientError {
    pub status: Option<reqwest::StatusCode>,
    pub message: String,
}

impl ClientError {
    fn transport(e: reqwest::Error) -> Self {
        Self {
            status: e.status(),
            message: e.to_string(),
        }
    }

    /// The claim race outcome (spec §5.3): someone else moved the ticket first.
    pub fn is_conflict(&self) -> bool {
        self.status == Some(reqwest::StatusCode::CONFLICT)
    }

    /// 403 — e.g. a rollback write rejected because a human moved the ticket to
    /// a state the agent transition set doesn't cover (spec §3.2/§5.7).
    pub fn is_forbidden(&self) -> bool {
        self.status == Some(reqwest::StatusCode::FORBIDDEN)
    }

    /// Transient per spec §5.7: transport errors, 429, 5xx.
    pub fn is_transient(&self) -> bool {
        match self.status {
            None => true,
            Some(s) => s == reqwest::StatusCode::TOO_MANY_REQUESTS || s.is_server_error(),
        }
    }
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(s) => write!(f, "HTTP {s}: {}", self.message),
            None => write!(f, "{}", self.message),
        }
    }
}

impl std::error::Error for ClientError {}

/// A workspace the caller belongs to, as returned by `GET /auth/me`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceMembership {
    pub id: i32,
    pub name: String,
    pub role: String,
}

/// The caller's identity from `GET /auth/me`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WhoAmI {
    pub id: i32,
    pub name: String,
    pub kind: String,
    pub workspaces: Vec<WorkspaceMembership>,
}

/// One reference repo of a project (`project_reference_repos` row,
/// docs/specs/cross-repo-projects.md): a dependent repository the daemon
/// mounts read-only into every ticket worktree as `.refs/<mount_name>`.
/// Embedded in `ProjectDto` (snake_case, like the rest of the `Project`
/// entity). NULL `base_branch` = the remote's default branch.
#[derive(Debug, Clone, Deserialize)]
pub struct ReferenceRepoDto {
    pub repo_url: String,
    #[serde(default)]
    pub base_branch: Option<String>,
    pub mount_name: String,
}

/// A project row from `GET /projects` (snake_case — the backend serializes the
/// `Project` entity as-is). Only the fields the daemon needs; the rest are
/// ignored by serde.
#[derive(Debug, Clone, Deserialize)]
pub struct ProjectDto {
    pub id: i32,
    pub repo_url: Option<String>,
    pub base_branch: Option<String>,
    #[serde(default)]
    pub staging_auto_start: bool,
    /// Absent on backends older than the reference-repos rollout — serde
    /// default keeps the daemon working against them (additive deploy).
    #[serde(default)]
    pub reference_repos: Vec<ReferenceRepoDto>,
}

/// A validated reference repo (the daemon's domain view of
/// [`ReferenceRepoDto`]) — entries with a blank `repo_url`/`mount_name` are
/// dropped at the DTO boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceRepo {
    pub repo_url: String,
    /// `None` = remote default branch (HEAD).
    pub base_branch: Option<String>,
    pub mount_name: String,
}

/// The daemon's view of one agent-managed project's repo config (spec §4.4),
/// fetched over the API each poll cycle. Executability = non-NULL `repo_url`.
#[derive(Debug, Clone)]
pub struct ProjectRepoConfig {
    pub project_id: i32,
    pub repo_url: String,
    /// `None` = remote default branch (HEAD).
    pub base_branch: Option<String>,
    pub staging_auto_start: bool,
    /// Reference repos mounted read-only into every ticket worktree
    /// (docs/specs/cross-repo-projects.md).
    pub reference_repos: Vec<ReferenceRepo>,
}

impl ProjectRepoConfig {
    /// `None` when the project is not agent-managed (no `repo_url`). A blank
    /// `repo_url` is treated as missing too — the backend normalizes blank to
    /// NULL on write, this keeps the invariant local to the daemon as well.
    pub fn from_dto(dto: ProjectDto) -> Option<Self> {
        let reference_repos = dto
            .reference_repos
            .into_iter()
            .filter(|r| !r.repo_url.trim().is_empty() && !r.mount_name.trim().is_empty())
            .map(|r| ReferenceRepo {
                repo_url: r.repo_url,
                base_branch: r.base_branch,
                mount_name: r.mount_name,
            })
            .collect();
        dto.repo_url.filter(|u| !u.trim().is_empty()).map(|repo_url| Self {
            project_id: dto.id,
            repo_url,
            base_branch: dto.base_branch,
            staging_auto_start: dto.staging_auto_start,
            reference_repos,
        })
    }
}

/// Resolve one project's repo config over the API (cross-project supervised
/// children live in a different project than the running ticket). `None` when
/// the project is not agent-managed on this daemon or the fetch failed — the
/// caller decides how to degrade (a failed fetch must never fail a run).
pub async fn project_repo_config(client: &RemoterClient, project_id: i32) -> Option<ProjectRepoConfig> {
    match client.projects().await {
        Ok(ps) => ps
            .into_iter()
            .find(|p| p.id == project_id)
            .and_then(ProjectRepoConfig::from_dto),
        Err(e) => {
            tracing::warn!(project_id, error = %e, "could not list projects");
            None
        }
    }
}

/// The gated forge-config payload from `GET /projects/{id}/forge-config`
/// (camelCase, spec §4.4) — the only API response carrying the raw forge token.
/// All-null `forge_kind` = no forge configured; the daemon skips push/PR.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgeConfigDto {
    pub forge_kind: Option<String>,
    pub forge_api_url: Option<String>,
    pub forge_token: Option<String>,
}

/// A task card from `GET /tasks?assignee=me` (camelCase DTO).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSummary {
    pub id: i32,
    pub project_id: i32,
    pub project_name: String,
    pub feature_id: i32,
    pub feature_description: String,
    pub title: String,
    pub description: String,
    pub task_status: String,
    /// snake_case `TaskPriority` token (`low`/`medium`/`high`/`critical`);
    /// `None` only when talking to an older backend.
    #[serde(default)]
    pub task_priority: Option<String>,
    pub actions_total: i32,
    pub actions_completed: i32,
    pub time_spent: i64,
    #[serde(default)]
    pub blocked: bool,
    /// A human asked for an agent review of this ticket while it sits in
    /// `review` (#142). The review poll loop triggers a `review` run on it;
    /// starting the run clears the flag server-side. Absent on older backends.
    #[serde(default)]
    pub agent_review_requested: bool,
    /// The business goal the task is linked to (`goalId`). Additive field —
    /// absent on backends older than the goals rollout (remoter#199).
    #[serde(default)]
    pub goal_id: Option<i32>,
}

/// One action inside `TaskDetail`; extra fields are ignored.
#[derive(Debug, Clone, Deserialize)]
pub struct ActionItem {
    pub id: i32,
    pub description: String,
    pub status: String,
    #[serde(default)]
    pub rejection_reason: Option<String>,
}

/// One entry of the ticket thread (`task_comments` row, snake_case entity
/// JSON). Embedded in `TaskDetail` when `comments` is included.
#[derive(Debug, Clone, Deserialize)]
pub struct CommentDto {
    pub id: i32,
    pub task_id: i32,
    pub author_id: i32,
    pub body: String,
    /// RFC 3339 timestamp, kept opaque (the daemon never parses it).
    pub created_at: String,
}

/// One attachment of the task (camelCase DTO, docs/specs/attachments.md).
/// Embedded in `TaskDetail` when `attachments` is included; only the fields
/// the prompt needs — the rest are ignored by serde.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentDto {
    pub id: i32,
    pub file_name: String,
    pub content_type: String,
    pub size_bytes: i64,
}

/// One task-to-task link as the backend serializes it (camelCase DTO —
/// `TaskLinkRef` in `domain/entities/task_link.rs`, not the `task_links`
/// entity). Embedded in `TaskDetail` when `links` is included; only the fields
/// the daemon needs — the rest are ignored by serde.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkDto {
    pub relation: String,
    pub task_id: i32,
    pub created_by: Option<i32>,
}

/// A task question with its answer options (`include=questions`; entity JSON
/// is snake_case). `status` is `"open" | "answered"`; the answer shows up as
/// `selected` options and/or `answer_text`.
#[derive(Debug, Clone, Deserialize)]
pub struct TaskQuestionDto {
    pub id: i32,
    pub body: String,
    pub multiple: bool,
    pub status: String,
    pub answer_text: Option<String>,
    #[serde(default)]
    pub options: Vec<TaskQuestionOptionDto>,
}

/// One answer option of a task question (entity JSON, snake_case).
#[derive(Debug, Clone, Deserialize)]
pub struct TaskQuestionOptionDto {
    pub body: String,
    pub selected: bool,
}

/// Serde default for bool fields that must stay `true` when an older backend
/// does not send them yet (additive deploys).
fn default_true() -> bool {
    true
}

/// `GET /tasks/{id}?include=actions,runs,comments,attachments,links,questions`
/// — the full prompt context in one call (spec §4.3/§5.6). `runs`/`comments`/
/// `attachments`/`links`/`questions` are absent unless the backend was asked
/// for them (this client always asks).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDetail {
    pub id: i32,
    pub project_id: i32,
    pub project_name: String,
    pub feature_id: i32,
    pub feature_description: String,
    pub title: String,
    pub description: String,
    pub task_status: String,
    #[serde(default)]
    pub task_priority: Option<String>,
    /// Unfinished `blocked_by` blockers exist (TaskDetail flattens the
    /// backend's TaskSummary, which carries `blocked`).
    #[serde(default)]
    pub blocked: bool,
    pub assignee_id: Option<i32>,
    pub assignee_name: Option<String>,
    #[serde(default)]
    pub actions: Vec<ActionItem>,
    #[serde(default)]
    pub runs: Option<Vec<AgentRunDto>>,
    #[serde(default)]
    pub comments: Option<Vec<CommentDto>>,
    #[serde(default)]
    pub attachments: Option<Vec<AttachmentDto>>,
    #[serde(default)]
    pub links: Option<Vec<LinkDto>>,
    /// The ticket's open/answered questions with options and answers
    /// (entity JSON, snake_case); feeds the prompt's "## Open questions"
    /// section (spec §5.6).
    #[serde(default)]
    pub questions: Option<Vec<TaskQuestionDto>>,
    /// The task's implementation report body (`task_outcomes` kind=report);
    /// absent until the dev-agent writes it via `set_task_report`. The
    /// post-finish report check reads this (spec §5.6).
    #[serde(default)]
    pub report: Option<String>,
    /// The supervisor's review body (`task_outcomes` kind=review); absent until
    /// a parent-scoped supervisor writes it via `set_task_review` (#116). The
    /// supervision loop reads the verdict after a supervise run (#115).
    #[serde(default)]
    pub review: Option<String>,
    /// The review outcome row's id (`reviewOutcomeId`) — present whenever a
    /// review was written, even with an empty body.
    #[serde(default)]
    pub review_outcome_id: Option<i32>,
    /// When the current review verdict was written (`reviewOutcomeUpdatedAt`).
    /// The supervise run only acts on verdicts written during the run itself;
    /// an older timestamp means the verdict belongs to a previous review
    /// cycle and must not be re-applied (review #110).
    #[serde(default)]
    pub review_outcome_updated_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The review verdict token (`approve`/`changes_requested`), same row.
    #[serde(default)]
    pub review_verdict: Option<String>,
    /// When the task entered `completed` (`completedAt`); the supervision
    /// loop fingerprints the children-completed cycle with it so the final
    /// integration trigger re-arms once a child leaves `completed`.
    #[serde(default)]
    pub completed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Supervision toggle (`supervisionEnabled`): `false` on a parent ticket
    /// turns the whole supervision subtree off — no child kickoff, no
    /// supervise runs, no branch stacking. Absent on backends older than the
    /// flag; default `true` keeps current behavior (additive deploy).
    #[serde(default = "default_true")]
    pub supervision_enabled: bool,
    /// The business goal the task is linked to (`goalId`). Additive field —
    /// absent on backends older than the goals rollout (remoter#199).
    #[serde(default)]
    pub goal_id: Option<i32>,
}

/// An `agent_runs` row as the backend serializes it (entity = snake_case).
#[derive(Debug, Clone, Deserialize)]
pub struct AgentRunDto {
    pub id: i32,
    pub task_id: i32,
    pub agent_user_id: i32,
    pub kind: String,
    pub status: String,
    pub session_id: Option<String>,
    pub branch: Option<String>,
    pub plan: Option<String>,
    pub summary: Option<String>,
    pub error: Option<String>,
    /// The draft PR/MR opened for the branch (spec §4.4); `None` when the
    /// project has no forge configured or push/PR failed.
    pub pr_url: Option<String>,
    /// Why push/PR failed on an otherwise successful run (spec §4.4);
    /// `None` when there was no failure.
    pub pr_error: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub attempt: i16,
    /// Live phase of a running run (#154: `active`/`stalled`/`cancelling`/
    /// `retrying`); absent on backends older than the column.
    #[serde(default)]
    pub phase: Option<String>,
    /// When the run row was opened (`created_at` — the entity serializes
    /// snake_case). The supervise run anchors its verdict freshness check on
    /// it.
    #[serde(default)]
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// One user question for the agent (`agent_questions`, camelCase API DTO).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentQuestionDto {
    pub id: i32,
    pub task_id: i32,
    pub body: String,
    pub status: String,
    #[serde(default)]
    pub answer: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub run_id: Option<i32>,
    #[serde(default)]
    pub source_run_id: Option<i32>,
    #[serde(default)]
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// The server-side result of atomically starting a question. `run` and
/// `source_run` are resolved from the run history when the endpoint returns
/// only the updated question row.
#[derive(Debug, Clone)]
pub struct StartedQuestion {
    pub question: AgentQuestionDto,
    pub run: AgentRunDto,
    pub source_run: Option<AgentRunDto>,
}

/// `PATCH /agent-runs/{id}` body (camelCase, mirrors the backend's `FinishRun`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FinishRunBody {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
}

impl FinishRunBody {
    pub fn succeeded() -> Self {
        Self {
            status: "succeeded",
            session_id: None,
            branch: None,
            plan: None,
            summary: None,
            error: None,
            pr_url: None,
            pr_error: None,
            input_tokens: None,
            output_tokens: None,
            model: None,
            thinking: None,
        }
    }

    pub fn failed(error: String) -> Self {
        Self {
            status: "failed",
            session_id: None,
            branch: None,
            plan: None,
            summary: None,
            error: Some(error),
            pr_url: None,
            pr_error: None,
            input_tokens: None,
            output_tokens: None,
            model: None,
            thinking: None,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticFinding {
    #[serde(default)]
    pub id: Option<i32>,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub resolution: Option<String>,
    #[serde(default)]
    pub source_excerpt: Option<String>,
    #[serde(default)]
    pub source_task_id: Option<i32>,
    #[serde(default)]
    pub source_run_id: Option<i32>,
    #[serde(default)]
    pub evidence: serde_json::Value,
    #[serde(default)]
    pub occurrences: u64,
    #[serde(default)]
    pub remediation_round: u32,
    #[serde(default)]
    pub analysis_pending: bool,
    #[serde(default)]
    pub analysis_error: Option<String>,
    #[serde(default)]
    pub actions: Vec<DiagnosticAction>,
}

fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticAction {
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub finding_id: Option<i32>,
    #[serde(default)]
    pub action_key: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub round: u32,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default, alias = "approvedWritablePaths", deserialize_with = "null_default")]
    pub writable_paths: Vec<String>,
    #[serde(default, alias = "approvedTimeoutSecs")]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub approved_objective: Option<String>,
    #[serde(default)]
    pub approved_risk: Option<String>,
    #[serde(default)]
    pub blocked_reason: Option<String>,
    #[serde(default)]
    pub current_attempt_id: Option<i32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticAttempt {
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub action_id: i32,
    #[serde(default)]
    pub attempt: u32,
    #[serde(default)]
    pub claim_token: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimedDiagnosticAction {
    pub action: Option<DiagnosticAction>,
    pub attempt: Option<DiagnosticAttempt>,
    #[serde(default)]
    pub claim_token: Option<String>,
    #[serde(default)]
    pub blocked_reason: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorControls {
    #[serde(default)]
    pub analysis_reset_generation: u64,
    #[serde(default)]
    pub write_reset_generation: u64,
    #[serde(default)]
    pub pending_writes: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorStatusUpdate {
    pub budget_day: chrono::NaiveDate,
    pub triage_tokens_used: u64,
    pub triage_token_limit: u64,
    pub analysis_tokens_used: u64,
    pub analysis_token_limit: u64,
    pub remediation_tokens_used: u64,
    pub remediation_token_limit: u64,
    pub write_rounds_used: u64,
    pub write_round_limit: u64,
    pub pending_analysis: usize,
    pub pending_writes: usize,
    pub analysis_circuit: String,
    pub write_circuit: String,
    pub blocked_reason: Option<String>,
    pub last_error: Option<String>,
    pub cooldown_until: Option<chrono::DateTime<chrono::Utc>>,
    pub analysis_reset_applied: u64,
    pub write_reset_applied: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorStatus {
    pub analysis_circuit: String,
}

pub fn doctor_budget_usage(used: u64, limit: u64) -> (u64, u64) {
    if limit == 0 { (1, 1) } else { (used, limit) }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticAttemptProgress {
    pub claim_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub transcript: Vec<serde_json::Value>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticAttemptFinish {
    pub claim_token: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub transcript: Vec<serde_json::Value>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_evidence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_error: Option<String>,
}

#[derive(Clone)]
pub struct RemoterClient {
    http: reqwest::Client,
    base_url: String,
    token: String,
    /// If set, every request carries `X-Workspace-Id` to scope calls to one workspace.
    workspace_id: Option<i32>,
}

impl RemoterClient {
    pub fn new(base_url: &str, token: &str, workspace_id: Option<i32>) -> Self {
        Self {
            // nginx closes idle keep-alive connections after ~75s, and the
            // infrequent loops (housekeeping, PR sync) run minutes apart — a
            // pooled connection that outlives the server's timeout gets reused
            // and fails mid-send ("error sending request"). Drop pool entries
            // well before that and bound connect/total time.
            http: reqwest::Client::builder()
                .pool_idle_timeout(Duration::from_secs(30))
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(60))
                .build()
                .expect("reqwest client builder"),
            base_url: base_url.trim_end_matches('/').to_string(),
            token: token.to_string(),
            workspace_id,
        }
    }

    /// Attaches the bearer token and the optional workspace header to a request builder.
    fn auth_request(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut builder = builder.bearer_auth(&self.token);
        if let Some(id) = self.workspace_id {
            builder = builder.header("X-Workspace-Id", id);
        }
        builder
    }

    /// Startup token validation (spec §5.1): `GET /auth/me`.
    pub async fn whoami(&self) -> Result<WhoAmI, ClientError> {
        self.get("/api/v1/auth/me").await
    }

    /// `GET /tasks?assignee=me[&status=…]` — tasks assigned to this agent.
    pub async fn my_tasks(&self, status: Option<&str>) -> Result<Vec<TaskSummary>, ClientError> {
        let mut url = format!("{}/api/v1/tasks?assignee=me", self.base_url);
        if let Some(s) = status {
            url.push_str(&format!("&status={s}"));
        }
        self.get(&url).await
    }

    /// `GET /projects` — all projects; the daemon filters to agent-managed
    /// ones (non-NULL `repo_url`) itself (spec §4.4/§5.1).
    pub async fn projects(&self) -> Result<Vec<ProjectDto>, ClientError> {
        self.get(&format!("{}/api/v1/projects", self.base_url)).await
    }

    /// `GET /projects/{id}/goals` — the project's business goals (archived
    /// goals are excluded by the backend). Forwarded as raw JSON: the goal
    /// read-model is owned by the backend (remoter docs/specs/business-goals.md).
    pub async fn list_goals(&self, project_id: i32) -> Result<serde_json::Value, ClientError> {
        self.get(&format!("{}/api/v1/projects/{project_id}/goals", self.base_url))
            .await
    }

    /// `PATCH /tasks/{id}/set-goal` — link the task to a business goal
    /// (`Some`) or unlink it (`None` → `"goalId": null`). The backend
    /// validates that the goal belongs to the task's project (404 on an
    /// unknown goal).
    pub async fn set_task_goal(&self, task_id: i32, goal_id: Option<i32>) -> Result<(), ClientError> {
        let resp = self
            .auth_request(
                self.http
                    .patch(format!("{}/api/v1/tasks/{task_id}/set-goal", self.base_url)),
            )
            .json(&serde_json::json!({ "goalId": goal_id }))
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode_unit(resp).await
    }

    /// `GET /projects/{id}/forge-config` — the gated forge payload incl. the
    /// raw token (spec §4.4). Fetched lazily, once per successful implement
    /// run, never per poll.
    pub async fn forge_config(&self, project_id: i32) -> Result<ForgeConfigDto, ClientError> {
        self.get(&format!("{}/api/v1/projects/{project_id}/forge-config", self.base_url))
            .await
    }

    /// The shared HTTP client — forge API calls (spec §4.4) authenticate with
    /// the project's forge token, not the daemon's backend token.
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// `GET /tasks/{id}?include=actions,runs,comments,attachments,links,questions`
    /// — the full prompt context in one call (spec §5.6).
    pub async fn task_detail(&self, task_id: i32) -> Result<TaskDetail, ClientError> {
        self.get(&format!(
            "{}/api/v1/tasks/{task_id}?include=actions,runs,comments,attachments,links,questions",
            self.base_url
        ))
        .await
    }

    /// The backend base URL — `build_prompt` builds stable attachment download
    /// links from it (they never expire; only the 302 target is presigned).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// `POST /tasks/{id}/comments` — append a daemon note to the ticket thread
    /// (spec §5.6). Best-effort: callers log failures, never fail the run.
    pub async fn add_comment(&self, task_id: i32, body: &str) -> Result<(), ClientError> {
        let resp = self
            .auth_request(
                self.http
                    .post(format!("{}/api/v1/tasks/{task_id}/comments", self.base_url)),
            )
            .json(&serde_json::json!({ "body": body }))
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode_unit(resp).await
    }

    /// `POST /actions/{id}/reject` — reject an action with a reason.
    pub async fn reject_action(&self, action_id: i32, reason: &str) -> Result<serde_json::Value, ClientError> {
        let resp = self
            .auth_request(
                self.http
                    .post(format!("{}/api/v1/actions/{action_id}/reject", self.base_url)),
            )
            .json(&serde_json::json!({ "reason": reason }))
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode(resp).await
    }

    /// `PATCH /tasks/{id}/status`. A 409 here is the claim-race loss (spec §5.3).
    pub async fn set_task_status(&self, task_id: i32, status: &str) -> Result<(), ClientError> {
        let resp = self
            .auth_request(
                self.http
                    .patch(format!("{}/api/v1/tasks/{task_id}/status", self.base_url)),
            )
            .json(&serde_json::json!({ "taskStatus": status }))
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode_unit(resp).await
    }

    /// `POST /tasks/{id}/assign` — set the assignee. The supervision loop
    /// uses this to staff an unassigned child ticket with this daemon's agent
    /// before kicking it off (parent-scoped rights, spec §4.3).
    pub async fn assign_task(&self, task_id: i32, assignee_id: i32) -> Result<(), ClientError> {
        let resp = self
            .auth_request(
                self.http
                    .post(format!("{}/api/v1/tasks/{task_id}/assign", self.base_url)),
            )
            .json(&serde_json::json!({ "assigneeId": assignee_id }))
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode_unit(resp).await
    }

    /// `POST /tasks/{id}/agent-runs { kind }` → the new (running) run row.
    pub async fn start_run(&self, task_id: i32, kind: &str) -> Result<AgentRunDto, ClientError> {
        let resp = self
            .auth_request(
                self.http
                    .post(format!("{}/api/v1/tasks/{task_id}/agent-runs", self.base_url)),
            )
            .json(&serde_json::json!({ "kind": kind }))
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode(resp).await
    }

    /// `PATCH /agent-runs/{id}` — finish a run with its outcome.
    pub async fn finish_run(&self, run_id: i32, body: &FinishRunBody) -> Result<AgentRunDto, ClientError> {
        let resp = self
            .auth_request(self.http.patch(format!("{}/api/v1/agent-runs/{run_id}", self.base_url)))
            .json(body)
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode(resp).await
    }

    /// `PATCH /agent-runs/{id}/phase` — set the live phase of a running run
    /// (#154: `active` / `stalled` / `cancelling` / `retrying`), or clear it
    /// (`None` → NULL) when the run returns to plain running. Finishing the
    /// run clears the phase server-side, so callers need not clear before
    /// `finish_run`. Best-effort: callers log failures, never fail the run.
    pub async fn set_run_phase(&self, run_id: i32, phase: Option<&str>) -> Result<(), ClientError> {
        let resp = self
            .auth_request(
                self.http
                    .patch(format!("{}/api/v1/agent-runs/{run_id}/phase", self.base_url)),
            )
            .json(&serde_json::json!({ "phase": phase }))
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode_unit(resp).await
    }

    /// `POST /agent-logs` — ship a batch of log lines (daemon + ACP
    /// conversation, ticket: agent logs in the Users tab). Best-effort:
    /// callers log failures and drop the batch.
    pub async fn post_agent_logs(&self, entries: &[crate::logs::LogLine]) -> Result<(), ClientError> {
        let resp = self
            .auth_request(self.http.post(format!("{}/api/v1/agent-logs", self.base_url)))
            .json(&serde_json::json!({ "entries": entries }))
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode_unit(resp).await
    }

    /// `GET /tasks/{id}/agent-runs` — run history, newest first.
    pub async fn list_runs(&self, task_id: i32) -> Result<Vec<AgentRunDto>, ClientError> {
        self.get(&format!("{}/api/v1/tasks/{task_id}/agent-runs", self.base_url))
            .await
    }

    pub async fn create_diagnostic_task(
        &self,
        action: &DiagnosticAction,
        finding: Option<&DiagnosticFinding>,
    ) -> Result<i32, ClientError> {
        let source_task_id = action
            .payload
            .get("sourceTaskId")
            .and_then(serde_json::Value::as_i64)
            .or_else(|| finding.and_then(|finding| finding.source_task_id.map(i64::from)))
            .ok_or_else(|| ClientError {
                status: None,
                message: "createTask has no source task context".to_string(),
            })?;
        let feature_id = match action.payload.get("featureId").and_then(serde_json::Value::as_i64) {
            Some(feature_id) => feature_id,
            None => i64::from(self.task_detail(source_task_id as i32).await?.feature_id),
        };
        let resp = self
            .auth_request(self.http.post(format!("{}/api/v1/tasks", self.base_url)))
            .json(&serde_json::json!({
                "featureId": feature_id,
                "title": action.payload.get("title").and_then(serde_json::Value::as_str).unwrap_or("Agent Doctor bug"),
                "description": action.payload.get("objective").and_then(serde_json::Value::as_str)
                    .or_else(|| finding.map(|finding| finding.body.as_str()))
                    .unwrap_or(""),
                "taskKind": "bug"
            }))
            .send()
            .await
            .map_err(ClientError::transport)?;
        let task: TaskDetail = Self::decode(resp).await?;
        let resp = self
            .auth_request(
                self.http
                    .post(format!("{}/api/v1/tasks/{source_task_id}/links", self.base_url)),
            )
            .json(&serde_json::json!({"otherTaskId": task.id, "relation": "relates"}))
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode_unit(resp).await?;
        Ok(task.id)
    }

    pub async fn put_diagnostic_finding(
        &self,
        fingerprint: &str,
        body: &serde_json::Value,
    ) -> Result<DiagnosticFinding, ClientError> {
        let resp = self
            .auth_request(self.http.put(format!(
                "{}/api/v1/agent/diagnostic-findings/{fingerprint}",
                self.base_url
            )))
            .json(body)
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode(resp).await
    }

    pub async fn diagnostic_finding(&self, fingerprint: &str) -> Result<DiagnosticFinding, ClientError> {
        self.get(&format!(
            "{}/api/v1/agent/diagnostic-findings/{fingerprint}",
            self.base_url
        ))
        .await
    }

    pub async fn pending_diagnostic_findings(&self) -> Result<Vec<DiagnosticFinding>, ClientError> {
        self.get(&format!(
            "{}/api/v1/agent/diagnostic-findings?analysisPending=true",
            self.base_url
        ))
        .await
    }

    pub async fn claim_diagnostic_action(&self) -> Result<ClaimedDiagnosticAction, ClientError> {
        let resp = self
            .auth_request(
                self.http
                    .post(format!("{}/api/v1/agent/diagnostic-actions/claim-next", self.base_url)),
            )
            .json(&serde_json::json!({}))
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode(resp).await
    }

    pub async fn diagnostic_attempt_progress(
        &self,
        attempt_id: i32,
        body: &DiagnosticAttemptProgress,
    ) -> Result<(), ClientError> {
        let resp = self
            .auth_request(self.http.post(format!(
                "{}/api/v1/agent/diagnostic-attempts/{attempt_id}/progress",
                self.base_url
            )))
            .json(body)
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode_unit(resp).await
    }

    pub async fn diagnostic_attempt_finish(
        &self,
        attempt_id: i32,
        body: &DiagnosticAttemptFinish,
    ) -> Result<(), ClientError> {
        let resp = self
            .auth_request(self.http.post(format!(
                "{}/api/v1/agent/diagnostic-attempts/{attempt_id}/finish",
                self.base_url
            )))
            .json(body)
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode_unit(resp).await
    }

    pub async fn put_doctor_status(&self, body: &DoctorStatusUpdate) -> Result<DoctorStatus, ClientError> {
        let resp = self
            .auth_request(self.http.put(format!("{}/api/v1/agent/doctor-status", self.base_url)))
            .json(body)
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode(resp).await
    }

    pub async fn doctor_controls(&self) -> Result<DoctorControls, ClientError> {
        self.get(&format!("{}/api/v1/agent/doctor-controls", self.base_url))
            .await
    }

    pub async fn agent_question_queue(&self, status: &str) -> Result<Vec<AgentQuestionDto>, ClientError> {
        self.get(&format!(
            "{}/api/v1/agent-questions?assignee=me&status={status}",
            self.base_url
        ))
        .await
    }

    pub async fn task_agent_questions(&self, task_id: i32) -> Result<Vec<AgentQuestionDto>, ClientError> {
        self.get(&format!("{}/api/v1/tasks/{task_id}/agent-questions", self.base_url))
            .await
    }

    /// Atomically claims a pending question and resolves both the new
    /// question-run and the backend-selected source run. The backend may
    /// return either the updated question or an object embedding `question`,
    /// `run`, and `sourceRun`; older shapes are normalized here. `on_run_id`
    /// fires before any fallible history resolution so the caller can persist
    /// ownership of a start whose response was received successfully.
    pub async fn start_agent_question(
        &self,
        pending: &AgentQuestionDto,
        mut on_run_id: impl FnMut(i32),
    ) -> Result<StartedQuestion, ClientError> {
        let resp = self
            .auth_request(
                self.http
                    .post(format!("{}/api/v1/agent-questions/{}/run", self.base_url, pending.id)),
            )
            .send()
            .await
            .map_err(ClientError::transport)?;
        let value: serde_json::Value = Self::decode(resp).await?;
        let question_value = value.get("question").cloned().unwrap_or_else(|| value.clone());
        let mut question =
            serde_json::from_value::<AgentQuestionDto>(question_value).unwrap_or_else(|_| pending.clone());
        let embedded_run = value.get("run").cloned().or_else(|| {
            value
                .get("kind")
                .and_then(|k| k.as_str())
                .filter(|kind| *kind == "question")
                .map(|_| value.clone())
        });
        let response_run_id = embedded_run
            .as_ref()
            .and_then(|run| run.get("id")?.as_i64())
            .and_then(|id| i32::try_from(id).ok())
            .or(question.run_id);
        if let Some(run_id) = response_run_id {
            on_run_id(run_id);
        }
        let run = match embedded_run {
            Some(v) => serde_json::from_value::<AgentRunDto>(v).map_err(|e| ClientError {
                status: None,
                message: format!("could not decode started question-run: {e}"),
            })?,
            None => {
                let run_id = question.run_id.ok_or_else(|| ClientError {
                    status: None,
                    message: "question start response contains neither run nor runId".to_string(),
                })?;
                self.list_runs(pending.task_id)
                    .await?
                    .into_iter()
                    .find(|r| r.id == run_id)
                    .ok_or_else(|| ClientError {
                        status: None,
                        message: format!("started question-run {run_id} is absent from task run history"),
                    })?
            }
        };
        question.run_id = Some(run.id);
        let source_run_id = question.source_run_id.or(pending.source_run_id);
        let source_run = match value.get("sourceRun").or_else(|| value.get("source_run")) {
            Some(v) => Some(
                serde_json::from_value::<AgentRunDto>(v.clone()).map_err(|e| ClientError {
                    status: None,
                    message: format!("could not decode question source run: {e}"),
                })?,
            ),
            None => match source_run_id {
                Some(id) => self.list_runs(pending.task_id).await?.into_iter().find(|r| r.id == id),
                None => None,
            },
        };
        question.source_run_id = source_run.as_ref().map(|r| r.id).or(source_run_id);
        Ok(StartedQuestion {
            question,
            run,
            source_run,
        })
    }

    // ── helpers ─────────────────────────────────────────────────────────

    async fn get<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T, ClientError> {
        let url = if url.starts_with("http") {
            url.to_string()
        } else {
            format!("{}{url}", self.base_url)
        };
        let resp = self
            .auth_request(self.http.get(url))
            .send()
            .await
            .map_err(ClientError::transport)?;
        Self::decode(resp).await
    }

    async fn decode<T: serde::de::DeserializeOwned>(resp: reqwest::Response) -> Result<T, ClientError> {
        let status = resp.status();
        if status.is_success() {
            resp.json().await.map_err(ClientError::transport)
        } else {
            let body = resp.text().await.unwrap_or_default();
            Err(ClientError {
                status: Some(status),
                message: body,
            })
        }
    }

    async fn decode_unit(resp: reqwest::Response) -> Result<(), ClientError> {
        let status = resp.status();
        if status.is_success() {
            Ok(())
        } else {
            let body = resp.text().await.unwrap_or_default();
            Err(ClientError {
                status: Some(status),
                message: body,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `reference_repos` defaults to an empty list when absent — an older
    /// backend that does not send the field yet must keep the daemon working
    /// exactly as before (additive deploy, docs/specs/cross-repo-projects.md).
    #[test]
    fn project_dto_without_reference_repos_decodes_as_empty() {
        let json = serde_json::json!({
            "id": 1,
            "repo_url": "https://forge.example/proj.git",
            "base_branch": "master",
            "staging_auto_start": false
        });
        let dto: ProjectDto = serde_json::from_value(json).expect("ProjectDto decodes");
        let cfg = ProjectRepoConfig::from_dto(dto).expect("agent-managed project");
        assert!(cfg.reference_repos.is_empty());
    }

    /// Present `reference_repos` map into the domain config; entries with a
    /// blank `repo_url`/`mount_name` are dropped (same blank-is-missing rule
    /// as the project's own `repo_url`).
    #[test]
    fn project_dto_reference_repos_mapped_and_blank_filtered() {
        let json = serde_json::json!({
            "id": 1,
            "repo_url": "https://forge.example/proj.git",
            "base_branch": null,
            "staging_auto_start": false,
            "reference_repos": [
                { "repo_url": "https://forge.example/contracts.git", "base_branch": null, "mount_name": "contracts" },
                { "repo_url": "https://forge.example/backend.git", "base_branch": "main", "mount_name": "backend" },
                { "repo_url": "  ", "base_branch": null, "mount_name": "blank-url" },
                { "repo_url": "https://forge.example/x.git", "base_branch": null, "mount_name": "" }
            ]
        });
        let dto: ProjectDto = serde_json::from_value(json).expect("ProjectDto decodes");
        let cfg = ProjectRepoConfig::from_dto(dto).expect("agent-managed project");
        assert_eq!(
            cfg.reference_repos,
            vec![
                ReferenceRepo {
                    repo_url: "https://forge.example/contracts.git".to_string(),
                    base_branch: None,
                    mount_name: "contracts".to_string(),
                },
                ReferenceRepo {
                    repo_url: "https://forge.example/backend.git".to_string(),
                    base_branch: Some("main".to_string()),
                    mount_name: "backend".to_string(),
                },
            ]
        );
    }

    /// Regression: the backend serializes embedded links as the camelCase
    /// `TaskLinkRef` read-model (`taskId`/`createdBy`), not the snake_case
    /// `task_links` entity — a snake_case `LinkDto` fails the whole
    /// `TaskDetail` decode with reqwest's opaque "error decoding response
    /// body" for any task that has at least one link.
    #[test]
    fn task_detail_decodes_camel_case_links() {
        let json = serde_json::json!({
            "id": 71,
            "projectId": 1,
            "projectName": "remoter",
            "featureId": 2,
            "featureDescription": "agent",
            "title": "ticket",
            "description": "do the thing",
            "taskStatus": "implement",
            "assigneeId": 7,
            "assigneeName": "bot",
            "actions": [],
            "links": [
                {
                    "linkId": 3,
                    "relation": "parent",
                    "taskId": 72,
                    "title": "child ticket",
                    "taskStatus": "todo",
                    "featureId": 2,
                    "projectId": 1,
                    "createdBy": 7
                },
                {
                    "linkId": 4,
                    "relation": "relates",
                    "taskId": 73,
                    "title": "sibling",
                    "taskStatus": "done",
                    "featureId": 2,
                    "projectId": 1,
                    "createdBy": null
                }
            ]
        });
        let detail: TaskDetail = serde_json::from_value(json).expect("TaskDetail decodes");
        let links = detail.links.expect("links present");
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].relation, "parent");
        assert_eq!(links[0].task_id, 72);
        assert_eq!(links[0].created_by, Some(7));
        assert_eq!(links[1].created_by, None);
    }

    /// `supervisionEnabled` defaults to `true` when absent — an older backend
    /// that does not send the field yet must keep supervision on (additive
    /// deploy); an explicit `false` turns it off.
    #[test]
    fn task_detail_supervision_enabled_defaults_true() {
        let base = serde_json::json!({
            "id": 71,
            "projectId": 1,
            "projectName": "remoter",
            "featureId": 2,
            "featureDescription": "agent",
            "title": "ticket",
            "description": "do the thing",
            "taskStatus": "review"
        });
        let detail: TaskDetail = serde_json::from_value(base.clone()).expect("TaskDetail decodes");
        assert!(detail.supervision_enabled, "absent field must default to true");

        let mut disabled = base;
        disabled["supervisionEnabled"] = serde_json::json!(false);
        let detail: TaskDetail = serde_json::from_value(disabled).expect("TaskDetail decodes");
        assert!(!detail.supervision_enabled);
    }

    /// `agentReviewRequested` defaults to `false` when absent — an older
    /// backend that does not send the flag yet must never trigger review runs
    /// (additive deploy); an explicit `true` does.
    #[test]
    fn task_summary_agent_review_requested_defaults_false() {
        let base = serde_json::json!({
            "id": 71,
            "projectId": 1,
            "projectName": "remoter",
            "featureId": 2,
            "featureDescription": "agent",
            "title": "ticket",
            "description": "do the thing",
            "taskStatus": "review",
            "actionsTotal": 0,
            "actionsCompleted": 0,
            "timeSpent": 0
        });
        let summary: TaskSummary = serde_json::from_value(base.clone()).expect("TaskSummary decodes");
        assert!(!summary.agent_review_requested, "absent field must default to false");

        let mut requested = base;
        requested["agentReviewRequested"] = serde_json::json!(true);
        let summary: TaskSummary = serde_json::from_value(requested).expect("TaskSummary decodes");
        assert!(summary.agent_review_requested);
    }

    /// `goalId` defaults to `None` when absent — an older backend without the
    /// goals rollout (remoter#199) must keep decoding both read models; a
    /// present value passes through.
    #[test]
    fn goal_id_defaults_to_none_when_absent() {
        let summary_json = serde_json::json!({
            "id": 71,
            "projectId": 1,
            "projectName": "remoter",
            "featureId": 2,
            "featureDescription": "agent",
            "title": "ticket",
            "description": "do the thing",
            "taskStatus": "review",
            "actionsTotal": 0,
            "actionsCompleted": 0,
            "timeSpent": 0
        });
        let summary: TaskSummary = serde_json::from_value(summary_json.clone()).expect("TaskSummary decodes");
        assert_eq!(summary.goal_id, None);
        let mut with_goal = summary_json;
        with_goal["goalId"] = serde_json::json!(5);
        let summary: TaskSummary = serde_json::from_value(with_goal).expect("TaskSummary decodes");
        assert_eq!(summary.goal_id, Some(5));

        let detail_json = serde_json::json!({
            "id": 71,
            "projectId": 1,
            "projectName": "remoter",
            "featureId": 2,
            "featureDescription": "agent",
            "title": "ticket",
            "description": "do the thing",
            "taskStatus": "implement",
            "assigneeId": 7,
            "assigneeName": "bot"
        });
        let detail: TaskDetail = serde_json::from_value(detail_json.clone()).expect("TaskDetail decodes");
        assert_eq!(detail.goal_id, None);
        let mut with_goal = detail_json;
        with_goal["goalId"] = serde_json::json!(9);
        let detail: TaskDetail = serde_json::from_value(with_goal).expect("TaskDetail decodes");
        assert_eq!(detail.goal_id, Some(9));
    }

    #[test]
    fn zero_doctor_budget_is_published_as_exhausted_not_enabled() {
        assert_eq!(doctor_budget_usage(0, 0), (1, 1));
        assert_eq!(doctor_budget_usage(17, 100), (17, 100));
    }

    #[tokio::test]
    async fn doctor_status_uses_backend_field_names() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_json, method, path},
        };

        let server = MockServer::start().await;
        let expected = serde_json::json!({
            "budgetDay": "2026-11-23",
            "triageTokensUsed": 1,
            "triageTokenLimit": 1,
            "analysisTokensUsed": 20,
            "analysisTokenLimit": 100,
            "remediationTokensUsed": 30,
            "remediationTokenLimit": 200,
            "writeRoundsUsed": 1,
            "writeRoundLimit": 1,
            "pendingAnalysis": 4,
            "pendingWrites": 0,
            "analysisCircuit": "closed",
            "writeCircuit": "open",
            "blockedReason": "budget_exhausted",
            "lastError": null,
            "cooldownUntil": null,
            "analysisResetApplied": 3,
            "writeResetApplied": 4
        });
        Mock::given(method("PUT"))
            .and(path("/api/v1/agent/doctor-status"))
            .and(body_json(expected.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(expected))
            .expect(1)
            .mount(&server)
            .await;
        let client = RemoterClient::new(&server.uri(), "token", None);
        let status = client
            .put_doctor_status(&DoctorStatusUpdate {
                budget_day: chrono::NaiveDate::from_ymd_opt(2026, 11, 23).unwrap(),
                triage_tokens_used: 1,
                triage_token_limit: 1,
                analysis_tokens_used: 20,
                analysis_token_limit: 100,
                remediation_tokens_used: 30,
                remediation_token_limit: 200,
                write_rounds_used: 1,
                write_round_limit: 1,
                pending_analysis: 4,
                pending_writes: 0,
                analysis_circuit: "closed".to_string(),
                write_circuit: "open".to_string(),
                blocked_reason: Some("budget_exhausted".to_string()),
                last_error: None,
                cooldown_until: None,
                analysis_reset_applied: 3,
                write_reset_applied: 4,
            })
            .await
            .unwrap();
        assert_eq!(status.analysis_circuit, "closed");
    }

    #[tokio::test]
    async fn finding_placeholders_and_resolved_evidence_match_http_contract() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_json, method, path},
        };

        let server = MockServer::start().await;
        let client = RemoterClient::new(&server.uri(), "token", None);
        let problem = crate::doctor::state::QueuedProblem::new(
            crate::doctor::state::ProblemSource::Report,
            "Build fails".to_string(),
            "exit 1".to_string(),
            Some(280),
            Some(1665),
            chrono::Utc::now(),
            -1,
        );
        let analyzing = crate::doctor::model::placeholder_body(&problem, None);
        Mock::given(method("PUT"))
            .and(path("/api/v1/agent/diagnostic-findings/analyzing-fp"))
            .and(body_json(analyzing.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 1,
                "fingerprint": "analyzing-fp",
                "status": "analyzing",
                "source": "report"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let finding = client.put_diagnostic_finding("analyzing-fp", &analyzing).await.unwrap();
        assert_eq!(finding.status, "analyzing");
        assert_eq!(finding.id, Some(1));

        let response = crate::doctor::model::AnalysisResponse {
            outcome: crate::doctor::model::AnalysisOutcome::Resolved,
            title: None,
            body: None,
            resolution: Some("fixed".to_string()),
            severity: None,
            actions: Vec::new(),
            verification_evidence: Some(serde_json::json!({"check": "cargo test passed"})),
        };
        let resolved = crate::doctor::model::finding_body(&problem, "resolved", Some(&response));
        assert!(resolved["verificationEvidence"].is_string());
        Mock::given(method("PUT"))
            .and(path("/api/v1/agent/diagnostic-findings/resolved-fp"))
            .and(body_json(resolved.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 2,
                "fingerprint": "resolved-fp",
                "status": "resolved",
                "verificationEvidence": "{\"check\":\"cargo test passed\"}"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let finding = client.put_diagnostic_finding("resolved-fp", &resolved).await.unwrap();
        assert_eq!(finding.status, "resolved");
    }

    #[tokio::test]
    async fn claim_progress_and_finish_use_top_level_claim_token() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_json, method, path},
        };

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/agent/diagnostic-actions/claim-next"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "action": {
                    "id": 31,
                    "findingId": 41,
                    "kind": "daemonOperation",
                    "round": 1,
                    "payload": {"objective": "proposed", "risk": "proposed-risk"},
                    "approvedObjective": "approved objective",
                    "approvedRisk": "approved risk",
                    "approvedTimeoutSecs": 60,
                    "approvedWritablePaths": ["/scratch"]
                },
                "attempt": {"id": 51, "actionId": 31, "attempt": 1, "status": "running"},
                "claimToken": "lease-token",
                "blockedReason": null
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = RemoterClient::new(&server.uri(), "token", None);
        let claimed = client.claim_diagnostic_action().await.unwrap();
        assert_eq!(claimed.claim_token.as_deref(), Some("lease-token"));
        let claim_token = claimed.claim_token.clone().unwrap();
        let action = claimed.action.unwrap();
        assert_eq!(action.approved_objective.as_deref(), Some("approved objective"));
        assert_eq!(action.approved_risk.as_deref(), Some("approved risk"));
        assert_eq!(action.timeout_secs, Some(60));
        assert_eq!(action.writable_paths, vec!["/scratch"]);
        assert_eq!(claimed.attempt.unwrap().id, 51);

        Mock::given(method("GET"))
            .and(path("/api/v1/agent/diagnostic-findings/finding-fp"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 41,
                "fingerprint": "finding-fp",
                "source": "report",
                "status": "open"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let finding = client.diagnostic_finding("finding-fp").await.unwrap();
        assert_eq!(finding.fingerprint, "finding-fp");

        Mock::given(method("POST"))
            .and(path("/api/v1/agent/diagnostic-attempts/51/progress"))
            .and(body_json(serde_json::json!({
                "claimToken": "lease-token",
                "sessionId": "session-1",
                "transcript": [{"seq": 0}],
                "truncated": false,
                "inputTokens": 10,
                "outputTokens": 20,
                "model": "kimi-code/k3",
                "thinking": "max"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::Value::Null))
            .expect(1)
            .mount(&server)
            .await;
        client
            .diagnostic_attempt_progress(
                51,
                &DiagnosticAttemptProgress {
                    claim_token: claim_token.clone(),
                    session_id: Some("session-1".to_string()),
                    transcript: vec![serde_json::json!({"seq": 0})],
                    truncated: false,
                    input_tokens: Some(10),
                    output_tokens: Some(20),
                    model: Some("kimi-code/k3".to_string()),
                    thinking: Some("max".to_string()),
                },
            )
            .await
            .unwrap();

        Mock::given(method("POST"))
            .and(path("/api/v1/agent/diagnostic-attempts/51/finish"))
            .and(body_json(serde_json::json!({
                "claimToken": "lease-token",
                "status": "succeeded",
                "sessionId": "session-1",
                "transcript": [],
                "truncated": false,
                "agentSummary": "fixed",
                "verificationEvidence": "cargo test passed",
                "inputTokens": 10,
                "outputTokens": 20,
                "model": "kimi-code/k3",
                "thinking": "max"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::Value::Null))
            .expect(1)
            .mount(&server)
            .await;
        client
            .diagnostic_attempt_finish(
                51,
                &DiagnosticAttemptFinish {
                    claim_token,
                    status: "succeeded".to_string(),
                    session_id: Some("session-1".to_string()),
                    transcript: Vec::new(),
                    truncated: false,
                    agent_summary: Some("fixed".to_string()),
                    verification_evidence: Some("cargo test passed".to_string()),
                    input_tokens: Some(10),
                    output_tokens: Some(20),
                    model: Some("kimi-code/k3".to_string()),
                    thinking: Some("max".to_string()),
                    result_error: None,
                },
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn empty_claim_decodes_without_an_action() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/agent/diagnostic-actions/claim-next"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "action": null,
                "attempt": null,
                "claimToken": null,
                "blockedReason": "budget_exhausted"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = RemoterClient::new(&server.uri(), "token", None);
        let claimed = client.claim_diagnostic_action().await.unwrap();
        assert!(claimed.action.is_none());
        assert!(claimed.attempt.is_none());
        assert_eq!(claimed.claim_token, None);
        assert_eq!(claimed.blocked_reason.as_deref(), Some("budget_exhausted"));
    }

    #[test]
    fn nullable_approved_writable_paths_decode_as_empty() {
        let action: DiagnosticAction = serde_json::from_value(serde_json::json!({
            "approvedWritablePaths": null
        }))
        .unwrap();
        assert!(action.writable_paths.is_empty());
    }

    #[test]
    fn doctor_controls_decode_backend_pending_writes() {
        let controls: DoctorControls = serde_json::from_value(serde_json::json!({
            "analysisResetGeneration": 2,
            "writeResetGeneration": 3,
            "pendingWrites": 4
        }))
        .unwrap();
        assert_eq!(controls.pending_writes, Some(4));
    }

    #[tokio::test]
    async fn create_task_uses_action_objective_as_bug_description() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_json, method, path},
        };

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/tasks"))
            .and(body_json(serde_json::json!({
                "featureId": 2,
                "title": "Fix build",
                "description": "Repair the reproducible compiler failure",
                "taskKind": "bug"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 71,
                "projectId": 1,
                "projectName": "remoter",
                "featureId": 2,
                "featureDescription": "agent",
                "title": "Fix build",
                "description": "Repair the reproducible compiler failure",
                "taskStatus": "backlog"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/tasks/280/links"))
            .and(body_json(serde_json::json!({"otherTaskId": 71, "relation": "relates"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::Value::Null))
            .expect(1)
            .mount(&server)
            .await;
        let action = DiagnosticAction {
            payload: serde_json::json!({
                "featureId": 2,
                "title": "Fix build",
                "objective": "Repair the reproducible compiler failure"
            }),
            ..Default::default()
        };
        let finding = DiagnosticFinding {
            source_task_id: Some(280),
            body: "generic finding body".to_string(),
            ..Default::default()
        };
        let client = RemoterClient::new(&server.uri(), "token", None);
        assert_eq!(
            client.create_diagnostic_task(&action, Some(&finding)).await.unwrap(),
            71
        );
    }
}
