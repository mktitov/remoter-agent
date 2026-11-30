use serde::Deserialize;

use super::state::{ProblemSource, QueuedProblem};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriageOutcome {
    Ignore,
    NeedsDeepAnalysis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnalysisOutcome {
    NotImportant,
    NeedsAction,
    Resolved,
}

#[derive(Debug, Clone)]
pub struct AnalysisResponse {
    pub outcome: AnalysisOutcome,
    pub title: Option<String>,
    pub body: Option<String>,
    pub resolution: Option<String>,
    pub severity: Option<String>,
    pub actions: Vec<serde_json::Value>,
    pub verification_evidence: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAnalysisResponse {
    outcome: String,
    title: Option<String>,
    body: Option<String>,
    resolution: Option<String>,
    severity: Option<String>,
    #[serde(default)]
    actions: Vec<serde_json::Value>,
    verification_evidence: Option<serde_json::Value>,
}

pub fn parse_triage(text: &str) -> anyhow::Result<TriageOutcome> {
    let value = parse_json(text)?;
    match value.get("outcome").and_then(|value| value.as_str()) {
        Some("ignore") => Ok(TriageOutcome::Ignore),
        Some("needsDeepAnalysis") => Ok(TriageOutcome::NeedsDeepAnalysis),
        other => anyhow::bail!("invalid Doctor triage outcome {other:?}"),
    }
}

pub fn parse_analysis(text: &str) -> anyhow::Result<AnalysisResponse> {
    let raw: RawAnalysisResponse = serde_json::from_value(parse_json(text)?)?;
    let outcome = match raw.outcome.as_str() {
        "notImportant" => AnalysisOutcome::NotImportant,
        "needsAction" => AnalysisOutcome::NeedsAction,
        "resolved" => AnalysisOutcome::Resolved,
        other => anyhow::bail!("invalid Doctor analysis outcome {other:?}"),
    };
    if let Some(severity) = raw.severity.as_deref()
        && !matches!(severity, "info" | "warning" | "error" | "critical")
    {
        anyhow::bail!("invalid Doctor severity {severity:?}");
    }
    if outcome == AnalysisOutcome::NotImportant
        && raw
            .resolution
            .as_deref()
            .is_none_or(|resolution| resolution.trim().is_empty())
    {
        anyhow::bail!("Doctor notImportant outcome requires a non-empty resolution");
    }
    if outcome == AnalysisOutcome::Resolved && !has_evidence(raw.verification_evidence.as_ref()) {
        anyhow::bail!("Doctor resolved outcome requires non-empty verificationEvidence");
    }
    if outcome == AnalysisOutcome::NeedsAction && raw.actions.is_empty() {
        anyhow::bail!("Doctor needsAction outcome requires at least one action");
    }
    let actions = raw
        .actions
        .into_iter()
        .map(validate_action)
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut keys = std::collections::BTreeSet::new();
    for action in &actions {
        let key = action["key"].as_str().expect("validated action key");
        if !keys.insert(key) {
            anyhow::bail!("duplicate Doctor action key {key:?}");
        }
    }
    Ok(AnalysisResponse {
        outcome,
        title: raw.title,
        body: raw.body,
        resolution: raw.resolution,
        severity: raw.severity,
        actions,
        verification_evidence: raw.verification_evidence,
    })
}

fn has_evidence(evidence: Option<&serde_json::Value>) -> bool {
    match evidence {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::String(value)) => !value.trim().is_empty(),
        Some(serde_json::Value::Array(values)) => !values.is_empty(),
        Some(serde_json::Value::Object(values)) => !values.is_empty(),
        Some(serde_json::Value::Bool(_) | serde_json::Value::Number(_)) => false,
    }
}

fn validate_action(mut action: serde_json::Value) -> anyhow::Result<serde_json::Value> {
    let object = action
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("Doctor action must be a JSON object"))?;
    if object.contains_key("commandId") || object.contains_key("command_id") {
        anyhow::bail!("Doctor commandId is not supported");
    }
    for field in ["key", "title"] {
        if object
            .get(field)
            .and_then(|value| value.as_str())
            .is_none_or(|value| value.trim().is_empty())
        {
            anyhow::bail!("Doctor action requires a non-empty string {field}");
        }
    }
    let kind = object
        .get("kind")
        .and_then(|value| value.as_str())
        .ok_or_else(|| anyhow::anyhow!("Doctor action has no kind"))?;
    match kind {
        "daemonOperation" => {
            for field in ["objective", "expectedOutcome", "verificationPlan", "risk"] {
                if object
                    .get(field)
                    .and_then(|value| value.as_str())
                    .is_none_or(|value| value.trim().is_empty())
                {
                    anyhow::bail!("daemonOperation requires a non-empty string {field}");
                }
            }
            for field in ["proposedCommands", "writablePaths"] {
                if !object.get(field).is_some_and(|value| {
                    value
                        .as_array()
                        .is_some_and(|values| values.iter().all(|value| value.is_string()))
                }) {
                    anyhow::bail!("daemonOperation requires string array {field}");
                }
            }
            if !object
                .get("timeoutSecs")
                .and_then(|value| value.as_u64())
                .is_some_and(|value| value > 0)
            {
                anyhow::bail!("daemonOperation requires a positive integer timeoutSecs");
            }
        }
        "createTask" => {
            if object
                .get("objective")
                .and_then(|value| value.as_str())
                .is_none_or(|value| value.trim().is_empty())
            {
                anyhow::bail!("createTask requires a non-empty string objective");
            }
        }
        "humanAction" => {
            if object
                .get("objective")
                .and_then(|value| value.as_str())
                .is_none_or(|value| value.trim().is_empty())
            {
                anyhow::bail!("humanAction requires a non-empty objective");
            }
        }
        other => anyhow::bail!("unsupported Doctor action kind {other:?}"),
    }
    Ok(action)
}

fn parse_json(text: &str) -> anyhow::Result<serde_json::Value> {
    let trimmed = text.trim();
    let trimmed = trimmed
        .strip_prefix("```json")
        .and_then(|text| text.strip_suffix("```"))
        .or_else(|| trimmed.strip_prefix("```").and_then(|text| text.strip_suffix("```")))
        .unwrap_or(trimmed)
        .trim();
    Ok(serde_json::from_str(trimmed)?)
}

pub fn triage_prompt(problem: &QueuedProblem) -> String {
    format!(
        "You are Agent Doctor's read-only log triage. Classify only whether this sanitized operational error needs deep analysis. Expected retries and warnings are out of scope. Do not create findings, propose actions, run mutating commands, or access credentials. Respond with exactly one JSON object: {{\"outcome\":\"ignore\"}} or {{\"outcome\":\"needsDeepAnalysis\"}}.\n\nSource: {}\nTitle: {}\nOccurrences: {}\nSource task: {:?}\nSource run: {:?}\nSanitized evidence:\n{}\nExcerpt:\n{}",
        problem.source.as_str(),
        sanitize(&problem.title),
        problem.occurrences,
        problem.source_task_id,
        problem.source_run_id,
        sanitized_json(&problem.evidence),
        sanitize(&problem.excerpt),
    )
}

pub fn analysis_prompt(problem: &QueuedProblem, remediation: bool) -> String {
    let phase = if remediation {
        "A single approved remediation round has finished. Verify its actual result read-only. A further mutation or a new objective requires a new daemonOperation approval."
    } else {
        "Perform a deep read-only diagnosis. Do not modify files or execute mutating commands. The remoter-agent source is always read-only."
    };
    format!(
        "You are Agent Doctor's deep analysis model in a persistent per-finding ACP session. {phase}\nReturn exactly one JSON object with outcome notImportant, needsAction, or resolved. resolved requires non-empty verificationEvidence containing concrete checks. needsAction may include typed actions createTask, daemonOperation, humanAction. daemonOperation fields: key, kind, title, objective, proposedCommands (informational strings only), expectedOutcome, verificationPlan, risk, writablePaths, timeoutSecs. Never emit commandId or a command allowlist. createTask fields: key, kind, title, objective; sourceTaskId and featureId are filled from finding context when omitted. It creates an ordinary bug related to the source ticket. notImportant requires resolution explaining why. Use only sanitized evidence and read-only inspection.\n\nSource: {}\nTitle: {}\nOccurrences: {}\nRemediation round: {}\nSource task: {:?}\nSource run: {:?}\nEvidence:\n{}\nExcerpt:\n{}",
        problem.source.as_str(),
        sanitize(&problem.title),
        problem.occurrences,
        problem.remediation_round,
        problem.source_task_id,
        problem.source_run_id,
        sanitized_json(&problem.evidence),
        sanitize(&problem.excerpt),
    )
}

pub fn remediation_prompt(action: &crate::client::DiagnosticAction) -> String {
    format!(
        "Continue this finding's ACP session for exactly one approved remediation round. Form, execute, diagnose, correct, and verify the necessary commands yourself within this round. An ordinary non-zero command exit is evidence to fix, not a reason to stop. Do not change objective and do not begin another mutating round. The source/config/refs are read-only; only approved writablePaths may be modified. Docker socket, SSH agent and daemon token are unavailable; do not try to obtain them. Finish with a concise summary and concrete verification evidence.\nApproved action:\n{}",
        sanitized_json(&approved_payload(action))
    )
}

fn approved_payload(action: &crate::client::DiagnosticAction) -> serde_json::Value {
    let mut payload = action.payload.clone();
    if !payload.is_object() {
        payload = serde_json::json!({});
    }
    payload["writablePaths"] = serde_json::json!(action.writable_paths);
    if let Some(timeout) = action.timeout_secs {
        payload["timeoutSecs"] = serde_json::json!(timeout);
    }
    if let Some(objective) = &action.approved_objective {
        payload["objective"] = serde_json::Value::String(objective.clone());
    }
    if let Some(risk) = &action.approved_risk {
        payload["risk"] = serde_json::Value::String(risk.clone());
    }
    payload
}

pub fn finding_body(problem: &QueuedProblem, outcome: &str, response: Option<&AnalysisResponse>) -> serde_json::Value {
    let title = sanitize(
        response
            .and_then(|response| response.title.as_deref())
            .unwrap_or(&problem.title),
    );
    let severity = sanitize(
        response
            .and_then(|response| response.severity.as_deref())
            .unwrap_or("warning"),
    );
    let actions = response
        .map(|response| sanitize_value(serde_json::Value::Array(response.actions.clone())))
        .unwrap_or_else(|| serde_json::json!([]));
    let mut body = serde_json::json!({
        "outcome": outcome,
        "source": problem.source.as_api_str(),
        "severity": severity,
        "title": title,
        "sourceExcerpt": sanitize(&problem.excerpt),
        "sourceTaskId": problem.source_task_id,
        "sourceRunId": problem.source_run_id,
        "occurrences": problem.occurrences,
        "lastSeenAt": problem.last_seen_at,
        "evidence": sanitize_value(problem.evidence.clone()),
        "actions": actions,
    });
    if let Some(response) = response {
        if let Some(text) = &response.body {
            body["body"] = serde_json::Value::String(sanitize(text));
        }
        if let Some(text) = &response.resolution {
            body["resolution"] = serde_json::Value::String(sanitize(text));
        }
        if let Some(evidence) = &response.verification_evidence {
            let text = match evidence {
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            body["verificationEvidence"] = serde_json::Value::String(sanitize(&text));
        }
    }
    body
}

pub fn placeholder_body(problem: &QueuedProblem, blocked_reason: Option<&str>) -> serde_json::Value {
    let mut body = finding_body(problem, "analyzing", None);
    body["severity"] = serde_json::Value::String("info".to_string());
    body["analysisPending"] = serde_json::Value::Bool(true);
    if let Some(reason) = blocked_reason {
        body["analysisError"] = serde_json::Value::String(reason.to_string());
    }
    body
}

pub fn sanitize(input: &str) -> String {
    let mut sanitized = input.to_string();
    let mut cursor = 0;
    while let Some(relative) = sanitized[cursor..].to_ascii_lowercase().find("bearer") {
        let start = cursor + relative;
        let scheme_end = start + "bearer".len();
        if sanitized[scheme_end..]
            .chars()
            .next()
            .is_none_or(|character| !character.is_whitespace())
        {
            cursor = scheme_end;
            continue;
        }
        let value_start = sanitized[scheme_end..]
            .find(|character: char| !character.is_whitespace())
            .map(|offset| scheme_end + offset)
            .unwrap_or(sanitized.len());
        let value_end = sanitized[value_start..]
            .find(char::is_whitespace)
            .map(|offset| value_start + offset)
            .unwrap_or(sanitized.len());
        if value_start == value_end {
            cursor = value_end;
            continue;
        }
        sanitized.replace_range(start..value_end, "Bearer [redacted]");
        cursor = start + "Bearer [redacted]".len();
    }
    redact_key_values(&sanitized).chars().take(16 * 1024).collect()
}

fn redact_key_values(input: &str) -> String {
    const KEYS: &[&str] = &[
        "apikey",
        "api_key",
        "password",
        "passwd",
        "secret",
        "token",
        "cookie",
        "set-cookie",
        "authorization",
    ];
    let mut output = input.to_string();
    let mut cursor = 0;
    while cursor < output.len() {
        let lower = output[cursor..].to_ascii_lowercase();
        let Some((key_start, key)) = KEYS
            .iter()
            .filter_map(|key| lower.find(key).map(|start| (cursor + start, *key)))
            .min_by_key(|(start, _)| *start)
        else {
            break;
        };
        let before = output[..key_start].chars().next_back();
        if before.is_some_and(|character| character.is_alphanumeric() || character == '_') {
            cursor = key_start + key.len();
            continue;
        }
        let key_end = key_start + key.len();
        let mut separator_end = key_end;
        if output[separator_end..].starts_with('"') {
            separator_end += 1;
        }
        while output[separator_end..].starts_with(char::is_whitespace) {
            separator_end += output[separator_end..].chars().next().map(char::len_utf8).unwrap_or(0);
        }
        let separator = output.as_bytes().get(separator_end).copied();
        if separator != Some(b'=') && separator != Some(b':') {
            cursor = key_end;
            continue;
        }
        separator_end += 1;
        while output[separator_end..].starts_with(char::is_whitespace) {
            separator_end += output[separator_end..].chars().next().map(char::len_utf8).unwrap_or(0);
        }
        let quote = output[separator_end..]
            .chars()
            .next()
            .filter(|character| matches!(character, '\'' | '"'));
        let value_start = separator_end + quote.map(char::len_utf8).unwrap_or(0);
        if value_start >= output.len() {
            break;
        }
        let value_end = if let Some(quote) = quote {
            output[value_start..]
                .find(quote)
                .map(|offset| value_start + offset)
                .unwrap_or(output.len())
        } else if matches!(key, "cookie" | "set-cookie" | "authorization") {
            output[value_start..]
                .find(['\n', '\r'])
                .map(|offset| value_start + offset)
                .unwrap_or(output.len())
        } else {
            output[value_start..]
                .find(|character: char| character.is_whitespace() || matches!(character, ',' | ';' | '&' | '}' | ']'))
                .map(|offset| value_start + offset)
                .unwrap_or(output.len())
        };
        if value_start == value_end {
            cursor = value_end;
            continue;
        }
        output.replace_range(value_start..value_end, "[redacted]");
        cursor = value_start + "[redacted]".len();
    }
    output
}

fn sanitized_json(value: &serde_json::Value) -> String {
    sanitize(&serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".to_string()))
}

pub fn sanitize_value(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(value) => serde_json::Value::String(sanitize(&value)),
        serde_json::Value::Array(values) => serde_json::Value::Array(values.into_iter().map(sanitize_value).collect()),
        serde_json::Value::Object(values) => serde_json::Value::Object(
            values
                .into_iter()
                .map(|(key, value)| {
                    let value = if sensitive_key(&key) {
                        match value {
                            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
                                value
                            }
                            _ => serde_json::Value::String("[redacted]".to_string()),
                        }
                    } else {
                        sanitize_value(value)
                    };
                    (key, value)
                })
                .collect(),
        ),
        other => other,
    }
}

fn sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "secret",
        "token",
        "apikey",
        "api_key",
        "cookie",
        "authorization",
    ]
    .iter()
    .any(|sensitive| key.contains(sensitive))
}

pub fn report_problems(report: &str) -> Vec<(String, String)> {
    let section = report.rsplit_once("## Problems for Agent Doctor");
    let Some((_, section)) = section else {
        return Vec::new();
    };
    section
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let line = line.strip_prefix("- **")?;
            let (title, description) = line.split_once("**")?;
            let description = description
                .trim_start()
                .strip_prefix('—')
                .or_else(|| description.trim_start().strip_prefix('-'))
                .unwrap_or(description)
                .trim();
            if title.trim().is_empty() || description.is_empty() {
                return None;
            }
            Some((title.trim().to_string(), description.to_string()))
        })
        .take(100)
        .collect()
}

pub fn system_finding(reason: &str, day: chrono::NaiveDate) -> (String, serde_json::Value) {
    let normalized = format!("system {day} {reason}");
    let fingerprint = super::state::fingerprint(ProblemSource::System, &normalized);
    let body = serde_json::json!({
        "outcome": "needsAction",
        "source": "system",
        "severity": "warning",
        "title": "Agent Doctor is blocked",
        "body": format!("Agent Doctor is blocked with {reason}. Increase the corresponding budget, inspect and reset the circuit, or wait for the UTC reset/cooldown."),
        "occurrences": 1,
        "lastSeenAt": chrono::Utc::now(),
        "actions": [{
            "key": format!("doctor-{reason}"),
            "kind": "humanAction",
            "title": "Unblock Agent Doctor",
            "objective": "Increase the budget, perform the appropriate human reset, or wait for reset/cooldown."
        }]
    });
    (fingerprint, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn triage_accepts_only_the_two_contract_outcomes() {
        assert_eq!(parse_triage("{\"outcome\":\"ignore\"}").unwrap(), TriageOutcome::Ignore);
        assert_eq!(
            parse_triage("```json\n{\"outcome\":\"needsDeepAnalysis\"}\n```").unwrap(),
            TriageOutcome::NeedsDeepAnalysis
        );
        assert!(parse_triage("{\"outcome\":\"needsAction\"}").is_err());
        assert!(parse_triage("ignore").is_err());
    }

    #[test]
    fn report_parser_reads_only_the_final_machine_section() {
        let report = "summary\n## Problems for Agent Doctor\n- **Old** — old body\nmore\n## Other\n## Problems for Agent Doctor\n\n- **Image fails** — build exits 125\n- **Cache stale** — reproducible on retry\n";
        assert_eq!(
            report_problems(report),
            vec![
                ("Image fails".to_string(), "build exits 125".to_string()),
                ("Cache stale".to_string(), "reproducible on retry".to_string()),
            ]
        );
        assert!(report_problems("no diagnostics").is_empty());
    }

    #[test]
    fn resolved_requires_verification_and_command_id_is_rejected() {
        assert!(parse_analysis("{\"outcome\":\"resolved\"}").is_err());
        let resolved =
            parse_analysis("{\"outcome\":\"resolved\",\"verificationEvidence\":{\"check\":\"cargo test passed\"}}")
                .unwrap();
        assert_eq!(resolved.outcome, AnalysisOutcome::Resolved);
        let action = serde_json::json!({
            "outcome": "needsAction",
            "actions": [{"kind":"daemonOperation","commandId":"restart","objective":"x","expectedOutcome":"y","verificationPlan":"z","risk":"low","writablePaths":[],"timeoutSecs":1}]
        });
        assert!(parse_analysis(&action.to_string()).is_err());
    }

    #[test]
    fn needs_action_requires_nonempty_typed_actions() {
        assert!(parse_analysis("{\"outcome\":\"needsAction\",\"actions\":[]}").is_err());
        let missing_title = serde_json::json!({
            "outcome": "needsAction",
            "actions": [{"key": "bug", "kind": "createTask", "objective": "details"}]
        });
        assert!(parse_analysis(&missing_title.to_string()).is_err());
        let valid = serde_json::json!({
            "outcome": "needsAction",
            "actions": [{"key": "bug", "kind": "createTask", "title": "Bug", "objective": "details"}]
        });
        assert_eq!(parse_analysis(&valid.to_string()).unwrap().actions.len(), 1);
        let duplicate = serde_json::json!({
            "outcome": "needsAction",
            "actions": [
                {"key": "bug", "kind": "createTask", "title": "Bug", "objective": "one"},
                {"key": "bug", "kind": "createTask", "title": "Bug 2", "objective": "two"}
            ]
        });
        assert!(parse_analysis(&duplicate.to_string()).is_err());
    }

    #[test]
    fn invalid_severity_dismissal_and_scalar_evidence_are_protocol_errors() {
        assert!(parse_analysis("{\"outcome\":\"needsAction\",\"severity\":\"high\",\"actions\":[{\"key\":\"bug\",\"kind\":\"createTask\",\"title\":\"Bug\",\"objective\":\"details\"}]}").is_err());
        assert!(parse_analysis("{\"outcome\":\"notImportant\"}").is_err());
        assert!(parse_analysis("{\"outcome\":\"resolved\",\"verificationEvidence\":false}").is_err());
        assert!(parse_analysis("{\"outcome\":\"resolved\",\"verificationEvidence\":0}").is_err());
        assert!(parse_analysis("{\"outcome\":\"notImportant\",\"resolution\":\"expected retry\"}").is_ok());
    }

    #[test]
    fn report_placeholder_precedes_analysis_and_carries_source_links() {
        let problem = QueuedProblem::new(
            ProblemSource::Report,
            "Image fails".to_string(),
            "exit 125".to_string(),
            Some(280),
            Some(1665),
            Utc::now(),
            -1,
        );
        let body = placeholder_body(&problem, Some("budget_exhausted"));
        assert_eq!(body["outcome"], "analyzing");
        assert_eq!(body["severity"], "info");
        assert_eq!(body["sourceTaskId"], 280);
        assert_eq!(body["sourceRunId"], 1665);
        assert_eq!(body["analysisError"], "budget_exhausted");
        assert!(body["actions"].as_array().unwrap().is_empty());
    }

    #[test]
    fn log_sources_use_backend_camel_case_only_on_http() {
        let problem = QueuedProblem::new(
            ProblemSource::DaemonLog,
            "daemon failed".to_string(),
            "error".to_string(),
            None,
            None,
            Utc::now(),
            -1,
        );
        assert_eq!(finding_body(&problem, "needsAction", None)["source"], "daemonLog");
        assert_eq!(problem.source.as_str(), "daemon_log");
        assert_eq!(ProblemSource::from_api_str("acpLog"), ProblemSource::AcpLog);
        assert_eq!(ProblemSource::from_api_str("daemonLog"), ProblemSource::DaemonLog);
    }

    #[test]
    fn backend_evidence_is_redacted_by_sensitive_object_keys() {
        let mut problem = QueuedProblem::new(
            ProblemSource::Report,
            "title".to_string(),
            "excerpt".to_string(),
            None,
            None,
            Utc::now(),
            -1,
        );
        problem.evidence = serde_json::json!({
            "password": "hunter2",
            "nested": [{"authorization": "Basic zulu"}],
            "ordinary": "safe"
        });
        let body = finding_body(&problem, "needsAction", None);
        assert_eq!(body["evidence"]["password"], "[redacted]");
        assert_eq!(body["evidence"]["nested"][0]["authorization"], "[redacted]");
        assert_eq!(body["evidence"]["ordinary"], "safe");
        let serialized = body.to_string();
        assert!(!serialized.contains("hunter2"));
        assert!(!serialized.contains("zulu"));
    }

    #[test]
    fn remediation_uses_the_approved_snapshot() {
        let action = crate::client::DiagnosticAction {
            payload: serde_json::json!({
                "objective": "proposed",
                "risk": "proposed-risk",
                "writablePaths": ["/proposed"],
                "timeoutSecs": 900
            }),
            approved_objective: Some("approved".to_string()),
            approved_risk: Some("approved-risk".to_string()),
            timeout_secs: Some(60),
            writable_paths: Vec::new(),
            ..Default::default()
        };
        let payload = approved_payload(&action);
        assert_eq!(payload["objective"], "approved");
        assert_eq!(payload["risk"], "approved-risk");
        assert_eq!(payload["timeoutSecs"], 60);
        assert_eq!(payload["writablePaths"], serde_json::json!([]));
    }

    #[test]
    fn common_credentials_are_removed_before_llm_prompts() {
        assert_eq!(
            sanitize("authorization: \"Basic zulu\""),
            "authorization: \"[redacted]\""
        );
        assert_eq!(
            sanitize("{\n  \"authorization\": \"Basic zulu\"\n}"),
            "{\n  \"authorization\": \"[redacted]\"\n}"
        );
        let mut problem = QueuedProblem::new(
            ProblemSource::AcpLog,
            "apiKey=alpha".to_string(),
            "password=\"bravo\" token: charlie cookie: session=delta".to_string(),
            None,
            None,
            Utc::now(),
            -1,
        );
        problem.evidence = serde_json::json!({"authorization": "Basic zulu", "nested": [{"secret": "echo"}]});
        for prompt in [triage_prompt(&problem), analysis_prompt(&problem, false)] {
            for secret in ["alpha", "bravo", "charlie", "delta", "zulu", "echo"] {
                assert!(!prompt.contains(secret), "secret {secret} leaked: {prompt}");
            }
            assert!(prompt.contains("[redacted]"), "{prompt}");
        }
    }

    #[test]
    fn bearer_secrets_are_removed_from_evidence() {
        let body = sanitize("failed: Bearer secret-token\nnext");
        assert_eq!(body, "failed: Bearer [redacted]\nnext");
    }
}
