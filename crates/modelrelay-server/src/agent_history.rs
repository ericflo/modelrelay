//! Read-only history reader for the everlasting `pi-durable` orchestrator
//! sessions stored in PostgreSQL (`mr_agent_durable_entries`).
//!
//! Parses raw `pi-durable` entry records (`pi.user`, `pi.assistant`,
//! `pi.tool-result`, `pi.compaction`, `pi.system`) into turn-grouped timeline
//! items with full thinking/reasoning traces, tool call arguments & results,
//! input briefings, and per-step KV prefix-cache hit statistics.
//!
//! When the relay runs without PostgreSQL (or before any agent has created
//! `mr_agent_durable_entries`), gracefully synthesizes history from the latest
//! in-memory [`AgentStatusReport`].

use modelrelay_protocol::workload_api::{
    AgentCacheSummary, AgentHistoryItem, AgentHistoryResponse, AgentHistoryStep,
    AgentHistoryToolCall, AgentStatusReport, AgentTurnSummary,
};
use serde_json::Value;

/// Query options for `GET …/workload/agent/history`.
#[derive(Debug, Clone, Default)]
pub struct AgentHistoryQuery {
    /// Maximum timeline items to return (clamped to `1..=100`, default `20`).
    pub limit: usize,
    /// Return only items with `id < before_id` (cursor pagination).
    pub before_id: Option<i64>,
    /// Optional trigger/kind filter (`"poll"`, `"on_demand"`, `"manual"`, `"compaction"`).
    pub trigger: Option<String>,
    /// When `true`, return only turns that executed at least one tool call.
    pub only_tools: bool,
    /// Case-insensitive substring filter across response, thinking, tools, trigger, and briefing.
    pub query: Option<String>,
    /// Include full `briefing_text` in list items (default `false` to keep list responses compact).
    pub include_briefing: bool,
}

/// Optional PostgreSQL handle for reading `mr_agent_durable_entries`.
#[derive(Clone, Default)]
pub struct AgentHistoryStore {
    #[cfg(feature = "postgres")]
    pool: Option<sqlx::PgPool>,
}

impl std::fmt::Debug for AgentHistoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[cfg(feature = "postgres")]
        let has_pool = self.pool.is_some();
        #[cfg(not(feature = "postgres"))]
        let has_pool = false;
        f.debug_struct("AgentHistoryStore")
            .field("postgres_backed", &has_pool)
            .finish()
    }
}

impl AgentHistoryStore {
    /// Create an empty store (falls back to in-memory `AgentStatusReport`).
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            #[cfg(feature = "postgres")]
            pool: None,
        }
    }

    /// Create a PostgreSQL-backed store sharing the relay's `DATABASE_URL` pool.
    #[cfg(feature = "postgres")]
    #[must_use]
    pub const fn with_postgres(pool: sqlx::PgPool) -> Self {
        Self { pool: Some(pool) }
    }

    /// List paginated orchestrator history items (newest first).
    pub async fn list_history(
        &self,
        account_id: &str,
        query: &AgentHistoryQuery,
        fallback_report: Option<&AgentStatusReport>,
    ) -> AgentHistoryResponse {
        #[cfg(feature = "postgres")]
        if let Some(pool) = &self.pool {
            match list_history_postgres(pool, account_id, query).await {
                Ok(Some(resp)) => return resp,
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        account_id,
                        error = %err,
                        "failed to read mr_agent_durable_entries; falling back to status report"
                    );
                }
            }
        }

        history_from_report(account_id, query, fallback_report)
    }

    /// Load one complete untruncated turn or compaction item by its durable entry ID.
    pub async fn get_item(
        &self,
        account_id: &str,
        entry_id: i64,
        fallback_report: Option<&AgentStatusReport>,
    ) -> Option<AgentHistoryItem> {
        #[cfg(feature = "postgres")]
        if let Some(pool) = &self.pool {
            match get_item_postgres(pool, account_id, entry_id).await {
                Ok(Some(item)) => return Some(item),
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        account_id,
                        entry_id,
                        error = %err,
                        "failed to fetch agent history detail from Postgres"
                    );
                }
            }
        }

        let all = history_from_report(
            account_id,
            &AgentHistoryQuery {
                limit: 100,
                include_briefing: true,
                ..AgentHistoryQuery::default()
            },
            fallback_report,
        );
        all.items.into_iter().find(|item| item.id == entry_id)
    }
}

#[cfg(feature = "postgres")]
fn is_undefined_table(err: &sqlx::Error) -> bool {
    err.as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .is_some_and(|code| code == "42P01")
}

#[cfg(feature = "postgres")]
async fn list_history_postgres(
    pool: &sqlx::PgPool,
    account_id: &str,
    query: &AgentHistoryQuery,
) -> Result<Option<AgentHistoryResponse>, sqlx::Error> {
    let total_entries: i64 = match sqlx::query_scalar(
        "SELECT COUNT(*) FROM mr_agent_durable_entries WHERE namespace = $1 AND conversation_id = 1",
    )
    .bind(account_id)
    .fetch_one(pool)
    .await
    {
        Ok(count) => count,
        Err(err) if is_undefined_table(&err) => return Ok(None),
        Err(err) => return Err(err),
    };

    if total_entries == 0 {
        return Ok(None);
    }

    let limit = query.limit.clamp(1, 100);
    let has_filter = query
        .trigger
        .as_deref()
        .is_some_and(|t| !t.is_empty() && t != "all")
        || query.only_tools
        || query.query.as_deref().is_some_and(|q| !q.trim().is_empty());

    // Fetch a generous recent window of raw durable entries so turn grouping
    // stays exact and aggregate cache telemetry reflects recent behavior.
    let fetch_rows: i64 = if has_filter {
        2_000
    } else {
        i64::try_from((limit * 10).clamp(250, 1_500)).unwrap_or(1_500)
    };

    let rows: Vec<(i64, String)> = if let Some(before_id) = query.before_id {
        sqlx::query_as(
            "SELECT id, record FROM mr_agent_durable_entries \
             WHERE namespace = $1 AND conversation_id = 1 AND id < $2 \
             ORDER BY id DESC LIMIT $3",
        )
        .bind(account_id)
        .bind(before_id)
        .bind(fetch_rows)
        .fetch_all(pool)
        .await?
    } else {
        sqlx::query_as(
            "SELECT id, record FROM mr_agent_durable_entries \
             WHERE namespace = $1 AND conversation_id = 1 \
             ORDER BY id DESC LIMIT $2",
        )
        .bind(account_id)
        .bind(fetch_rows)
        .fetch_all(pool)
        .await?
    };

    let reached_start = i64::try_from(rows.len()).unwrap_or(0) < fetch_rows;
    let oldest_fetched_id = rows.last().map(|(id, _)| *id);

    // Reverse into chronological ascending order for grouping.
    let mut ascending = rows;
    ascending.reverse();

    let (mut items, cache_summary) =
        parse_durable_entries(&ascending, false, query.include_briefing);

    // If we sliced mid-history, drop any partial orphan prefix before the first
    // `pi.user`/`pi.compaction` unless we reached the beginning of the log.
    if !reached_start && items.len() > 1 {
        items.remove(0);
    }

    // Newest first for browsing.
    items.reverse();

    let filtered: Vec<AgentHistoryItem> = items
        .into_iter()
        .filter(|item| matches_query(item, query))
        .collect();

    let mut page_items = filtered;
    let truncated_page = page_items.len() > limit;
    if truncated_page {
        page_items.truncate(limit);
    }

    let has_more = truncated_page || !reached_start;
    let next_before_id = if has_more {
        page_items.last().map(|item| item.id).or(oldest_fetched_id)
    } else {
        None
    };

    Ok(Some(AgentHistoryResponse {
        account_id: account_id.to_string(),
        source: "postgres".to_string(),
        total_entries: u64::try_from(total_entries).unwrap_or(0),
        has_more,
        next_before_id,
        cache_summary,
        items: page_items,
    }))
}

#[cfg(feature = "postgres")]
async fn get_item_postgres(
    pool: &sqlx::PgPool,
    account_id: &str,
    entry_id: i64,
) -> Result<Option<AgentHistoryItem>, sqlx::Error> {
    // Grab the anchor row plus the following rows belonging to the same turn
    // (stopping once we hit the next `pi.user` or `pi.compaction`).
    let rows: Vec<(i64, String)> = match sqlx::query_as(
        "SELECT id, record FROM mr_agent_durable_entries \
         WHERE namespace = $1 AND conversation_id = 1 AND id >= $2 \
         ORDER BY id ASC LIMIT 80",
    )
    .bind(account_id)
    .bind(entry_id)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(err) if is_undefined_table(&err) => return Ok(None),
        Err(err) => return Err(err),
    };

    let Some((first_id, _)) = rows.first() else {
        return Ok(None);
    };
    if *first_id != entry_id {
        return Ok(None);
    }

    // Include up to the next turn/compaction boundary (exclusive).
    // When `pi-durable` auto-compacts immediately after `pi.user` (before any
    // `pi.assistant` response for that turn), keep reading past that pre-turn
    // compaction so all assistant/tool steps belonging to `entry_id` are included.
    let anchor_kind = rows
        .first()
        .and_then(|(_, raw)| serde_json::from_str::<Value>(raw).ok())
        .and_then(|v| v.get("kind").and_then(Value::as_str).map(ToOwned::to_owned));
    let mut saw_assistant = false;
    let mut slice = Vec::with_capacity(rows.len());
    for (idx, (id, record)) in rows.into_iter().enumerate() {
        if idx > 0 {
            if anchor_kind.as_deref() == Some("pi.compaction") {
                break;
            }
            let kind = serde_json::from_str::<Value>(&record)
                .ok()
                .and_then(|v| v.get("kind").and_then(Value::as_str).map(ToOwned::to_owned));
            match kind.as_deref() {
                Some("pi.user") => break,
                Some("pi.compaction") if saw_assistant => break,
                Some("pi.assistant") => saw_assistant = true,
                _ => {}
            }
        }
        slice.push((id, record));
    }

    let (items, _) = parse_durable_entries(&slice, true, true);
    Ok(items.into_iter().find(|item| item.id == entry_id))
}

/// Group chronological `(id, json_record)` durable entries into structured
/// timeline items (`"turn"` and `"compaction"`) and aggregate cache telemetry.
///
/// When `include_full_steps` is `false` (list view), step bodies are omitted
/// and `thinking_preview` is truncated to keep list responses lightweight; when
/// `true` (detail view), every step includes full thinking text, tool arguments,
/// tool results, and full input briefing text.
#[must_use]
pub fn parse_durable_entries(
    rows: &[(i64, String)],
    include_full_steps: bool,
    include_briefing: bool,
) -> (Vec<AgentHistoryItem>, AgentCacheSummary) {
    let mut items: Vec<AgentHistoryItem> = Vec::new();
    let mut summary = AgentCacheSummary::default();
    let mut active_turn_idx: Option<usize> = None;
    let mut expect_baseline_system = true;

    for (id, raw) in rows {
        let Ok(doc) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        let kind = doc.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "pi.user" => {
                if let Some(prev_idx) = active_turn_idx
                    && let Some(prev) = items.get_mut(prev_idx)
                {
                    prev.in_progress = false;
                }
                items.push(build_user_turn_item(*id, &doc, include_briefing));
                active_turn_idx = Some(items.len() - 1);
            }
            "pi.compaction" => {
                expect_baseline_system = true;
                let compaction = build_compaction_item(*id, &doc);
                if let Some(turn_idx) = active_turn_idx
                    && items
                        .get(turn_idx)
                        .is_some_and(|turn| turn.kind == "turn" && turn.llm_call_count == 0)
                {
                    // Pre-response auto-compaction fired after `pi.user` was appended
                    // and before the model responded. Place the compaction right before
                    // this turn and keep `active_turn_idx` pointing to the turn so its
                    // upcoming assistant/tool steps attach cleanly.
                    items.insert(turn_idx, compaction);
                    active_turn_idx = Some(turn_idx + 1);
                } else {
                    if let Some(turn_idx) = active_turn_idx
                        && let Some(turn) = items.get_mut(turn_idx)
                    {
                        turn.in_progress = false;
                    }
                    items.push(compaction);
                    active_turn_idx = None;
                }
            }
            "pi.system" => {
                let is_baseline = expect_baseline_system;
                expect_baseline_system = false;
                if !is_baseline {
                    summary.system_prompt_mutations += 1;
                    if let Some(current) = active_turn_idx.and_then(|idx| items.get_mut(idx)) {
                        current.system_mutated = true;
                        current.end_entry_id = *id;
                        if include_full_steps {
                            current.steps.push(build_system_step(*id, &doc));
                        }
                    }
                }
            }
            "pi.assistant" => {
                expect_baseline_system = false;
                let step = build_assistant_step(*id, &doc, include_full_steps);
                summary.total_calls += 1;
                summary.total_input_tokens += step.input_tokens;
                summary.total_cache_read_tokens += step.cache_read_tokens;
                summary.total_output_tokens += step.output_tokens;
                summary.total_reasoning_tokens += step.reasoning_tokens;
                if let Some(current) = active_turn_idx.and_then(|idx| items.get_mut(idx)) {
                    apply_assistant_step(current, step, include_full_steps);
                }
            }
            "pi.tool-result" => {
                let step = build_tool_result_step(*id, &doc, include_full_steps);
                if let Some(current) = active_turn_idx.and_then(|idx| items.get_mut(idx)) {
                    apply_tool_result_step(current, *id, step, include_full_steps);
                }
            }
            _ => {}
        }
    }

    summary.overall_cache_hit_pct =
        cache_hit_pct(summary.total_cache_read_tokens, summary.total_input_tokens);

    // Only the very last item can still be actively in progress.
    if items.len() > 1 {
        let last_idx = items.len() - 1;
        for item in &mut items[..last_idx] {
            item.in_progress = false;
        }
    }

    for item in &mut items {
        if item.kind == "turn" {
            item.cache_hit_pct = cache_hit_pct(item.cache_read_tokens, item.input_tokens);
            if !include_full_steps {
                item.response_text = truncate_chars(&item.response_text, 4_000);
            }
        }
    }

    (items, summary)
}

fn apply_tool_result_step(
    current: &mut AgentHistoryItem,
    id: i64,
    step: AgentHistoryStep,
    include_full_steps: bool,
) {
    current.end_entry_id = id;
    if step.timestamp_ms.is_some() {
        current.finished_at_ms = step.timestamp_ms;
    }
    if step.is_error == Some(true) {
        current.has_error = true;
    }
    current.in_progress = true;
    if include_full_steps {
        current.steps.push(step);
    }
}

fn build_user_turn_item(id: i64, doc: &Value, include_briefing: bool) -> AgentHistoryItem {
    let first = doc
        .get("model")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let timestamp_ms = first
        .and_then(|m| m.get("timestamp"))
        .and_then(Value::as_u64);
    let content = first.map(extract_message_text).unwrap_or_default();
    let (trigger_kind, trigger_summary) = parse_briefing_trigger(&content);
    let briefing_bytes = content.len();

    AgentHistoryItem {
        id,
        end_entry_id: id,
        kind: "turn".to_string(),
        timestamp_ms,
        finished_at_ms: timestamp_ms,
        trigger_kind,
        trigger_summary,
        model_id: None,
        briefing_text: include_briefing.then_some(content),
        briefing_bytes,
        thinking_preview: None,
        thinking_chars: 0,
        response_text: String::new(),
        tool_names: Vec::new(),
        tool_call_count: 0,
        llm_call_count: 0,
        has_error: false,
        in_progress: true,
        system_mutated: false,
        input_tokens: 0,
        cache_read_tokens: 0,
        output_tokens: 0,
        reasoning_tokens: 0,
        cache_hit_pct: None,
        steps: Vec::new(),
        head_entry_id: None,
    }
}

fn build_compaction_item(id: i64, doc: &Value) -> AgentHistoryItem {
    let first = doc
        .get("model")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let timestamp_ms = first
        .and_then(|m| m.get("timestamp"))
        .and_then(Value::as_u64);
    let summary_text = first.map(extract_message_text).unwrap_or_default();
    let head_entry_id = doc.get("head").and_then(Value::as_i64);

    AgentHistoryItem {
        id,
        end_entry_id: id,
        kind: "compaction".to_string(),
        timestamp_ms,
        finished_at_ms: timestamp_ms,
        trigger_kind: "compaction".to_string(),
        trigger_summary: head_entry_id.map_or_else(
            || "Session compacted".to_string(),
            |head| format!("Session compacted (new head #{head})"),
        ),
        model_id: None,
        briefing_text: None,
        briefing_bytes: 0,
        thinking_preview: None,
        thinking_chars: 0,
        response_text: summary_text,
        tool_names: Vec::new(),
        tool_call_count: 0,
        llm_call_count: 0,
        has_error: false,
        in_progress: false,
        system_mutated: false,
        input_tokens: 0,
        cache_read_tokens: 0,
        output_tokens: 0,
        reasoning_tokens: 0,
        cache_hit_pct: None,
        steps: Vec::new(),
        head_entry_id,
    }
}

fn build_system_step(id: i64, doc: &Value) -> AgentHistoryStep {
    let first = doc
        .get("model")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let timestamp_ms = first
        .and_then(|m| m.get("timestamp"))
        .and_then(Value::as_u64);
    let sections_summary = first
        .and_then(|m| m.get("sections"))
        .and_then(Value::as_object)
        .map_or_else(
            || "System prompt updated mid-session".to_string(),
            |obj| {
                let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
                format!("System prompt mutated section(s): {}", keys.join(", "))
            },
        );

    AgentHistoryStep {
        entry_id: id,
        role: "system".to_string(),
        timestamp_ms,
        model_id: None,
        thinking: None,
        thinking_chars: 0,
        text: Some(sections_summary),
        tool_calls: Vec::new(),
        tool_call_id: None,
        tool_name: None,
        is_error: None,
        input_tokens: 0,
        cache_read_tokens: 0,
        output_tokens: 0,
        reasoning_tokens: 0,
        cache_hit_pct: None,
    }
}

fn extract_assistant_content(
    first: Option<&Value>,
    include_full: bool,
) -> (Vec<String>, Vec<String>, Vec<AgentHistoryToolCall>) {
    let mut thinking_parts = Vec::new();
    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();

    if let Some(content) = first
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    {
        for part in content {
            match part.get("type").and_then(Value::as_str) {
                Some("thinking") => {
                    if let Some(t) = part.get("thinking").and_then(Value::as_str)
                        && !t.trim().is_empty()
                    {
                        thinking_parts.push(t.trim().to_string());
                    }
                }
                Some("text") => {
                    if let Some(t) = part.get("text").and_then(Value::as_str)
                        && !t.trim().is_empty()
                    {
                        text_parts.push(t.trim().to_string());
                    }
                }
                Some("toolCall") => {
                    let name = part
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string();
                    let call_id = part
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let arguments_json = if include_full {
                        part.get("arguments")
                            .and_then(|v| serde_json::to_string_pretty(v).ok())
                            .unwrap_or_else(|| "{}".to_string())
                    } else {
                        String::new()
                    };
                    tool_calls.push(AgentHistoryToolCall {
                        id: call_id,
                        name,
                        arguments_json,
                    });
                }
                _ => {}
            }
        }
    }

    (thinking_parts, text_parts, tool_calls)
}

fn build_assistant_step(id: i64, doc: &Value, include_full: bool) -> AgentHistoryStep {
    let first = doc
        .get("model")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let timestamp_ms = first
        .and_then(|m| m.get("timestamp"))
        .and_then(Value::as_u64);
    let model_id = first
        .and_then(|m| m.get("model"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let stop_reason = first
        .and_then(|m| m.get("stopReason"))
        .and_then(Value::as_str);
    let error_msg = first
        .and_then(|m| m.get("errorMessage"))
        .and_then(Value::as_str);

    let usage = first.and_then(|m| m.get("usage"));
    let input_tokens = usage
        .and_then(|u| u.get("input"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read_tokens = usage
        .and_then(|u| u.get("cacheRead"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .and_then(|u| u.get("output"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_tokens = usage
        .and_then(|u| u.get("reasoning"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_hit_pct = cache_hit_pct(cache_read_tokens, input_tokens);

    let (thinking_parts, mut text_parts, tool_calls) =
        extract_assistant_content(first, include_full);

    if let Some(err) = error_msg
        && !err.trim().is_empty()
    {
        text_parts.push(format!("Error: {err}"));
    }

    let full_thinking = thinking_parts.join("\n\n");
    let thinking_chars = full_thinking.chars().count();
    let thinking = if full_thinking.is_empty() {
        None
    } else if include_full {
        Some(full_thinking)
    } else {
        Some(truncate_chars(&full_thinking, 600))
    };

    let text_joined = text_parts.join("\n").trim().to_string();

    AgentHistoryStep {
        entry_id: id,
        role: "assistant".to_string(),
        timestamp_ms,
        model_id,
        thinking,
        thinking_chars,
        text: (!text_joined.is_empty()).then_some(text_joined),
        tool_calls,
        tool_call_id: None,
        tool_name: None,
        is_error: (stop_reason == Some("error") || error_msg.is_some()).then_some(true),
        input_tokens,
        cache_read_tokens,
        output_tokens,
        reasoning_tokens,
        cache_hit_pct,
    }
}

fn build_tool_result_step(id: i64, doc: &Value, include_full: bool) -> AgentHistoryStep {
    let first = doc
        .get("model")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let timestamp_ms = first
        .and_then(|m| m.get("timestamp"))
        .and_then(Value::as_u64);
    let tool_call_id = first
        .and_then(|m| m.get("toolCallId"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let tool_name = first
        .and_then(|m| m.get("toolName"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let is_error = first
        .and_then(|m| m.get("isError"))
        .and_then(Value::as_bool);
    let raw_text = first.map(extract_message_text).unwrap_or_default();
    let text = if raw_text.is_empty() {
        None
    } else if include_full {
        Some(raw_text)
    } else {
        Some(truncate_chars(&raw_text, 400))
    };

    AgentHistoryStep {
        entry_id: id,
        role: "tool_result".to_string(),
        timestamp_ms,
        model_id: None,
        thinking: None,
        thinking_chars: 0,
        text,
        tool_calls: Vec::new(),
        tool_call_id,
        tool_name,
        is_error,
        input_tokens: 0,
        cache_read_tokens: 0,
        output_tokens: 0,
        reasoning_tokens: 0,
        cache_hit_pct: None,
    }
}

fn apply_assistant_step(
    turn: &mut AgentHistoryItem,
    step: AgentHistoryStep,
    include_full_steps: bool,
) {
    turn.end_entry_id = step.entry_id;
    if step.timestamp_ms.is_some() {
        turn.finished_at_ms = step.timestamp_ms;
    }
    if step.model_id.is_some() {
        turn.model_id.clone_from(&step.model_id);
    }
    turn.llm_call_count += 1;
    turn.input_tokens += step.input_tokens;
    turn.cache_read_tokens += step.cache_read_tokens;
    turn.output_tokens += step.output_tokens;
    turn.reasoning_tokens += step.reasoning_tokens;
    turn.thinking_chars += step.thinking_chars;
    if turn.thinking_preview.is_none()
        && let Some(ref th) = step.thinking
    {
        turn.thinking_preview = Some(truncate_chars(th, 600));
    }
    if let Some(ref txt) = step.text
        && !txt.is_empty()
    {
        turn.response_text.clone_from(txt);
    }
    for tc in &step.tool_calls {
        turn.tool_names.push(tc.name.clone());
    }
    turn.tool_call_count += step.tool_calls.len();
    if step.is_error == Some(true) {
        turn.has_error = true;
    }
    // If this assistant step called tools, the turn is still waiting on tool results.
    turn.in_progress = !step.tool_calls.is_empty();
    if include_full_steps {
        turn.steps.push(step);
    }
}

fn extract_message_text(msg: &Value) -> String {
    match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|part| {
                if part.get("type").and_then(Value::as_str) == Some("text") {
                    part.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn parse_briefing_trigger(briefing: &str) -> (String, String) {
    let first_line = briefing.lines().next().unwrap_or("").trim();
    if let Some(start) = first_line.find('[')
        && let Some(end) = first_line[start + 1..].rfind(']')
    {
        let tag = &first_line[start + 1..start + 1 + end];
        if let Some(rest) = tag
            .strip_prefix("ON-DEMAND UNFIT REQUEST:")
            .or_else(|| tag.strip_prefix("ON-DEMAND SCALE-UP:"))
            .or_else(|| tag.strip_prefix("ON-DEMAND FLEET:"))
        {
            return (
                "on_demand".to_string(),
                format!("On-demand: {}", rest.trim()),
            );
        }
        if let Some(rest) = tag.strip_prefix("MANUAL TRIGGER:") {
            return ("manual".to_string(), format!("Manual: {}", rest.trim()));
        }
        if tag.starts_with("PERIODIC POLL") {
            return (
                "poll".to_string(),
                tag.replace("PERIODIC POLL", "Periodic poll"),
            );
        }
        return ("poll".to_string(), tag.to_string());
    }
    ("poll".to_string(), "Orchestration turn".to_string())
}

fn matches_query(item: &AgentHistoryItem, query: &AgentHistoryQuery) -> bool {
    if let Some(ref trigger) = query.trigger {
        let t = trigger.trim();
        if !t.is_empty() && t != "all" && item.trigger_kind != t && item.kind != t {
            return false;
        }
    }
    if query.only_tools && item.tool_call_count == 0 {
        return false;
    }
    if let Some(ref raw_q) = query.query {
        let needle = raw_q.trim().to_ascii_lowercase();
        if !needle.is_empty() {
            let hay = [
                item.trigger_summary.as_str(),
                item.response_text.as_str(),
                item.thinking_preview.as_deref().unwrap_or(""),
                item.model_id.as_deref().unwrap_or(""),
                item.briefing_text.as_deref().unwrap_or(""),
            ]
            .iter()
            .any(|s| s.to_ascii_lowercase().contains(&needle))
                || item
                    .tool_names
                    .iter()
                    .any(|name| name.to_ascii_lowercase().contains(&needle));
            if !hay {
                return false;
            }
        }
    }
    true
}

fn report_turn_to_history_item(synthetic_id: i64, turn: &AgentTurnSummary) -> AgentHistoryItem {
    let cache_hit_pct = cache_hit_pct(turn.cache_read_tokens, turn.input_tokens);
    let tool_names: Vec<String> = turn.tool_calls.iter().map(|tc| tc.name.clone()).collect();
    let has_error = turn.error.is_some() || turn.tool_calls.iter().any(|tc| !tc.ok);
    let thinking_chars = turn
        .thinking_summary
        .as_ref()
        .map_or(0, |s| s.chars().count());

    let assistant_calls: Vec<AgentHistoryToolCall> = turn
        .tool_calls
        .iter()
        .enumerate()
        .map(|(tc_idx, tc)| AgentHistoryToolCall {
            id: format!("tc-{tc_idx}"),
            name: tc.name.clone(),
            arguments_json: tc.args_summary.clone(),
        })
        .collect();

    let mut steps = Vec::with_capacity(1 + turn.tool_calls.len());
    steps.push(AgentHistoryStep {
        entry_id: synthetic_id,
        role: "assistant".to_string(),
        timestamp_ms: Some(turn.finished_at.saturating_mul(1000)),
        model_id: Some(turn.model_id.clone()),
        thinking: turn.thinking_summary.clone(),
        thinking_chars,
        text: Some(turn.decision_summary.clone()),
        tool_calls: assistant_calls,
        tool_call_id: None,
        tool_name: None,
        is_error: turn.error.is_some().then_some(true),
        input_tokens: turn.input_tokens,
        cache_read_tokens: turn.cache_read_tokens,
        output_tokens: turn.output_tokens,
        reasoning_tokens: turn.reasoning_tokens,
        cache_hit_pct,
    });
    for (tc_idx, tc) in turn.tool_calls.iter().enumerate() {
        steps.push(AgentHistoryStep {
            entry_id: synthetic_id,
            role: "tool_result".to_string(),
            timestamp_ms: Some(turn.finished_at.saturating_mul(1000)),
            model_id: None,
            thinking: None,
            thinking_chars: 0,
            text: Some(tc.result_summary.clone()),
            tool_calls: Vec::new(),
            tool_call_id: Some(format!("tc-{tc_idx}")),
            tool_name: Some(tc.name.clone()),
            is_error: Some(!tc.ok),
            input_tokens: 0,
            cache_read_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            cache_hit_pct: None,
        });
    }

    AgentHistoryItem {
        id: synthetic_id,
        end_entry_id: synthetic_id,
        kind: "turn".to_string(),
        timestamp_ms: Some(turn.started_at.saturating_mul(1000)),
        finished_at_ms: Some(turn.finished_at.saturating_mul(1000)),
        trigger_kind: turn.trigger_kind.clone(),
        trigger_summary: turn.trigger_summary.clone(),
        model_id: Some(turn.model_id.clone()),
        briefing_text: None,
        briefing_bytes: 0,
        thinking_preview: turn.thinking_summary.clone(),
        thinking_chars,
        response_text: turn.decision_summary.clone(),
        tool_names,
        tool_call_count: turn.tool_calls.len(),
        llm_call_count: 1,
        has_error,
        in_progress: false,
        system_mutated: false,
        input_tokens: turn.input_tokens,
        cache_read_tokens: turn.cache_read_tokens,
        output_tokens: turn.output_tokens,
        reasoning_tokens: turn.reasoning_tokens,
        cache_hit_pct,
        steps,
        head_entry_id: None,
    }
}

fn history_from_report(
    account_id: &str,
    query: &AgentHistoryQuery,
    report: Option<&AgentStatusReport>,
) -> AgentHistoryResponse {
    let Some(report) = report else {
        return AgentHistoryResponse {
            account_id: account_id.to_string(),
            source: "memory".to_string(),
            total_entries: 0,
            has_more: false,
            next_before_id: None,
            cache_summary: AgentCacheSummary::default(),
            items: Vec::new(),
        };
    };

    let limit = query.limit.clamp(1, 100);
    let mut cache_summary = AgentCacheSummary::default();
    let total = report.recent_turns.len();
    let mut items = Vec::with_capacity(total);

    for (idx, turn) in report.recent_turns.iter().enumerate() {
        let synthetic_id = i64::try_from(total.saturating_sub(idx)).unwrap_or(1);
        if let Some(before_id) = query.before_id
            && synthetic_id >= before_id
        {
            continue;
        }
        cache_summary.total_calls += 1;
        cache_summary.total_input_tokens += turn.input_tokens;
        cache_summary.total_cache_read_tokens += turn.cache_read_tokens;
        cache_summary.total_output_tokens += turn.output_tokens;
        cache_summary.total_reasoning_tokens += turn.reasoning_tokens;

        let item = report_turn_to_history_item(synthetic_id, turn);
        if matches_query(&item, query) {
            items.push(item);
        }
    }

    cache_summary.overall_cache_hit_pct = cache_hit_pct(
        cache_summary.total_cache_read_tokens,
        cache_summary.total_input_tokens,
    );

    let has_more = items.len() > limit;
    if has_more {
        items.truncate(limit);
    }
    let next_before_id = has_more.then(|| items.last().map(|i| i.id)).flatten();

    AgentHistoryResponse {
        account_id: account_id.to_string(),
        source: "memory".to_string(),
        total_entries: u64::try_from(total).unwrap_or(0),
        has_more,
        next_before_id,
        cache_summary,
        items,
    }
}

#[allow(clippy::cast_precision_loss)]
fn cache_hit_pct(cache_read_tokens: u64, input_tokens: u64) -> Option<f64> {
    let total_prompt = cache_read_tokens.saturating_add(input_tokens);
    (total_prompt > 0).then(|| round1((cache_read_tokens as f64 / total_prompt as f64) * 100.0))
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fleet_events_appear_in_on_demand_history() {
        assert_eq!(
            parse_briefing_trigger(
                "=== MODELRELAY WORKLOAD BRIEFING [ON-DEMAND FLEET: acme/chat] ==="
            ),
            ("on_demand".into(), "On-demand: acme/chat".into())
        );
    }

    fn sample_rows() -> Vec<(i64, String)> {
        vec![
            (
                7,
                json!({
                    "kind": "pi.user",
                    "model": [{
                        "role": "user",
                        "content": "=== MODELRELAY WORKLOAD BRIEFING [ON-DEMAND UNFIT REQUEST: acme/coder] ===\nCurrent Time: 2026-12-13T06:00:00Z",
                        "timestamp": 1_797_143_840_000_u64
                    }]
                })
                .to_string(),
            ),
            (
                10,
                json!({
                    "kind": "pi.system",
                    "model": [{"role": "system", "content": "", "sections": {"orchestrator_role": "static"}, "timestamp": 1_797_143_841_000_u64}]
                })
                .to_string(),
            ),
            (
                11,
                json!({
                    "kind": "pi.assistant",
                    "model": [{
                        "role": "assistant",
                        "model": "Qwen4-35B-A3B",
                        "timestamp": 1_797_143_850_000_u64,
                        "usage": {"input": 10000, "cacheRead": 0, "output": 1200, "reasoning": 950},
                        "content": [
                            {"type": "thinking", "thinking": "Queue is building on acme/coder; checking offers first."},
                            {"type": "toolCall", "id": "call_1", "name": "spin_up_instance", "arguments": {"model_id": "acme/coder", "cloud": "runpod"}}
                        ]
                    }]
                })
                .to_string(),
            ),
            (
                13,
                json!({
                    "kind": "pi.tool-result",
                    "model": [{
                        "role": "toolResult",
                        "toolCallId": "call_1",
                        "toolName": "spin_up_instance",
                        "isError": false,
                        "timestamp": 1_797_143_851_000_u64,
                        "content": [{"type": "text", "text": "{\"id\":\"inst-1\",\"state\":\"provisioning\"}"}]
                    }]
                })
                .to_string(),
            ),
            (
                15,
                json!({
                    "kind": "pi.assistant",
                    "model": [{
                        "role": "assistant",
                        "model": "Qwen4-35B-A3B",
                        "timestamp": 1_797_143_860_000_u64,
                        "usage": {"input": 300, "cacheRead": 11200, "output": 500, "reasoning": 320},
                        "content": [
                            {"type": "thinking", "thinking": "Instance inst-1 is provisioning; ready to report."},
                            {"type": "text", "text": "Launched RunPod instance inst-1 for acme/coder."}
                        ]
                    }]
                })
                .to_string(),
            ),
            (
                20,
                json!({
                    "kind": "pi.compaction",
                    "head": 15,
                    "model": [{
                        "role": "user",
                        "timestamp": 1_797_144_000_000_u64,
                        "content": [{"type": "text", "text": "Summary: launched inst-1 for acme/coder."}]
                    }]
                })
                .to_string(),
            ),
            (
                21,
                json!({
                    "kind": "pi.system",
                    "model": [{"role": "system", "content": "", "sections": {"orchestrator_role": "static"}, "timestamp": 1_797_144_001_000_u64}]
                })
                .to_string(),
            ),
        ]
    }

    #[test]
    fn parses_multistep_thinking_tool_calls_compactions_and_cache_stats() {
        let rows = sample_rows();

        let (items, summary) = parse_durable_entries(&rows, true, true);
        assert_eq!(items.len(), 2);
        assert_eq!(summary.total_calls, 2);
        assert_eq!(summary.total_reasoning_tokens, 1270);
        // Baseline system + post-compaction baseline must NOT count as mutations!
        assert_eq!(summary.system_prompt_mutations, 0);

        let turn = &items[0];
        assert_eq!(turn.kind, "turn");
        assert_eq!(turn.trigger_kind, "on_demand");
        assert_eq!(turn.trigger_summary, "On-demand: acme/coder");
        assert_eq!(turn.tool_names, vec!["spin_up_instance"]);
        assert_eq!(turn.steps.len(), 3);
        assert_eq!(
            turn.steps[0].thinking.as_deref(),
            Some("Queue is building on acme/coder; checking offers first.")
        );
        assert_eq!(turn.steps[1].role, "tool_result");
        assert_eq!(turn.steps[2].cache_hit_pct, Some(97.4));
        assert_eq!(
            turn.response_text,
            "Launched RunPod instance inst-1 for acme/coder."
        );
        assert!(
            turn.briefing_text
                .as_deref()
                .unwrap()
                .contains("acme/coder")
        );

        let compaction = &items[1];
        assert_eq!(compaction.kind, "compaction");
        assert_eq!(compaction.head_entry_id, Some(15));
        assert!(compaction.response_text.contains("launched inst-1"));
    }

    fn row(id: i64, value: &Value) -> (i64, String) {
        (id, value.to_string())
    }

    fn pre_response_compaction_rows() -> Vec<(i64, String)> {
        vec![
            row(
                204,
                &json!({"kind": "pi.user", "model": [{"role": "user", "content": "=== MODELRELAY WORKLOAD BRIEFING [PERIODIC POLL (2m30s)] ===", "timestamp": 1_797_147_781_000_u64}]}),
            ),
            row(
                207,
                &json!({"kind": "pi.compaction", "head": 198, "model": [{"role": "user", "timestamp": 1_797_147_800_000_u64, "content": [{"type": "text", "text": "Pre-turn compaction"}]}]}),
            ),
            row(
                208,
                &json!({"kind": "pi.system", "model": [{"role": "system", "content": "", "sections": {"orchestrator_role": "static"}, "timestamp": 1_797_147_801_000_u64}]}),
            ),
            row(
                209,
                &json!({
                    "kind": "pi.assistant",
                    "model": [{
                        "role": "assistant", "model": "Qwen4-35B-A3B", "timestamp": 1_797_147_810_000_u64,
                        "usage": {"input": 30000, "cacheRead": 0, "output": 800, "reasoning": 600},
                        "content": [
                            {"type": "thinking", "thinking": "Inspecting booted instance before launching."},
                            {"type": "toolCall", "id": "call_a", "name": "inspect_instance", "arguments": {"instance_id": "abc"}}
                        ]
                    }]
                }),
            ),
            row(
                211,
                &json!({"kind": "pi.tool-result", "model": [{"role": "toolResult", "toolCallId": "call_a", "toolName": "inspect_instance", "isError": false, "timestamp": 1_797_147_811_000_u64, "content": [{"type": "text", "text": "{\"state\":\"ready\"}"}]}]}),
            ),
            row(
                215,
                &json!({
                    "kind": "pi.assistant",
                    "model": [{
                        "role": "assistant", "model": "Qwen4-35B-A3B", "timestamp": 1_797_147_820_000_u64,
                        "usage": {"input": 500, "cacheRead": 31000, "output": 300, "reasoning": 200},
                        "content": [
                            {"type": "thinking", "thinking": "All healthy now."},
                            {"type": "text", "text": "Fleet healthy; no further changes."}
                        ]
                    }]
                }),
            ),
            row(
                221,
                &json!({"kind": "pi.compaction", "head": 209, "model": [{"role": "user", "timestamp": 1_797_147_830_000_u64, "content": [{"type": "text", "text": "Post-turn compaction"}]}]}),
            ),
            row(
                223,
                &json!({"kind": "pi.user", "model": [{"role": "user", "content": "=== MODELRELAY WORKLOAD BRIEFING [ON-DEMAND UNFIT REQUEST: gemma-4-31b-it] ===", "timestamp": 1_797_147_990_000_u64}]}),
            ),
            row(
                226,
                &json!({"kind": "pi.system", "model": [{"role": "system", "content": "", "sections": {"orchestrator_role": "static"}, "timestamp": 1_797_147_991_000_u64}]}),
            ),
        ]
    }

    #[test]
    fn attaches_steps_across_pre_response_compaction_and_ignores_post_compaction_baseline() {
        let rows = pre_response_compaction_rows();

        let (items, summary) = parse_durable_entries(&rows, true, true);
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].kind, "compaction");
        assert_eq!(items[0].id, 207);
        assert_eq!(items[1].kind, "turn");
        assert_eq!(items[1].id, 204);
        assert_eq!(items[1].llm_call_count, 2);
        assert_eq!(items[1].tool_names, vec!["inspect_instance"]);
        assert_eq!(items[1].steps.len(), 3);
        assert_eq!(items[1].response_text, "Fleet healthy; no further changes.");
        assert!(!items[1].in_progress);
        assert_eq!(items[2].kind, "compaction");
        assert_eq!(items[2].id, 221);
        assert_eq!(items[3].kind, "turn");
        assert_eq!(items[3].id, 223);
        assert_eq!(summary.system_prompt_mutations, 0);
    }
}
