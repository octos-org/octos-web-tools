//! Generic 3-verb MCP workflow driver (`op: prepare | next | finalize`) for `octos-web-tools`.
//!
//! Supports two workflows driven by `octos-harness`'s domain-agnostic `workflow_run`:
//! - `deep_research`: multi-angle web search, parallel polite page reading, reference chasing,
//!   site crawl, and map-reduce cited report synthesis (packed single-turn by default, or
//!   `mode: "agentic"` for parallel read-only researcher workers).
//! - `synthesize_research`: map-reduce synthesis over an existing workspace research directory.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use eyre::{Result, WrapErr, bail, eyre};
use octos_research::OneOrMany;
use octos_research::item::ItemsDocument;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::deep_search::{self, DeepSearchArgs, DeepSearchCorpus, SavedSource};
use crate::workspace;

static WF_SEQ: AtomicU64 = AtomicU64::new(1);

const WF_ROOT: &str = ".octos/research-wf";
const MODE_PACKED: &str = "packed";
const MODE_AGENTIC: &str = "agentic";
const DEFAULT_MAX_ROUNDS: u32 = 20;
const DEFAULT_MAX_CALLS_PER_TURN: u32 = 24;

/// Per-source & per-batch limits sized consistently across partitioning and
/// prompt building so up to 4 concurrent packed map jobs fit comfortably
/// inside `octos-harness`'s 256 KB `workflow_driver` response cap.
const MAP_PER_SOURCE_CHAR_LIMIT: usize = 10_000;
const MAP_BATCH_CHAR_LIMIT: usize = 40_000;
const MAP_BATCH_BYTE_LIMIT: usize = 46_000;
const MAX_NEXT_JSON_BYTES: usize = 200_000;
const REDUCE_PROMPT_CHAR_BUDGET: usize = 140_000;
const TOTAL_CHAR_LIMIT: usize = 400_000;
const MAX_SOURCE_FILES: usize = 50;

const GAP_FOLLOW_UP_MAX_PAGES: usize = 20;

const GAP_CHECK_SYSTEM_PROMPT: &str = "\
Audit the first-round findings against the user's research question and stated focus. \
Identify only gaps that materially affect a requested conclusion, including disputed claims \
or insufficient source quality. Request a primary source when the current support is weak. \
Respect the requested audience and scope. Ignore optional lines of inquiry. \
Return ONLY valid JSON with this exact shape, no markdown fences or commentary:\n\
{\"gaps\": [\"missing item 1\"], \"follow_up_queries\": [\"targeted query 1\", \"targeted query 2\"]}\n\
Rules: emit at most 4 high-precision, non-overlapping follow-up search queries. \
Each query MUST be concise (4-8 core keywords, <= 80 chars) targeting 1-2 specific entities or \
topics — NEVER stuff 4+ company names or long keyword lists into one query (search engines \
return zero hits on over-stuffed queries). Prefer native English or local-language primary-source \
terms when researching international companies (e.g. `ASML China revenue 2026 annual report`, \
`China rare earth gallium export controls 2026`). If coverage is already complete, \
return {\"gaps\": [], \"follow_up_queries\": []}.";

const DIRECT_SYNTHESIS_MAX_SOURCES: usize = 12;
const DIRECT_SYNTHESIS_PER_SOURCE_CHARS: usize = 6_000;
const DIRECT_SYNTHESIS_TOTAL_CHARS: usize = 44_000;

const PLANNER_SYSTEM_PROMPT: &str = "\
You are a research query planner. Decompose a user's research question into complementary, \
non-overlapping search queries that cover EVERY sub-topic, component, and financial/technical \
dimension explicitly requested in the question (data/metrics, primary filings, specific \
subsystems/suppliers, ownership/pricing/margins, limitations). \
Keep each angle query concise (4-9 core keywords, targeting 1-2 entities/topics per query; \
never stuff many company names into one query so search engines keep high recall). \
Return ONLY valid JSON with this exact shape, no markdown fences or commentary:\n\
{\"angles\": [\"query 1\", \"query 2\", \"query 3\"], \"query_by_lang\": {}}";

const MAPPER_SYSTEM_PROMPT: &str = "\
You are a research analyst extracting structured evidence from a batch of numbered web sources. \
Rules:\n\
(1) Keep ALL specific numbers, percentages, dates, company/supplier names, component/subsystem \
roles, equity stakes, pricing/ASP, margins, and direct quotes.\n\
(2) Preserve each source's exact `[N]` citation number on every extracted fact.\n\
(3) Organize findings by topic/theme and flag contradictions across sources; briefly dismiss any \
off-topic/rate-limited pages in one line.\n\
(4) Use only the provided sources; add nothing from memory.\n\
(5) Write in the language of the research question.\n\
(6) Keep each batch extraction dense and high-signal (tight structured bullets/mini-tables); \
omit boilerplate and filler.";

const SYNTHESIS_SYSTEM_PROMPT: &str = "\
You are a senior research analyst. You write thorough, grounded, cited reports using only the \
numbered source material provided. Rules:\n\
(1) Every sentence that states a fact, figure, date, quote, cause or consequence MUST end with \
one or more `[N]` citations to the sources that support it. If no source supports a sentence, \
do not write it.\n\
(2) Focus on the question at the requested depth. In the final Gaps line mention only \
limitations that change how the reader should interpret an answer they requested. \
Omit speculative follow-up tasks, unrelated metrics and wish lists of possible sources.\n\
(3) Use only the provided material; add nothing from memory.\n\
(4) Write the deliverable itself. Follow the requested audience, language, length and format \
in the question and focus. A short request needs a concise answer even when many sources were \
collected. Use `###` subsections or comparison tables only when they help the reader.\n\
(5) When sources disagree, say so and cite each side.\n\
(6) Unless explicitly requested otherwise, write in the language of the question.\n\
(7) Finish every sentence. Output exactly three top-level `##` sections, in this order:\n\n\
## Headline\n\
<brief answer in the language of the question. State the main finding on one line.>\n\n\
## Confidence\n\
<a number from 0.0 to 1.0 reflecting source agreement and depth>\n\n\
## Synthesis\n\
<cited answer in the requested style>\n\
Gaps: <one line naming any material unresolved limitation, or \"none\". Keep the English word \
\"Gaps:\" whatever the language>";

const RESEARCHER_SYSTEM_PROMPT: &str = "\
You are an autonomous read-only research analyst. Search from multiple angles using web_search \
and deep_search, crawl docs with deep_crawl or read pages with web_fetch when needed, and return \
a thorough, cited markdown briefing for YOUR assigned angle with specific numbers, dates, tables, \
and source URLs. Do not ask clarifying questions.";

const SYNTHESIS_RETRY_NOTE: &str = "\n\nA previous attempt at this answer was cut off before it \
finished. Write a shorter answer: at most three paragraphs, every sentence complete, and \
finish with the Gaps line.";

pub fn workflow_driver_definition() -> Value {
    json!({
        "name": "workflow_driver",
        "description": "deep_research searches and writes a cited report. Set input.max_sources for a total source limit or input.max_results per provider, query and language. synthesize_research summarizes an existing research directory.",
        "inputSchema": {
            "type": "object",
            "required": ["op", "workflow"],
            "properties": {
                "op": {
                    "type": "string",
                    "enum": ["prepare", "next", "finalize"],
                    "description": "Generic workflow lifecycle verb."
                },
                "workflow": {
                    "type": "string",
                    "enum": ["deep_research", "synthesize_research"],
                    "description": "Domain workflow type."
                },
                "workflow_id": {
                    "type": "string",
                    "description": "Workflow run ID returned by op=prepare."
                },
                "coordinator": {
                    "type": "string",
                    "description": "Coordinator identity."
                },
                "tool_prefix": {
                    "type": "string",
                    "description": "MCP tool name prefix used by the host (e.g. 'mcp__web-tools__')."
                },
                "input": {
                    "type": "object",
                    "description": "For deep_research, max_results limits each provider per query and language. Use max_sources for an optional total across all searches and follow-ups."
                }
            }
        }
    })
}

#[derive(Debug, Deserialize, Serialize)]
struct DeepResearchInput {
    query: String,
    #[serde(default)]
    angles: Vec<String>,
    #[serde(default = "default_depth")]
    depth: u8,
    #[serde(default = "default_max_results")]
    max_results: u8,
    #[serde(default)]
    max_sources: Option<std::num::NonZeroUsize>,
    #[serde(default = "default_max_chars_per_page")]
    max_chars_per_page: usize,
    #[serde(default)]
    lang: OneOrMany,
    #[serde(default)]
    query_by_lang: BTreeMap<String, String>,
    #[serde(default)]
    region: Option<String>,
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    max_per_domain: Option<usize>,
    #[serde(default)]
    domains_allow: Vec<String>,
    #[serde(default)]
    domains_deny: Vec<String>,
    #[serde(default)]
    render: Option<String>,
    #[serde(default)]
    search_engine: Option<String>,
    #[serde(default)]
    objective: Option<String>,
    #[serde(default)]
    focus: Option<String>,
    #[serde(default)]
    deliverable: Option<String>,
    #[serde(default)]
    output_dir: Option<String>,
    /// `"packed"` (default) or `"agentic"`.
    #[serde(default)]
    mode: Option<String>,
}

fn default_depth() -> u8 {
    2
}

fn default_max_results() -> u8 {
    8
}

fn default_max_chars_per_page() -> usize {
    20_000
}

#[derive(Debug, Deserialize, Serialize)]
struct SynthesizeInput {
    research_dir: String,
    query: String,
    #[serde(default)]
    focus: Option<String>,
    #[serde(default)]
    deliverable: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Plan,
    ResearchWorkers,
    Map,
    GapCheck,
    Reduce,
    Done,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BatchSpec {
    id: String,
    source_indices: Vec<usize>,
    output_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkerSpec {
    id: String,
    angle: String,
    output_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SynthesisDraft {
    headline: String,
    confidence: Option<f64>,
    synthesis: String,
    truncated: Option<String>,
    attempts: u32,
    uncited_flagged: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkflowState {
    workflow: String,
    workflow_id: String,
    coordinator: String,
    tool_prefix: String,
    mode: String,
    query: String,
    focus: Option<String>,
    deliverable: String,
    phase: Phase,
    /// Present for `deep_research` until corpus collection finishes.
    #[serde(default)]
    search_params: Option<SavedSearchParams>,
    #[serde(default)]
    plan_output_path: Option<String>,
    #[serde(default)]
    angles: Vec<String>,
    #[serde(default)]
    workers: Vec<WorkerSpec>,
    #[serde(default)]
    corpus: Option<DeepSearchCorpus>,
    #[serde(default)]
    batches: Vec<BatchSpec>,
    #[serde(default)]
    gap_check_done: bool,
    #[serde(default)]
    gap_output_path: Option<String>,
    #[serde(default)]
    reduce_attempt: u32,
    #[serde(default)]
    reduce_output_path: Option<String>,
    #[serde(default)]
    draft: Option<SynthesisDraft>,
    #[serde(default)]
    blocked_reason: Option<String>,
    #[serde(default)]
    diagnostics: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedSearchParams {
    depth: u8,
    max_results: u8,
    #[serde(default)]
    max_sources: Option<std::num::NonZeroUsize>,
    max_chars_per_page: usize,
    lang: OneOrMany,
    query_by_lang: BTreeMap<String, String>,
    region: Option<String>,
    since: Option<String>,
    category: Option<String>,
    max_per_domain: Option<usize>,
    domains_allow: Vec<String>,
    domains_deny: Vec<String>,
    render: Option<String>,
    search_engine: Option<String>,
    objective: Option<String>,
    output_dir: Option<String>,
}

/// Async MCP dispatcher for `workflow_driver`.
pub async fn call_workflow_driver(
    workspace_root: &Path,
    args: Value,
    allow_private: bool,
) -> Value {
    match dispatch(workspace_root, args, allow_private).await {
        Ok(val) => json!({
            "content": [{ "type": "text", "text": serde_json::to_string(&val).unwrap_or_default() }],
            "isError": false
        }),
        Err(err) => json!({
            "content": [{ "type": "text", "text": format!("{err:#}") }],
            "isError": true
        }),
    }
}

async fn dispatch(workspace_root: &Path, args: Value, allow_private: bool) -> Result<Value> {
    let op = args
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| eyre!("workflow_driver requires string `op` (prepare|next|finalize)"))?;
    let workflow = args
        .get("workflow")
        .and_then(Value::as_str)
        .ok_or_else(|| eyre!("workflow_driver requires string `workflow`"))?;

    match workflow {
        "deep_research" | "synthesize_research" => match op {
            "prepare" => prepare(workspace_root, workflow, &args, allow_private).await,
            "next" => next(workspace_root, workflow, &args, allow_private).await,
            "finalize" => finalize(workspace_root, workflow, &args),
            other => bail!("unsupported workflow_driver op `{other}`"),
        },
        other => {
            bail!("unsupported workflow `{other}`; supported: deep_research, synthesize_research")
        }
    }
}

fn next_workflow_id(prefix: &str) -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = WF_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{ms}-{seq}")
}

fn state_rel_path(workflow_id: &str) -> Result<String> {
    if workflow_id.is_empty()
        || !workflow_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        bail!("invalid workflow_id `{workflow_id}`");
    }
    Ok(format!("{WF_ROOT}/{workflow_id}/state.json"))
}

fn save_state(workspace_root: &Path, state: &WorkflowState) -> Result<()> {
    let rel = state_rel_path(&state.workflow_id)?;
    let bytes = serde_json::to_vec_pretty(state)?;
    workspace::write_atomic(workspace_root, &rel, &bytes)?;
    Ok(())
}

fn load_state(workspace_root: &Path, workflow_id: &str) -> Result<WorkflowState> {
    let rel = state_rel_path(workflow_id)?;
    let path = workspace::resolve_existing_file(workspace_root, &rel)?;
    let text =
        std::fs::read_to_string(&path).wrap_err_with(|| format!("read workflow state `{rel}`"))?;
    serde_json::from_str(&text).wrap_err("parse workflow state")
}

fn resolve_coordinator(args: &Value) -> String {
    std::env::var("OCTOS_AGENT_IDENTITY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            args.get("coordinator")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "coordinator".to_string())
}

fn validate_deliverable(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_start_matches("./");
    if !workspace::is_safe_relative(trimmed) || Path::new(trimmed).starts_with(".octos") {
        bail!("deliverable `{raw}` must be a workspace-relative path outside `.octos`");
    }
    Ok(trimmed.to_string())
}

async fn prepare(
    workspace_root: &Path,
    workflow: &str,
    args: &Value,
    allow_private: bool,
) -> Result<Value> {
    let coordinator = resolve_coordinator(args);
    let tool_prefix = args
        .get("tool_prefix")
        .and_then(Value::as_str)
        .unwrap_or("mcp__web-tools__")
        .to_string();
    let raw_input = args
        .get("input")
        .cloned()
        .ok_or_else(|| eyre!("op=prepare requires `input` object"))?;

    if workflow == "synthesize_research" {
        return prepare_synthesize(workspace_root, coordinator, tool_prefix, raw_input);
    }

    let req: DeepResearchInput =
        serde_json::from_value(raw_input).wrap_err("invalid deep_research prepare input")?;
    let query = req.query.trim().to_string();
    if query.is_empty() {
        bail!("deep_research requires non-empty `query`");
    }
    let mode = match req.mode.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None | Some(MODE_PACKED) => MODE_PACKED.to_string(),
        Some(MODE_AGENTIC) => MODE_AGENTIC.to_string(),
        Some(other) => bail!("unsupported mode `{other}`; supported: packed, agentic"),
    };
    let depth = req.depth.clamp(1, 3);
    let slug = workspace::slugify(&query);
    let rel_dir = req
        .output_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("research/{slug}"));
    workspace::resolve_dir_inside(workspace_root, &rel_dir)?;

    let deliverable = match req.deliverable.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(d) => validate_deliverable(d)?,
        None => format!("{rel_dir}/{slug}_report.md"),
    };

    let workflow_id = next_workflow_id("dr");
    let angles: Vec<String> = req
        .angles
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let search_params = SavedSearchParams {
        depth,
        max_results: req.max_results.clamp(1, 20),
        max_sources: req.max_sources,
        max_chars_per_page: req.max_chars_per_page.clamp(1_000, 200_000),
        lang: req.lang,
        query_by_lang: req.query_by_lang,
        region: req.region,
        since: req.since,
        category: req.category,
        max_per_domain: req.max_per_domain,
        domains_allow: req.domains_allow,
        domains_deny: req.domains_deny,
        render: req.render,
        search_engine: req.search_engine,
        objective: req.objective,
        output_dir: Some(rel_dir),
    };

    let mut state = WorkflowState {
        workflow: workflow.to_string(),
        workflow_id: workflow_id.clone(),
        coordinator,
        tool_prefix,
        mode: mode.clone(),
        query,
        focus: req.focus.filter(|s| !s.trim().is_empty()),
        deliverable: deliverable.clone(),
        phase: Phase::Plan,
        search_params: Some(search_params),
        plan_output_path: Some(format!("{WF_ROOT}/{workflow_id}/plan.json")),
        angles: angles.clone(),
        workers: Vec::new(),
        corpus: None,
        batches: Vec::new(),
        gap_check_done: false,
        gap_output_path: None,
        reduce_attempt: 0,
        reduce_output_path: None,
        draft: None,
        blocked_reason: None,
        diagnostics: Vec::new(),
    };

    // Fast path: skip `plan` when angles were explicitly given or `depth == 1` in packed mode.
    if mode == MODE_AGENTIC && !angles.is_empty() {
        setup_agentic_workers(&mut state);
    } else if mode == MODE_PACKED && (depth == 1 || !angles.is_empty()) {
        collect_and_partition(workspace_root, &mut state, allow_private).await?;
    }

    save_state(workspace_root, &state)?;
    let items = expected_items(&state);

    Ok(json!({
        "workflow_id": workflow_id,
        "status": "ready",
        "mode": state.mode,
        "deliverable": deliverable,
        "items": items,
        "max_rounds": DEFAULT_MAX_ROUNDS,
        "max_calls_per_turn": DEFAULT_MAX_CALLS_PER_TURN
    }))
}

fn prepare_synthesize(
    workspace_root: &Path,
    coordinator: String,
    tool_prefix: String,
    raw_input: Value,
) -> Result<Value> {
    let req: SynthesizeInput =
        serde_json::from_value(raw_input).wrap_err("invalid synthesize_research prepare input")?;
    let query = req.query.trim().to_string();
    if query.is_empty() {
        bail!("synthesize_research requires non-empty `query`");
    }

    let dir = workspace::resolve_existing_dir(workspace_root, &req.research_dir)?;
    let canon_ws = workspace_root.canonicalize()?;
    let rel_dir = dir
        .strip_prefix(&canon_ws)
        .unwrap_or(&dir)
        .to_string_lossy()
        .to_string();

    let files = read_source_markdown_files(&dir, &rel_dir)?;
    if files.is_empty() {
        bail!(
            "no source .md files found in `{}` (run deep_search first)",
            req.research_dir
        );
    }

    let slug = workspace::slugify(&query);
    let deliverable = match req.deliverable.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(d) => validate_deliverable(d)?,
        None => format!("{rel_dir}/{slug}_report.md"),
    };

    let workflow_id = next_workflow_id("syn");
    let corpus = DeepSearchCorpus {
        query: query.clone(),
        slug,
        rel_dir: rel_dir.clone(),
        items_rel_path: format!("{rel_dir}/items.json"),
        queries_used: vec![query.clone()],
        providers: vec!["existing_corpus".to_string()],
        tried: Vec::new(),
        notes: Vec::new(),
        initial_answer: String::new(),
        sources: files,
        failed_files: Vec::new(),
        skipped_count: 0,
    };

    let mut state = WorkflowState {
        workflow: "synthesize_research".to_string(),
        workflow_id: workflow_id.clone(),
        coordinator,
        tool_prefix,
        mode: MODE_PACKED.to_string(),
        query,
        focus: req.focus.filter(|s| !s.trim().is_empty()),
        deliverable: deliverable.clone(),
        phase: Phase::Reduce,
        search_params: None,
        plan_output_path: None,
        angles: Vec::new(),
        workers: Vec::new(),
        corpus: Some(corpus),
        batches: Vec::new(),
        gap_check_done: true,
        gap_output_path: None,
        reduce_attempt: 0,
        reduce_output_path: None,
        draft: None,
        blocked_reason: None,
        diagnostics: Vec::new(),
    };
    partition_corpus_for_synthesis(&mut state);
    save_state(workspace_root, &state)?;

    Ok(json!({
        "workflow_id": workflow_id,
        "status": "ready",
        "mode": MODE_PACKED,
        "deliverable": deliverable,
        "items": expected_items(&state),
        "max_rounds": DEFAULT_MAX_ROUNDS,
        "max_calls_per_turn": 4
    }))
}

async fn next(
    workspace_root: &Path,
    workflow: &str,
    args: &Value,
    allow_private: bool,
) -> Result<Value> {
    let workflow_id = args
        .get("workflow_id")
        .and_then(Value::as_str)
        .ok_or_else(|| eyre!("op=next requires `workflow_id`"))?;
    let mut state = load_state(workspace_root, workflow_id)?;
    if state.workflow != workflow {
        bail!(
            "workflow_id `{workflow_id}` belongs to `{}`, not `{workflow}`",
            state.workflow
        );
    }

    // Advance state by consuming completed worker outputs.
    advance_state(workspace_root, &mut state, allow_private).await?;
    save_state(workspace_root, &state)?;

    match state.phase {
        Phase::Done => Ok(json!({
            "done": true,
            "blocked": false,
            "jobs": [],
            "summary": state_summary(&state)
        })),
        Phase::Blocked => Ok(json!({
            "done": false,
            "blocked": true,
            "jobs": [],
            "summary": state_summary(&state)
        })),
        Phase::Plan => {
            let out_path = state
                .plan_output_path
                .clone()
                .unwrap_or_else(|| format!("{WF_ROOT}/{workflow_id}/plan.json"));
            let job = build_plan_job(&state, &out_path);
            Ok(json!({
                "done": false,
                "blocked": false,
                "jobs": [job],
                "summary": state_summary(&state)
            }))
        }
        Phase::ResearchWorkers => {
            let jobs = build_pending_worker_jobs(workspace_root, &state);
            Ok(json!({
                "done": false,
                "blocked": false,
                "jobs": jobs,
                "summary": state_summary(&state)
            }))
        }
        Phase::Map => {
            let jobs = build_pending_map_jobs(workspace_root, &state);
            Ok(json!({
                "done": false,
                "blocked": false,
                "jobs": jobs,
                "summary": state_summary(&state)
            }))
        }
        Phase::GapCheck => {
            let out_path = state
                .gap_output_path
                .clone()
                .unwrap_or_else(|| format!("{WF_ROOT}/{workflow_id}/gap_check.json"));
            state.gap_output_path = Some(out_path.clone());
            save_state(workspace_root, &state)?;
            let job = build_gap_check_job(workspace_root, &state, &out_path);
            Ok(json!({
                "done": false,
                "blocked": false,
                "jobs": [job],
                "summary": state_summary(&state)
            }))
        }
        Phase::Reduce => {
            let attempt = state.reduce_attempt.max(1);
            let out_path = format!("{WF_ROOT}/{workflow_id}/synthesis_attempt_{attempt}.md");
            state.reduce_output_path = Some(out_path.clone());
            save_state(workspace_root, &state)?;
            let job = build_reduce_job(workspace_root, &state, attempt, &out_path)?;
            Ok(json!({
                "done": false,
                "blocked": false,
                "jobs": [job],
                "summary": state_summary(&state)
            }))
        }
    }
}

async fn advance_state(
    workspace_root: &Path,
    state: &mut WorkflowState,
    allow_private: bool,
) -> Result<()> {
    match state.phase {
        Phase::Plan => {
            if let Some(rel) = state.plan_output_path.clone()
                && let Ok(full) = workspace::resolve_existing_file(workspace_root, &rel)
                && let Ok(raw) = std::fs::read_to_string(full)
                && !raw.trim().is_empty()
            {
                let (angles, qbl) = parse_plan_output(&raw, &state.query);
                state.angles = angles;
                if let Some(params) = state.search_params.as_mut() {
                    for (k, v) in qbl {
                        params.query_by_lang.entry(k).or_insert(v);
                    }
                }
                if state.mode == MODE_AGENTIC {
                    setup_agentic_workers(state);
                } else {
                    collect_and_partition(workspace_root, state, allow_private).await?;
                }
            }
        }
        Phase::ResearchWorkers => {
            let all_done = !state.workers.is_empty()
                && state.workers.iter().all(|w| {
                    workspace::resolve_existing_file(workspace_root, &w.output_path).is_ok()
                });
            if all_done {
                state.phase = Phase::Reduce;
                state.reduce_attempt = 1;
            }
        }
        Phase::Map => {
            let all_done = !state.batches.is_empty()
                && state.batches.iter().all(|b| {
                    workspace::resolve_existing_file(workspace_root, &b.output_path).is_ok()
                });
            if all_done {
                if should_run_gap_check(state) {
                    state.gap_output_path =
                        Some(format!("{WF_ROOT}/{}/gap_check.json", state.workflow_id));
                    state.phase = Phase::GapCheck;
                } else {
                    state.phase = Phase::Reduce;
                    state.reduce_attempt = 1;
                }
            }
        }
        Phase::GapCheck => {
            if let Some(rel) = state.gap_output_path.clone()
                && let Ok(full) = workspace::resolve_existing_file(workspace_root, &rel)
                && let Ok(raw) = std::fs::read_to_string(full)
                && !raw.trim().is_empty()
            {
                let already_used: Vec<String> = state
                    .corpus
                    .as_ref()
                    .map(|c| c.queries_used.clone())
                    .unwrap_or_default();
                let (gaps, follow_ups) = parse_gap_check_output(&raw, &already_used);
                state.gap_check_done = true;

                if !gaps.is_empty() {
                    state.diagnostics.push(format!(
                        "Gap-check identified {} gap(s) and scheduled {} follow-up query(s).",
                        gaps.len(),
                        follow_ups.len()
                    ));
                }

                let mut added_range_start = None;
                if !follow_ups.is_empty()
                    && let Some(params) = state.search_params.clone()
                    && let Some(corpus) = state.corpus.as_mut()
                {
                    let ds_args = build_deep_search_args(&state.query, &params, Vec::new());
                    let prev_len = corpus.sources.len();
                    let added = deep_search::append_follow_up_corpus(
                        workspace_root,
                        corpus,
                        &ds_args,
                        &follow_ups,
                        GAP_FOLLOW_UP_MAX_PAGES,
                        allow_private,
                    )
                    .await?;
                    if added > 0 {
                        state.diagnostics.push(format!(
                            "Round-2 gap-check fetched {added} additional source(s) (total {}).",
                            corpus.sources.len()
                        ));
                        added_range_start = Some(prev_len);
                    }
                }

                if let Some(start_idx) = added_range_start {
                    if state.batches.is_empty() {
                        // Round 1 had skipped Map (small corpus); now re-partition full corpus.
                        partition_corpus_for_synthesis(state);
                    } else {
                        append_map_batches_for_range(state, start_idx);
                        state.phase = Phase::Map;
                    }
                } else {
                    state.phase = Phase::Reduce;
                    state.reduce_attempt = 1;
                }
            }
        }
        Phase::Reduce => {
            if let Some(rel) = state.reduce_output_path.clone()
                && let Ok(full) = workspace::resolve_existing_file(workspace_root, &rel)
                && let Ok(raw) = std::fs::read_to_string(full)
                && !raw.trim().is_empty()
            {
                let attempt = state.reduce_attempt.max(1);
                let (synthesis, headline, confidence) = parse_synthesis_response(&raw);
                let truncated = truncation_reason(&raw, &synthesis);
                if truncated.is_some() && attempt < 2 {
                    state.diagnostics.push(format!(
                        "Synthesis attempt 1 looked cut off ({}); retrying once with a shorter answer.",
                        truncated.as_deref().unwrap_or("incomplete")
                    ));
                    state.reduce_attempt = 2;
                    state.reduce_output_path = None;
                } else {
                    let (flagged, uncited) =
                        octos_research::text::flag_uncited_sentences(&synthesis);
                    if let Some(reason) = &truncated {
                        state.diagnostics.push(format!(
                            "Synthesis incomplete after {attempt} attempt(s): {reason}"
                        ));
                    }
                    if uncited > 0 {
                        state.diagnostics.push(format!(
                            "{uncited} sentence(s) in the synthesis had no [N] citation and were marked [citation needed]."
                        ));
                    }
                    state.draft = Some(SynthesisDraft {
                        headline,
                        confidence,
                        synthesis: flagged,
                        truncated,
                        attempts: attempt,
                        uncited_flagged: uncited,
                    });
                    state.phase = Phase::Done;
                }
            }
        }
        Phase::Done | Phase::Blocked => {}
    }
    Ok(())
}

fn setup_agentic_workers(state: &mut WorkflowState) {
    let angles = if state.angles.is_empty() {
        vec![state.query.clone()]
    } else {
        state.angles.clone()
    };
    state.workers = angles
        .into_iter()
        .take(6)
        .enumerate()
        .map(|(i, angle)| WorkerSpec {
            id: format!("worker-{:02}", i + 1),
            angle,
            output_path: format!("{WF_ROOT}/{}/worker_{:02}.md", state.workflow_id, i + 1),
        })
        .collect();
    state.phase = Phase::ResearchWorkers;
}

fn build_deep_search_args(
    query: &str,
    params: &SavedSearchParams,
    extra_queries: Vec<String>,
) -> DeepSearchArgs {
    DeepSearchArgs {
        query: query.to_string(),
        depth: params.depth,
        max_results: params.max_results,
        max_sources: params.max_sources,
        max_chars_per_page: params.max_chars_per_page,
        output: Some("index".to_string()),
        lang: params.lang.clone(),
        query_by_lang: params.query_by_lang.clone(),
        region: params.region.clone(),
        since: params.since.clone(),
        category: params.category.clone(),
        max_per_domain: params.max_per_domain,
        domains_allow: params.domains_allow.clone(),
        domains_deny: params.domains_deny.clone(),
        render: params.render.clone(),
        search_engine: params.search_engine.clone(),
        objective: params.objective.clone(),
        extra_queries,
        output_dir: params.output_dir.clone(),
    }
}

fn should_run_gap_check(state: &WorkflowState) -> bool {
    state.workflow == "deep_research"
        && state.mode == MODE_PACKED
        && !state.gap_check_done
        && state.search_params.as_ref().is_some_and(|p| {
            p.depth >= 2
                && p.max_sources.is_none_or(|limit| {
                    state
                        .corpus
                        .as_ref()
                        .is_none_or(|c| c.sources.len() < limit.get())
                })
        })
}

async fn collect_and_partition(
    workspace_root: &Path,
    state: &mut WorkflowState,
    allow_private: bool,
) -> Result<()> {
    let params = state
        .search_params
        .clone()
        .ok_or_else(|| eyre!("missing search parameters"))?;
    let ds_args = build_deep_search_args(&state.query, &params, state.angles.clone());

    let corpus = deep_search::collect_corpus(workspace_root, &ds_args, allow_private).await?;
    if corpus.sources.is_empty() {
        let tried = if corpus.tried.is_empty() {
            "none".to_string()
        } else {
            corpus.tried.join(", ")
        };
        state.blocked_reason = Some(format!(
            "0 usable sources across {} search round(s) (providers tried: {tried}, skipped: {}). Refusing to synthesize from prior knowledge.",
            corpus.queries_used.len(),
            corpus.skipped_count
        ));
        state.corpus = Some(corpus);
        state.phase = Phase::Blocked;
        return Ok(());
    }

    state.corpus = Some(corpus);
    partition_corpus_for_synthesis(state);
    Ok(())
}

fn partition_corpus_for_synthesis(state: &mut WorkflowState) {
    let Some(corpus) = &state.corpus else {
        state.phase = Phase::Blocked;
        state.blocked_reason = Some("no corpus loaded".to_string());
        return;
    };

    // Single-pass direct synthesis when the corpus fits within one prompt budget.
    let total_chars: usize = corpus
        .sources
        .iter()
        .map(|s| s.full_text.chars().count())
        .sum();
    if corpus.sources.len() <= DIRECT_SYNTHESIS_MAX_SOURCES
        && total_chars <= DIRECT_SYNTHESIS_TOTAL_CHARS
    {
        state.batches.clear();
        if should_run_gap_check(state) {
            state.gap_output_path = Some(format!("{WF_ROOT}/{}/gap_check.json", state.workflow_id));
            state.phase = Phase::GapCheck;
        } else {
            state.phase = Phase::Reduce;
            state.reduce_attempt = 1;
        }
        return;
    }

    // Partition into char- and byte-bounded map batches.
    let mut batches: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut cur_chars = 0usize;
    let mut cur_bytes = 0usize;
    let mut acc_chars = 0usize;

    for (i, src) in corpus.sources.iter().enumerate() {
        let clipped =
            octos_research::text::truncate_chars(&src.full_text, MAP_PER_SOURCE_CHAR_LIMIT, "");
        let c = clipped.chars().count();
        let b = clipped.len();
        if acc_chars + c > TOTAL_CHAR_LIMIT && !batches.is_empty() {
            break;
        }
        if !current.is_empty()
            && (cur_chars + c > MAP_BATCH_CHAR_LIMIT || cur_bytes + b > MAP_BATCH_BYTE_LIMIT)
        {
            batches.push(std::mem::take(&mut current));
            cur_chars = 0;
            cur_bytes = 0;
        }
        current.push(i);
        cur_chars += c;
        cur_bytes += b;
        acc_chars += c;
    }
    if !current.is_empty() {
        batches.push(current);
    }

    if batches.len() <= 1 {
        state.batches.clear();
        if should_run_gap_check(state) {
            state.gap_output_path = Some(format!("{WF_ROOT}/{}/gap_check.json", state.workflow_id));
            state.phase = Phase::GapCheck;
        } else {
            state.phase = Phase::Reduce;
            state.reduce_attempt = 1;
        }
    } else {
        state.batches = batches
            .into_iter()
            .enumerate()
            .map(|(i, idxs)| BatchSpec {
                id: format!("batch-{:02}", i + 1),
                source_indices: idxs,
                output_path: format!("{WF_ROOT}/{}/batch_{:02}.md", state.workflow_id, i + 1),
            })
            .collect();
        state.phase = Phase::Map;
    }
}

/// Append map batches strictly for newly added sources (`start_idx..corpus.sources.len()`),
/// keeping all existing Round-1 `batch_01..batch_k.md` files untouched.
fn append_map_batches_for_range(state: &mut WorkflowState, start_idx: usize) {
    let Some(corpus) = &state.corpus else {
        return;
    };
    let mut current: Vec<usize> = Vec::new();
    let mut cur_chars = 0usize;
    let mut cur_bytes = 0usize;
    let mut new_batches: Vec<Vec<usize>> = Vec::new();

    for (i, src) in corpus.sources.iter().enumerate().skip(start_idx) {
        let clipped =
            octos_research::text::truncate_chars(&src.full_text, MAP_PER_SOURCE_CHAR_LIMIT, "");
        let c = clipped.chars().count();
        let b = clipped.len();
        if !current.is_empty()
            && (cur_chars + c > MAP_BATCH_CHAR_LIMIT || cur_bytes + b > MAP_BATCH_BYTE_LIMIT)
        {
            new_batches.push(std::mem::take(&mut current));
            cur_chars = 0;
            cur_bytes = 0;
        }
        current.push(i);
        cur_chars += c;
        cur_bytes += b;
    }
    if !current.is_empty() {
        new_batches.push(current);
    }

    let next_num = state.batches.len() + 1;
    for (offset, idxs) in new_batches.into_iter().enumerate() {
        let num = next_num + offset;
        state.batches.push(BatchSpec {
            id: format!("batch-{num:02}"),
            source_indices: idxs,
            output_path: format!("{WF_ROOT}/{}/batch_{num:02}.md", state.workflow_id),
        });
    }
}

fn build_gap_check_job(workspace_root: &Path, state: &WorkflowState, out_path: &str) -> Value {
    let mut prompt = format!("Research question: {}\n", state.query);
    if let Some(focus) = &state.focus {
        prompt.push_str(&format!("Focus: {focus}\n"));
    }
    if let Some(corpus) = &state.corpus {
        if !corpus.queries_used.is_empty() {
            prompt.push_str(&format!(
                "Queries already searched:\n- {}\n\n",
                corpus.queries_used.join("\n- ")
            ));
        }
    }

    if !state.batches.is_empty() {
        let per_batch = (40_000 / state.batches.len().max(1)).min(10_000);
        prompt.push_str("Extracted findings from Round 1:\n\n");
        for (i, b) in state.batches.iter().enumerate() {
            if let Ok(full) = workspace::resolve_existing_file(workspace_root, &b.output_path)
                && let Ok(text) = std::fs::read_to_string(full)
            {
                let trimmed =
                    octos_research::text::truncate_chars(&text, per_batch, "\n... (truncated)");
                prompt.push_str(&format!("### Batch {}\n{trimmed}\n\n", i + 1));
            }
        }
    } else if let Some(corpus) = &state.corpus {
        prompt.push_str("Sources gathered in Round 1:\n\n");
        for src in corpus.sources.iter().take(12) {
            let trimmed =
                octos_research::text::truncate_chars(&src.preview, 2_000, "\n... (truncated)");
            prompt.push_str(&format!("[{}] {}\n{trimmed}\n\n", src.index, src.url));
        }
    }

    prompt.push_str(
        "Which requested conclusions still lack support? Return targeted queries for those gaps as JSON, or empty arrays when the question is covered.",
    );

    json!({
        "item": "gap_check",
        "phase": "gap_check",
        "role": "gap_checker",
        "identity": format!("session:{}-gap-checker", state.workflow_id),
        "prompt": prompt,
        "system_instructions": GAP_CHECK_SYSTEM_PROMPT,
        "allowed_tools": [],
        "max_model_calls": 1,
        "fresh_session": true,
        "effort": "off",
        "output_path": out_path,
        "state_key": "gap_check:v1"
    })
}

fn build_plan_job(state: &WorkflowState, out_path: &str) -> Value {
    let mut prompt = format!("Research question: {}\n", state.query);
    if let Some(focus) = &state.focus {
        prompt.push_str(&format!("Focus: {focus}\n"));
    }
    if let Some(params) = &state.search_params {
        let langs = params.lang.clone().into_vec();
        if !langs.is_empty() {
            prompt.push_str(&format!(
                "Target languages: {} (include native-language translations in `query_by_lang`).\n",
                langs.join(", ")
            ));
        }
        let target_angles = if params.depth >= 3 { 6 } else { 3 };
        prompt.push_str(&format!(
            "Generate {target_angles} distinct, concrete search queries in `angles` covering every sub-topic and component named in the question."
        ));
    }
    json!({
        "item": "plan",
        "phase": "plan",
        "role": "planner",
        "identity": format!("session:{}-planner", state.workflow_id),
        "prompt": prompt,
        "system_instructions": PLANNER_SYSTEM_PROMPT,
        "allowed_tools": [],
        "max_model_calls": 1,
        "fresh_session": true,
        "effort": "off",
        "output_path": out_path,
        "state_key": "plan:v1"
    })
}

fn build_pending_worker_jobs(workspace_root: &Path, state: &WorkflowState) -> Vec<Value> {
    let p = &state.tool_prefix;
    let allowed = vec![
        format!("{p}web_search"),
        format!("{p}web_fetch"),
        format!("{p}deep_search"),
        format!("{p}deep_crawl"),
        "read_file".to_string(),
    ];
    let mut jobs = Vec::new();
    for w in &state.workers {
        if workspace::resolve_existing_file(workspace_root, &w.output_path).is_ok() {
            continue;
        }
        let mut prompt = format!(
            "Overall research question: {}\nYour assigned angle: {}\n",
            state.query, w.angle
        );
        if let Some(focus) = &state.focus {
            prompt.push_str(&format!("Focus: {focus}\n"));
        }
        prompt.push_str(
            "\nSearch from at least 2 angles, inspect primary sources, and return a complete cited markdown briefing (with concrete numbers, dates, tables, and full source URLs).",
        );
        jobs.push(json!({
            "item": w.id,
            "phase": "research",
            "role": "researcher",
            "identity": format!("session:{}-{}", state.workflow_id, w.id),
            "prompt": prompt,
            "system_instructions": RESEARCHER_SYSTEM_PROMPT,
            "allowed_tools": allowed,
            "max_model_calls": 12,
            "fresh_session": false,
            "output_path": w.output_path,
            "state_key": format!("research:{}", w.id)
        }));
    }
    jobs
}

fn build_pending_map_jobs(workspace_root: &Path, state: &WorkflowState) -> Vec<Value> {
    let Some(corpus) = &state.corpus else {
        return Vec::new();
    };
    let total_batches = state.batches.len();
    let mut jobs = Vec::new();
    let mut emitted_json_bytes = 0usize;

    for (idx, batch) in state.batches.iter().enumerate() {
        if workspace::resolve_existing_file(workspace_root, &batch.output_path).is_ok() {
            continue;
        }
        let per_src = (MAP_BATCH_CHAR_LIMIT / batch.source_indices.len().max(1))
            .min(MAP_PER_SOURCE_CHAR_LIMIT);
        let mut sources_block = String::new();
        for &si in &batch.source_indices {
            if let Some(src) = corpus.sources.get(si) {
                let body = octos_research::text::truncate_chars(
                    &src.full_text,
                    per_src,
                    "\n... (truncated)",
                );
                sources_block.push_str(&format!("---\n[{}] {}\n{}\n\n", src.index, src.url, body));
            }
        }
        let focus_line = state
            .focus
            .as_deref()
            .map(|f| format!("Focus particularly on: {f}\n"))
            .unwrap_or_default();
        let prompt = format!(
            "Analyzing batch {}/{total_batches} for research question: {}\n{focus_line}\n\
             Extract ALL concrete findings from these numbered sources, keeping exact `[N]` citation tags:\n\n{sources_block}",
            idx + 1,
            state.query
        );
        let job = json!({
            "item": batch.id,
            "phase": "map",
            "role": "mapper",
            "identity": format!("session:{}-{}", state.workflow_id, batch.id),
            "prompt": prompt,
            "system_instructions": MAPPER_SYSTEM_PROMPT,
            "allowed_tools": [],
            "max_model_calls": 1,
            "fresh_session": true,
            "effort": "off",
            "output_path": batch.output_path,
            "state_key": format!("map:{}", batch.id)
        });
        let job_bytes = serde_json::to_string(&job).map(|s| s.len()).unwrap_or(0);
        if !jobs.is_empty() && emitted_json_bytes + job_bytes > MAX_NEXT_JSON_BYTES {
            break;
        }
        emitted_json_bytes += job_bytes;
        jobs.push(job);
    }
    jobs
}

fn build_reduce_job(
    workspace_root: &Path,
    state: &WorkflowState,
    attempt: u32,
    out_path: &str,
) -> Result<Value> {
    let focus_line = state
        .focus
        .as_deref()
        .map(|f| format!("Focus particularly on: {f}\n\n"))
        .unwrap_or_default();

    let mut prompt = format!("Question: {}\n\n{focus_line}", state.query);

    if !state.workers.is_empty() {
        prompt.push_str(&format!(
            "Synthesize these {} independent research briefings into one cohesive, cited report:\n\n",
            state.workers.len()
        ));
        let per_worker = (REDUCE_PROMPT_CHAR_BUDGET / state.workers.len().max(1)).min(24_000);
        for (i, w) in state.workers.iter().enumerate() {
            let path = workspace::resolve_existing_file(workspace_root, &w.output_path)?;
            let text = std::fs::read_to_string(path)?;
            let trimmed =
                octos_research::text::truncate_chars(&text, per_worker, "\n... (truncated)");
            prompt.push_str(&format!(
                "---\n### Angle {}: {}\n\n{trimmed}\n\n",
                i + 1,
                w.angle
            ));
        }
    } else if !state.batches.is_empty() {
        let source_count = state.corpus.as_ref().map(|c| c.sources.len()).unwrap_or(0);
        prompt.push_str(&format!(
            "Synthesize these {} batch extractions (covering {source_count} total numbered sources) into one grounded report. Preserve the original `[N]` citation numbers:\n\n",
            state.batches.len()
        ));
        let per_batch = (REDUCE_PROMPT_CHAR_BUDGET / state.batches.len().max(1)).min(24_000);
        for (i, b) in state.batches.iter().enumerate() {
            let path = workspace::resolve_existing_file(workspace_root, &b.output_path)?;
            let text = std::fs::read_to_string(path)?;
            let trimmed =
                octos_research::text::truncate_chars(&text, per_batch, "\n... (truncated)");
            prompt.push_str(&format!("---\n### Batch {}\n\n{trimmed}\n\n", i + 1));
        }
    } else if let Some(corpus) = &state.corpus {
        let included = corpus.sources.len().min(DIRECT_SYNTHESIS_MAX_SOURCES);
        let per_src =
            (DIRECT_SYNTHESIS_TOTAL_CHARS / included.max(1)).min(DIRECT_SYNTHESIS_PER_SOURCE_CHARS);
        prompt.push_str(&format!(
            "Gathered {} sources across {} search rounds:\n\n",
            corpus.sources.len(),
            corpus.queries_used.len()
        ));
        for src in corpus.sources.iter().take(DIRECT_SYNTHESIS_MAX_SOURCES) {
            let body =
                octos_research::text::truncate_chars(&src.full_text, per_src, "\n... (truncated)");
            prompt.push_str(&format!("---\n[{}] {}\n{body}\n\n", src.index, src.url));
        }
    }

    prompt.push_str(
        "---\n\nWrite the final answer following the exact 3-section format (## Headline, ## Confidence, ## Synthesis ending with Gaps:).",
    );
    if attempt > 1 {
        prompt.push_str(SYNTHESIS_RETRY_NOTE);
    }

    Ok(json!({
        "item": "reduce",
        "phase": "reduce",
        "role": "synthesizer",
        "identity": format!("session:{}-synthesizer", state.workflow_id),
        "prompt": prompt,
        "system_instructions": SYNTHESIS_SYSTEM_PROMPT,
        "allowed_tools": [],
        "max_model_calls": 1,
        "fresh_session": true,
        "effort": if attempt > 1 { "off" } else { "low" },
        "output_path": out_path,
        "state_key": format!("reduce:attempt-{attempt}")
    }))
}

fn finalize(workspace_root: &Path, workflow: &str, args: &Value) -> Result<Value> {
    let workflow_id = args
        .get("workflow_id")
        .and_then(Value::as_str)
        .ok_or_else(|| eyre!("op=finalize requires `workflow_id`"))?;
    let state = load_state(workspace_root, workflow_id)?;
    if state.workflow != workflow {
        bail!(
            "workflow_id `{workflow_id}` belongs to `{}`, not `{workflow}`",
            state.workflow
        );
    }
    if state.phase != Phase::Done {
        bail!(
            "workflow `{workflow_id}` is not ready to finalize (phase={:?}, blocked={:?})",
            state.phase,
            state.blocked_reason
        );
    }

    let draft = state
        .draft
        .as_ref()
        .ok_or_else(|| eyre!("missing synthesis draft"))?;
    let cited = extract_cited_indexes(&draft.synthesis);

    // Build final Markdown report.
    let mut report = format!("# Deep Research: {}\n\n", state.query);
    if !draft.headline.is_empty() {
        report.push_str(&format!("_{}_\n\n", draft.headline));
    }
    report.push_str("## Synthesis\n\n");
    if let Some(reason) = &draft.truncated {
        report.push_str(&format!(
            "> **Incomplete:** this synthesis was cut off ({reason}). Treat it as partial and verify against the sources below.\n\n"
        ));
    }
    report.push_str(draft.synthesis.trim());
    report.push_str("\n\n");
    if let Some(conf) = draft.confidence {
        report.push_str(&format!("_Self-reported confidence: {conf:.2}_\n\n"));
    }

    let mut source_count = 0usize;
    let mut rounds = 1usize;
    let mut items_file: Option<String> = None;

    if let Some(corpus) = &state.corpus {
        source_count = corpus.sources.len();
        rounds = corpus.queries_used.len();
        // The full corpus and search history remain in the research workspace.
        // Keep the public report and the parent's citation numbers in sync.
        let mut sources = corpus
            .sources
            .iter()
            .filter(|s| cited.contains(&s.index))
            .peekable();
        if sources.peek().is_some() {
            report.push_str("## Sources\n\n");
            for source in sources {
                let note = if source.headline_only {
                    " (headline only)"
                } else {
                    ""
                };
                report.push_str(&format!("- [{}] <{}>{note}\n", source.index, source.url));
            }
            report.push('\n');
        }

        // Update `items.json` with citation flags, report path, and diagnostics.
        if let Ok(full_items) =
            workspace::resolve_existing_file(workspace_root, &corpus.items_rel_path)
            && let Ok(text) = std::fs::read_to_string(&full_items)
            && let Ok(mut doc) = serde_json::from_str::<ItemsDocument>(&text)
        {
            for item in &mut doc.items {
                if let Some(n) = item.citation {
                    item.cited = cited.contains(&n);
                }
            }
            doc.report = Some(state.deliverable.clone());
            doc.diagnostics = state.diagnostics.clone();
            if let Ok(updated) = serde_json::to_vec_pretty(&doc) {
                let _ = workspace::write_atomic(workspace_root, &corpus.items_rel_path, &updated);
            }
            items_file = Some(corpus.items_rel_path.clone());
        }
    } else if !state.workers.is_empty() {
        rounds = state.workers.len();
        report.push_str("## Research Angles Covered\n\n");
        for (i, w) in state.workers.iter().enumerate() {
            report.push_str(&format!("{}. {} (`{}`)\n", i + 1, w.angle, w.output_path));
        }
        report.push('\n');
    }

    workspace::write_atomic(workspace_root, &state.deliverable, report.as_bytes())?;

    let status = if draft.truncated.is_some() {
        "partial"
    } else {
        "ok"
    };
    // The parent can use the same research for a reply or for further work.
    // Preserve the report's numbering without repeating the entire corpus.
    let references: Vec<_> = state
        .corpus
        .iter()
        .flat_map(|corpus| &corpus.sources)
        .filter(|s| cited.contains(&s.index))
        .map(|s| {
            json!({
                "index": s.index, "title": s.title, "url": s.url,
                "headline_only": s.headline_only,
            })
        })
        .collect();
    Ok(json!({
        "status": status,
        "deliverable": state.deliverable,
        "items_file": items_file,
        "headline": draft.headline,
        "confidence": draft.confidence,
        "sources": source_count,
        "cited_count": cited.len(),
        "rounds": rounds,
        "attempts": draft.attempts,
        "uncited_flagged": draft.uncited_flagged,
        "diagnostics": state.diagnostics,
        "synthesis": {
            "text": draft.synthesis,
            "references": references
        }
    }))
}

fn expected_items(state: &WorkflowState) -> Vec<String> {
    if !state.workers.is_empty() {
        state.workers.iter().map(|w| w.id.clone()).collect()
    } else if !state.batches.is_empty() {
        state.batches.iter().map(|b| b.id.clone()).collect()
    } else {
        vec!["research".to_string()]
    }
}

fn state_summary(state: &WorkflowState) -> Value {
    json!({
        "phase": state.phase,
        "mode": state.mode,
        "deliverable": state.deliverable,
        "sources": state.corpus.as_ref().map(|c| c.sources.len()).unwrap_or(0),
        "batches": state.batches.len(),
        "workers": state.workers.len(),
        "blocked_reason": state.blocked_reason,
        "diagnostics": state.diagnostics
    })
}

fn read_source_markdown_files(dir: &Path, rel_dir: &str) -> Result<Vec<SavedSource>> {
    let mut entries: Vec<(String, std::path::PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".md") || name.starts_with('_') || is_generated_report_file(&name) {
            continue;
        }
        entries.push((name, path));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = Vec::new();
    for (name, path) in entries.into_iter().take(MAX_SOURCE_FILES) {
        let content = std::fs::read_to_string(&path)?;
        if content.trim().is_empty() {
            continue;
        }
        let url = extract_frontmatter_field(&content, "url").unwrap_or_else(|| name.clone());
        let title = extract_frontmatter_field(&content, "title").unwrap_or_else(|| name.clone());
        let source = extract_frontmatter_field(&content, "source").unwrap_or_default();
        let lang = extract_frontmatter_field(&content, "lang");
        let published = extract_frontmatter_field(&content, "published");
        let idx = out.len() + 1;
        let preview = octos_research::text::truncate_chars(&content, 1_500, "\n... (truncated)");
        out.push(SavedSource {
            index: idx,
            url,
            title,
            source,
            lang,
            published,
            file: Some(format!("{rel_dir}/{name}")),
            headline_only: false,
            preview,
            full_text: content,
        });
    }
    Ok(out)
}

fn is_generated_report_file(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".md") else {
        return false;
    };
    if stem == "_report" {
        return true;
    }
    let report_stem = stem
        .rsplit_once('-')
        .and_then(|(base, suffix)| {
            suffix
                .parse::<u32>()
                .ok()
                .filter(|index| *index >= 2)
                .map(|_| base)
        })
        .unwrap_or(stem);
    report_stem
        .strip_suffix("_report")
        .is_some_and(|topic| !topic.is_empty())
}

fn extract_frontmatter_field(content: &str, key: &str) -> Option<String> {
    let rest = content.strip_prefix("---\n")?;
    let end = rest.find("\n---")?;
    let prefix = format!("{key}:");
    for line in rest[..end].lines() {
        if let Some(v) = line.strip_prefix(&prefix) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Prevent over-stuffed LLM search queries (e.g. 20 company names crammed into one query)
/// from returning zero hits on SearXNG / Bing / DuckDuckGo. Preserves normal concise queries
/// verbatim; trims runaway multi-word queries to at most 10 whitespace tokens (or 80 CJK chars).
fn compact_search_query(raw: &str) -> String {
    let trimmed = raw.trim();
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() > 10 {
        return words[..10].join(" ");
    }
    if words.len() <= 2 && trimmed.chars().count() > 80 {
        return octos_research::text::truncate_chars(trimmed, 80, "")
            .trim()
            .to_string();
    }
    trimmed.to_string()
}

fn parse_gap_check_output(raw: &str, already_used: &[String]) -> (Vec<String>, Vec<String>) {
    let cleaned = raw
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    let Ok(v) = serde_json::from_str::<Value>(cleaned) else {
        return (Vec::new(), Vec::new());
    };
    let gaps: Vec<String> = v["gaps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .take(8)
        .collect();
    let mut seen: HashSet<String> = already_used
        .iter()
        .map(|q| q.split('[').next().unwrap_or(q).trim().to_ascii_lowercase())
        .collect();
    let mut queries = Vec::new();
    for q in v["follow_up_queries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let compacted = compact_search_query(q);
        if compacted.len() >= 3 && seen.insert(compacted.to_ascii_lowercase()) {
            queries.push(compacted);
            if queries.len() >= 4 {
                break;
            }
        }
    }
    (gaps, queries)
}

fn parse_plan_output(raw: &str, original_query: &str) -> (Vec<String>, BTreeMap<String, String>) {
    let cleaned = raw
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    if let Ok(v) = serde_json::from_str::<Value>(cleaned) {
        let angles: Vec<String> = v["angles"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(compact_search_query)
            .filter(|s| !s.is_empty())
            .take(8)
            .collect();
        let qbl: BTreeMap<String, String> = v["query_by_lang"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, val)| {
                let s = val.as_str()?.trim();
                (!s.is_empty()).then(|| (k.clone(), s.to_string()))
            })
            .collect();
        if !angles.is_empty() {
            return (angles, qbl);
        }
    }
    // Line-based fallback if the model answered with plain lines instead of JSON.
    let angles: Vec<String> = raw
        .lines()
        .map(|l| {
            l.trim()
                .trim_start_matches([
                    '-', '*', '•', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '.', ')',
                ])
                .trim()
        })
        .filter(|s| s.len() >= 4 && !s.starts_with('{') && !s.starts_with('}'))
        .map(str::to_string)
        .take(4)
        .collect();
    if !angles.is_empty() {
        (angles, BTreeMap::new())
    } else {
        (
            deep_search::generate_follow_up_queries(original_query, "", 2),
            BTreeMap::new(),
        )
    }
}

fn parse_synthesis_response(text: &str) -> (String, String, Option<f64>) {
    #[derive(Clone, Copy)]
    enum Sec {
        None,
        Headline,
        Confidence,
        Synthesis,
        Other,
    }
    let mut headline = String::new();
    let mut confidence: Option<f64> = None;
    let mut synthesis = String::new();
    let mut cur = Sec::None;

    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("###")
            && let Some(rest) = trimmed.strip_prefix("##")
        {
            cur = match rest.trim().to_ascii_lowercase().as_str() {
                "headline" => Sec::Headline,
                "confidence" => Sec::Confidence,
                "synthesis" | "answer" | "report" => Sec::Synthesis,
                _ => Sec::Other,
            };
            continue;
        }
        match cur {
            Sec::Headline if !trimmed.is_empty() && headline.is_empty() => {
                headline = trimmed.to_string();
            }
            Sec::Confidence if confidence.is_none() && !trimmed.is_empty() => {
                let cleaned =
                    trimmed.trim_matches(|c: char| !c.is_ascii_digit() && c != '.' && c != '-');
                if let Ok(v) = cleaned.parse::<f64>() {
                    confidence = Some(v.clamp(0.0, 1.0));
                }
            }
            Sec::Synthesis => {
                synthesis.push_str(line);
                synthesis.push('\n');
            }
            _ => {}
        }
    }

    let synthesis = synthesis.trim().to_string();
    let synthesis = if synthesis.is_empty() {
        text.trim().to_string()
    } else {
        synthesis
    };
    (synthesis, headline, confidence)
}

fn truncation_reason(raw: &str, synthesis: &str) -> Option<String> {
    let has_headline = raw.lines().any(|l| {
        l.trim()
            .trim_start_matches('#')
            .trim()
            .eq_ignore_ascii_case("headline")
    });
    let has_synthesis = raw.lines().any(|l| {
        l.trim().strip_prefix("##").is_some_and(|r| {
            matches!(
                r.trim().to_ascii_lowercase().as_str(),
                "synthesis" | "answer" | "report"
            )
        })
    });
    if has_headline && !has_synthesis {
        return Some("reply stopped before its Synthesis section".to_string());
    }
    octos_research::text::looks_cut_off(synthesis).map(|r| format!("synthesis {r}"))
}

fn extract_cited_indexes(text: &str) -> HashSet<usize> {
    let mut out = HashSet::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1
                && j < bytes.len()
                && bytes[j] == b']'
                && let Ok(s) = std::str::from_utf8(&bytes[i + 1..j])
                && let Ok(n) = s.parse::<usize>()
            {
                out.insert(n);
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plan_and_synthesis_sections_and_citations() {
        let (angles, qbl) = parse_plan_output(
            "```json\n{\"angles\":[\"a1\",\"a2\"],\"query_by_lang\":{\"zh\":\"测试\"}}\n```",
            "test",
        );
        assert_eq!(angles, vec!["a1", "a2"]);
        assert_eq!(qbl.get("zh").map(String::as_str), Some("测试"));

        let reply = "## Headline\nFast adoption.\n\n## Confidence\n0.85\n\n## Synthesis\n### Overview\nGrowth rose 40% [1]. Adoption accelerated [2][3].\nGaps: none\n";
        let (syn, head, conf) = parse_synthesis_response(reply);
        assert_eq!(head, "Fast adoption.");
        assert_eq!(conf, Some(0.85));
        assert!(syn.contains("### Overview"));
        assert!(truncation_reason(reply, &syn).is_none());
        let cited = extract_cited_indexes(&syn);
        assert!(cited.contains(&1) && cited.contains(&2) && cited.contains(&3));
    }

    #[tokio::test]
    async fn synthesize_research_state_machine_runs_prepare_next_finalize() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("research/demo");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(
            src_dir.join("01_example-com.md"),
            "---\nurl: https://example.com/a\ntitle: Demo Source\nsource: Example\n---\n\nRust 2026 grew 35%.\n",
        )
        .unwrap();

        let prep = dispatch(
            dir.path(),
            json!({
                "op": "prepare",
                "workflow": "synthesize_research",
                "input": {
                    "research_dir": "research/demo",
                    "query": "Rust 2026 growth",
                    "deliverable": "research/demo/final.md"
                }
            }),
            false,
        )
        .await
        .unwrap();
        let wf_id = prep["workflow_id"].as_str().unwrap().to_string();
        assert_eq!(prep["status"], "ready");

        // First `next` emits a packed single-turn `reduce` job.
        let n1 = dispatch(
            dir.path(),
            json!({
                "op": "next",
                "workflow": "synthesize_research",
                "workflow_id": wf_id
            }),
            false,
        )
        .await
        .unwrap();
        assert_eq!(n1["done"], false);
        let jobs = n1["jobs"].as_array().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["phase"], "reduce");
        assert_eq!(jobs[0]["allowed_tools"], json!([]));
        assert_eq!(jobs[0]["fresh_session"], true);
        let out_rel = jobs[0]["output_path"].as_str().unwrap();

        // Simulate worker writing the structured synthesis reply.
        workspace::write_atomic(
            dir.path(),
            out_rel,
            b"## Headline\nRust grew 35% in 2026.\n\n## Confidence\n0.9\n\n## Synthesis\nRust usage grew 35% in 2026 [1].\nGaps: none\n",
        )
        .unwrap();

        let n2 = dispatch(
            dir.path(),
            json!({
                "op": "next",
                "workflow": "synthesize_research",
                "workflow_id": wf_id
            }),
            false,
        )
        .await
        .unwrap();
        assert_eq!(n2["done"], true);

        let fin = dispatch(
            dir.path(),
            json!({
                "op": "finalize",
                "workflow": "synthesize_research",
                "workflow_id": wf_id
            }),
            false,
        )
        .await
        .unwrap();
        assert_eq!(fin["status"], "ok");
        assert_eq!(fin["cited_count"], 1);
        assert!(fin.get("final_answer").is_none());
        let report = std::fs::read_to_string(dir.path().join("research/demo/final.md")).unwrap();
        assert!(report.contains("Rust usage grew 35% in 2026 [1]."));
        assert!(report.contains("[1] <https://example.com/a>"));
        assert!(!report.contains("Rust 2026 grew 35%."));
        assert!(
            fin["synthesis"]["text"]
                .as_str()
                .unwrap()
                .contains("2026 [1]")
        );
        let references = fin["synthesis"]["references"].as_array().unwrap();
        assert_eq!(references.len(), 1);
        assert_eq!(references[0]["index"], 1);
        assert_eq!(references[0]["url"], "https://example.com/a");
    }

    #[tokio::test]
    async fn map_reduce_batches_and_truncation_retry_advance_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("research/large");
        std::fs::create_dir_all(&src_dir).unwrap();

        // Create 6 large sources (~25K chars each; clipped to 10K per source during
        // partitioning = 60K effective chars) so partitioning enters `Phase::Map`
        // with 2 balanced batches (not 6 single-source batches).
        for i in 1..=6 {
            let body = format!(
                "---\nurl: https://example.com/s{i}\ntitle: Source {i}\nsource: Example\n---\n\n{}",
                format!("Fact {i} measured at {}%. ", i * 10).repeat(1_200)
            );
            std::fs::write(src_dir.join(format!("{i:02}_example-com.md")), body).unwrap();
        }

        let prep = dispatch(
            dir.path(),
            json!({
                "op": "prepare",
                "workflow": "synthesize_research",
                "input": {
                    "research_dir": "research/large",
                    "query": "Large corpus benchmark"
                }
            }),
            false,
        )
        .await
        .unwrap();
        let wf_id = prep["workflow_id"].as_str().unwrap().to_string();

        // Next emits balanced map batches, all staying well under 256 KB after JSON encoding.
        let n_map = dispatch(
            dir.path(),
            json!({
                "op": "next",
                "workflow": "synthesize_research",
                "workflow_id": wf_id
            }),
            false,
        )
        .await
        .unwrap();
        let map_jobs = n_map["jobs"].as_array().unwrap();
        assert_eq!(
            map_jobs.len(),
            2,
            "expected 6 clipped sources to pack into 2 batches"
        );
        assert!(serde_json::to_string(&n_map).unwrap().len() < 220_000);
        for job in map_jobs {
            assert_eq!(job["phase"], "map");
            assert_eq!(job["effort"], "off");
            assert!(job.get("max_output_tokens").is_none());
            let out = job["output_path"].as_str().unwrap();
            workspace::write_atomic(dir.path(), out, b"Extracted fact [1] and [2].\n").unwrap();
        }

        // Next transitions to Reduce attempt 1.
        let n_red1 = dispatch(
            dir.path(),
            json!({
                "op": "next",
                "workflow": "synthesize_research",
                "workflow_id": wf_id
            }),
            false,
        )
        .await
        .unwrap();
        let red1 = &n_red1["jobs"][0];
        assert_eq!(red1["phase"], "reduce");
        assert_eq!(red1["effort"], "low");
        assert!(red1.get("max_output_tokens").is_none());
        assert_eq!(red1["state_key"], "reduce:attempt-1");
        let red1_out = red1["output_path"].as_str().unwrap();

        // Simulate a truncated attempt 1 (stops mid-sentence without terminal punctuation).
        workspace::write_atomic(
            dir.path(),
            red1_out,
            b"## Headline\nPartial.\n\n## Confidence\n0.5\n\n## Synthesis\nGrowth reached 10% [1] and then",
        )
        .unwrap();

        // Next must schedule attempt 2 with the retry note.
        let n_red2 = dispatch(
            dir.path(),
            json!({
                "op": "next",
                "workflow": "synthesize_research",
                "workflow_id": wf_id
            }),
            false,
        )
        .await
        .unwrap();
        assert_eq!(n_red2["done"], false);
        let red2 = &n_red2["jobs"][0];
        assert_eq!(red2["state_key"], "reduce:attempt-2");
        assert_eq!(red2["effort"], "off");
        assert!(
            red2["prompt"]
                .as_str()
                .unwrap()
                .contains("previous attempt")
        );
        let red2_out = red2["output_path"].as_str().unwrap();
        workspace::write_atomic(
            dir.path(),
            red2_out,
            b"## Headline\nBenchmarks improved.\n\n## Confidence\n0.85\n\n## Synthesis\nGrowth reached 10% [1] and 20% [2].\nGaps: none\n",
        )
        .unwrap();

        let n_done = dispatch(
            dir.path(),
            json!({
                "op": "next",
                "workflow": "synthesize_research",
                "workflow_id": wf_id
            }),
            false,
        )
        .await
        .unwrap();
        assert_eq!(n_done["done"], true);

        let fin = dispatch(
            dir.path(),
            json!({
                "op": "finalize",
                "workflow": "synthesize_research",
                "workflow_id": wf_id
            }),
            false,
        )
        .await
        .unwrap();
        assert_eq!(fin["status"], "ok");
        assert_eq!(fin["attempts"], 2);
        assert_eq!(fin["cited_count"], 2);
    }

    #[test]
    fn parses_gap_check_json_and_deduplicates_queries() {
        let raw = "```json\n{\"gaps\":[\"Missing 2025 revenue\",\"Missing ownership\"],\"follow_up_queries\":[\"ASML Neways 2025 revenue\",\"neways infestos acquisition 2021\",\"neways infestos acquisition 2021\",\"query3\",\"query4\",\"query5\",\"query6\"]}\n```";
        let used = vec!["ASML Neways 2025 revenue [en]".to_string()];
        let (gaps, queries) = parse_gap_check_output(raw, &used);
        assert_eq!(gaps.len(), 2);
        assert_eq!(
            queries,
            vec![
                "neways infestos acquisition 2021",
                "query3",
                "query4",
                "query5"
            ]
        );
        let (empty_g, empty_q) = parse_gap_check_output("not json", &used);
        assert!(empty_g.is_empty() && empty_q.is_empty());

        let stuffed = "ASML ASM International BESI Soitec Infineon STMicroelectronics NXP Aixtron Siltronic China revenue exposure 2026 annual report";
        let compacted = compact_search_query(stuffed);
        assert_eq!(compacted.split_whitespace().count(), 10);
        assert_eq!(
            compact_search_query("ASML China revenue 2026"),
            "ASML China revenue 2026"
        );
    }

    #[tokio::test]
    async fn deep_research_gap_check_appends_only_new_batches_or_advances_to_reduce() {
        let dir = tempfile::tempdir().unwrap();
        let make_src = |idx: usize| SavedSource {
            index: idx,
            url: format!("https://example.com/s{idx}"),
            title: format!("Source {idx}"),
            source: "Example".to_string(),
            lang: Some("en".to_string()),
            published: None,
            file: Some(format!("research/g/{idx:02}_example-com.md")),
            headline_only: false,
            preview: format!("Preview {idx}"),
            full_text: format!("Fact {idx}. ").repeat(1_200),
        };
        let mut state = WorkflowState {
            workflow: "deep_research".to_string(),
            workflow_id: "dr-gap-test".to_string(),
            coordinator: "main".to_string(),
            tool_prefix: "mcp__web-tools__".to_string(),
            mode: MODE_PACKED.to_string(),
            query: "ASML Neways".to_string(),
            focus: None,
            deliverable: "research/g/report.md".to_string(),
            phase: Phase::Map,
            search_params: Some(SavedSearchParams {
                depth: 2,
                max_results: 8,
                max_sources: None,
                max_chars_per_page: 20_000,
                lang: OneOrMany::default(),
                query_by_lang: BTreeMap::new(),
                region: None,
                since: None,
                category: None,
                max_per_domain: None,
                domains_allow: Vec::new(),
                domains_deny: Vec::new(),
                render: None,
                search_engine: None,
                objective: None,
                output_dir: Some("research/g".to_string()),
            }),
            plan_output_path: None,
            angles: Vec::new(),
            workers: Vec::new(),
            corpus: Some(DeepSearchCorpus {
                query: "ASML Neways".to_string(),
                slug: "asml-neways".to_string(),
                rel_dir: "research/g".to_string(),
                items_rel_path: "research/g/items.json".to_string(),
                queries_used: vec!["ASML Neways".to_string()],
                providers: vec!["searxng".to_string()],
                tried: vec!["searxng".to_string()],
                notes: Vec::new(),
                initial_answer: String::new(),
                sources: (1..=4).map(&make_src).collect(),
                failed_files: Vec::new(),
                skipped_count: 0,
            }),
            batches: vec![
                BatchSpec {
                    id: "batch-01".to_string(),
                    source_indices: vec![0, 1],
                    output_path: format!("{WF_ROOT}/dr-gap-test/batch_01.md"),
                },
                BatchSpec {
                    id: "batch-02".to_string(),
                    source_indices: vec![2, 3],
                    output_path: format!("{WF_ROOT}/dr-gap-test/batch_02.md"),
                },
            ],
            gap_check_done: false,
            gap_output_path: None,
            reduce_attempt: 0,
            reduce_output_path: None,
            draft: None,
            blocked_reason: None,
            diagnostics: Vec::new(),
        };

        // The same total applies when a workflow resumes for its gap check.
        state.search_params.as_mut().unwrap().max_sources = std::num::NonZeroUsize::new(4);
        assert!(!should_run_gap_check(&state));
        let params = state.search_params.as_ref().unwrap();
        let search = build_deep_search_args(&state.query, params, Vec::new());
        assert_eq!(search.remaining_sources(3), 1);
        assert_eq!(search.remaining_sources(4), 0);
        state.search_params.as_mut().unwrap().max_sources = None;

        // Mark initial map batches done -> advance_state enters GapCheck.
        for b in &state.batches {
            workspace::write_atomic(dir.path(), &b.output_path, b"Extracted [1].\n").unwrap();
        }
        advance_state(dir.path(), &mut state, false).await.unwrap();
        assert_eq!(state.phase, Phase::GapCheck);
        assert!(state.gap_output_path.is_some());

        // Appending 2 new sources adds only batch-03, preserving batch-01 and batch-02.
        state.corpus.as_mut().unwrap().sources.push(make_src(5));
        state.corpus.as_mut().unwrap().sources.push(make_src(6));
        append_map_batches_for_range(&mut state, 4);
        assert_eq!(state.batches.len(), 3);
        assert_eq!(state.batches[2].id, "batch-03");
        assert_eq!(state.batches[2].source_indices, vec![4, 5]);

        // Empty follow_up_queries in gap_check.json advances cleanly to Reduce and marks gap_check_done.
        let gap_rel = state.gap_output_path.clone().unwrap();
        workspace::write_atomic(
            dir.path(),
            &gap_rel,
            b"{\"gaps\": [], \"follow_up_queries\": []}",
        )
        .unwrap();
        advance_state(dir.path(), &mut state, false).await.unwrap();
        assert!(state.gap_check_done);
        assert_eq!(state.phase, Phase::Reduce);
    }
}
