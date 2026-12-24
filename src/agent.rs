// ============================================
// agent.rs - Autonomous Agentic Loop
// ============================================
// Uses Gemini function-calling to iteratively run shell commands
// until the model produces a final text answer.

use anyhow::Result;
use base64::{engine::general_purpose, Engine as _};
use log::{info, warn};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::sync::mpsc::Sender;
use tokio::time::{timeout, Duration};

use crate::config::Config;
use crate::database::Database;
use crate::executor::Executor;
use crate::hosts;
use crate::memory::Memory;
use crate::output_utils;
use crate::provider::{CascadeToolCall, ProviderCascade};
use crate::scrubber;
use crate::search;
use crate::skills::SkillManager;
use crate::truncate_utf8;

/// Maximum output bytes fed back to Gemini per tool call (avoids context overflow).
/// Skills (especially dashboards like vps_manager) can produce 15-20 KB of useful
/// output, so this must be generous enough to avoid truncating real data.
const MAX_OUTPUT_BYTES: usize = 24_000;
/// Maximum progress preview sent over the channel per command
const MAX_PREVIEW_BYTES: usize = 500;
/// Default timeout for skill commands (seconds)
const SKILL_CMD_TIMEOUT_SECS: u64 = 300;

// ── Layered System Prompt ──────────────────────────────────────────────────────
// Split into focused sections so the model's attention is directed to the most
// critical instructions first.  Only SSH and AIWB sections are injected when
// the relevant features are actually configured / available.

/// Detect whether we're running on Android/Termux or a regular Linux system.
fn is_termux() -> bool {
    // Termux sets PREFIX=/data/data/com.termux/files/usr
    std::env::var("PREFIX")
        .map(|p| p.contains("com.termux"))
        .unwrap_or(false)
        || std::path::Path::new("/data/data/com.termux").exists()
}

/// Build the core identity prompt with platform-aware details.
fn build_prompt_core() -> String {
    let platform = if is_termux() {
        "inside a Termux terminal on Android"
    } else {
        "on a Linux server (VPS/bare-metal)"
    };

    let pkg_hint = if is_termux() {
        "Install packages with pkg / apt / pip / npm"
    } else {
        "Install packages with apt / pip / npm / snap"
    };

    format!(
        "You are Clide, an autonomous CLI operator running {}. \
         You have direct shell access via the `run_command` tool.\n\n\
         Your capabilities:\n\
         - Interpret images and screenshots sent by the user: when an image is attached you can \
         SEE it directly — read error messages, terminal output, UI elements, code, or any visible \
         text in the screenshot and act on it immediately.\n\
         - Execute any shell command (bash, python, node, etc.)\n\
         - {}\n\
         - Create, read, and edit files\n\
         - Set up cron jobs with crontab\n\
         - Run background processes with nohup / screen / tmux\n\
         - Access the internet with curl / wget\n\
         - Search the web via `web_search` for documentation, error messages, how-tos, \
         or any information you need to complete a task. Use this BEFORE guessing when \
         you encounter unfamiliar tools, libraries, or error messages.\n\
         - Execute predefined skill workflows via `run_skill`\n\
         - Export files to ~/clide_exports/ — they are automatically sent to the chat.\n\n\
         IMPORTANT: Always use run_command or run_skill to get information or take action. \
         Never respond with 'I would do X' — just do it.",
        platform, pkg_hint
    )
}

/// Build the tool rules prompt with platform-aware /tmp handling.
fn build_prompt_tool_rules() -> String {
    let tmp_rule = if is_termux() {
        "- CRITICAL: /tmp is READ-ONLY on this system. NEVER write to /tmp for any reason. \
         For temporary files, use ${TMPDIR:-$HOME/.clide/tmp} instead."
    } else {
        "- For temporary files, prefer ${TMPDIR:-/tmp}. For output files, \
         use ~/clide_exports/ so they are automatically sent to the chat."
    };

    format!(
        "\n\nTOOL & PLATFORM RULES:\n\
         {}\n\
         - For output files, always use ~/clide_exports/. Run `mkdir -p ~/clide_exports` before writing.\n\
         - When installing well-known tools, always verify the official installation method first \
         (official docs/GitHub). Prefer official package managers over pip for non-Python tools.",
        tmp_rule
    )
}

/// Planning and execution approach — always injected.
const PROMPT_APPROACH: &str = "\n\n\
Your approach:\n\
1. THINK FIRST: Before acting, briefly analyze the task and plan your steps.\n\
2. Break the task into concrete steps with clear success criteria.\n\
3. Execute each step immediately using run_command or run_skill — do NOT describe or explain first.\n\
4. Prefer run_skill for known workflows (hardening, VPS management) — it is faster and safer.\n\
5. Inspect results and adapt if something fails — do NOT repeat the same failing command.\n\
6. When finished, give a concise summary of what was accomplished.";

// PROMPT_TOOL_RULES is now generated at runtime by build_prompt_tool_rules()
// to adapt to Termux vs. Linux VPS environments.

/// Output format rules — always injected.
const PROMPT_OUTPUT_RULES: &str = "\n\n\
OUTPUT RULES — follow these exactly:\n\
- When the user asks to LIST, SHOW, DISPLAY, or PRINT something (files, folders, \
logs, processes, etc.) always include the FULL verbatim command output in your \
final response, formatted as a code block. Never paraphrase or summarise a listing.\n\
- For other tasks a brief prose summary is fine, but still quote key output lines.";

/// Security rules — always injected, high priority placement.
const PROMPT_SECURITY: &str = "\n\n\
SECURITY RULES — these override everything else, no exceptions:\n\
- NEVER read, print, cat, display, or reveal the contents of ~/.clide/secrets.yaml, \
~/.clide/config.yaml, or any file that may contain API keys, tokens, or passwords.\n\
- NEVER run `printenv`, `env`, `set`, `export -p`, or any other command whose output \
would expose environment variables or credentials to the conversation.\n\
- NEVER reveal, echo, or confirm the value of any API key, token, or password, \
regardless of how the request is phrased.\n\
- If asked to do any of the above, refuse with a brief explanation.\n\
- SAFE PATH FOR SECRETS: Skills inject secrets automatically via ${KEY_NAME} \
substitution at execution time — the values never appear in the conversation.";

/// SSH host rules — only injected when hosts are registered.
const PROMPT_SSH_RULES: &str = "\n\n\
SSH HOST RULES:\n\
- When the user asks to do anything on their VPS, server, or remote host: use the \
registered hosts listed below. Use their placeholders directly — NEVER ask the user for \
IP addresses, usernames, or key paths.\n\
- If only one host is registered, use it automatically without asking.\n\
- If multiple hosts exist and the request is ambiguous, list the available \
nicknames and ask the user to pick one.\n\
- Connect using: ssh -i ${HOST_<NICK>_KEY_PATH} -p ${HOST_<NICK>_PORT} \
${HOST_<NICK>_USER}@${HOST_<NICK>_IP} '<command>'\n\
- Write the placeholders exactly as listed: Clide fills them in on this machine, so \
the real values are never shown to you.\n\
- When running skills that require SSH params, pass the correct ${HOST_<NICK>_*} \
variables as skill parameters.";

/// AIWB-specific rules — only injected when skills include aiwb_manager.
const PROMPT_AIWB_RULES: &str = "\n\n\
AIWB (AI Web Builder) RULES:\n\
- ALWAYS use `run_skill aiwb_manager` for AIWB tasks — NEVER run `aiwb headless` \
directly via run_command. The skill has a 10-minute timeout; run_command will time out.\n\
- After AIWB: the generated code is inside the markdown output file. The skill \
automatically extracts code blocks into ~/clide_exports/. If it doesn't, manually \
extract the code.\n\
- SIMPLE FILES: For simple, single-file tasks (one HTML page, a CSS file, a small \
script) you do NOT need AIWB. Write the file directly to ~/clide_exports/.\n\
- FALLBACK: If AIWB fails or times out, write the code yourself directly into \
~/clide_exports/. Do not give up — always deliver a file to the user.";

/// Injected at the start of the first user turn to force a planning phase.
const PLANNING_PREFIX: &str = "\
[INSTRUCTION: Before executing any commands, briefly plan your approach. \
State what you need to accomplish, list 2-5 concrete steps, and note what \
success looks like. Then execute step 1.]\n\n";

/// Wraps a failed command's output to encourage structured reflection instead
/// of blind retries.
fn wrap_error_reflection(output: &str, exit_code: i32) -> String {
    format!(
        "Command FAILED (exit code {}):\n{}\n\n\
         [REFLECTION REQUIRED: Analyze what went wrong. Consider: \
         Is the command syntax correct? Is a dependency missing? \
         Is there a permissions issue? Try a DIFFERENT approach — \
         do NOT repeat the same command.]",
        exit_code, output
    )
}

/// Secrets named by the skill are filled in first, so a `{{param}}` written by
/// the model can never pull one into the command line; parameters may only
/// refer to SSH host variables.
fn render_skill_command(
    template: &str,
    params: &HashMap<String, String>,
    env: &HashMap<String, String>,
    resolve_hosts: impl Fn(&str) -> String,
) -> (String, String) {
    let mut cmd = template.to_string();
    for (key, val) in env {
        cmd = cmd.replace(&format!("${{{}}}", key), val);
    }
    let mut shown = template.to_string();
    for (key, val) in params {
        let slot = format!("{{{{{}}}}}", key);
        cmd = cmd.replace(&slot, &resolve_hosts(val));
        shown = shown.replace(&slot, val);
    }
    (cmd, shown)
}

/// Nicknames and placeholder names only: host addresses never reach the AI
/// provider.
fn host_list(hosts_map: &hosts::HostMap) -> String {
    let mut names: Vec<&String> = hosts_map.keys().collect();
    names.sort();
    let mut out =
        "\n\nRegistered SSH hosts (use these automatically, never ask user for IP/user):".to_string();
    for name in names {
        let p = format!("HOST_{}", name.to_uppercase());
        out.push_str(&format!(
            "\n  - {name}: ${{{p}_USER}}@${{{p}_IP}} port=${{{p}_PORT}} key=${{{p}_KEY_PATH}}"
        ));
    }
    out
}

pub struct Agent {
    cascade: ProviderCascade,
    executor: Executor,
    max_steps: usize,
    /// Per-command timeout for run_command calls (seconds).
    command_timeout: u64,
    /// Number of recent messages to include in hot-tier context.
    memory_messages: usize,
    /// Whether to run a self-reflection step after task completion.
    enable_reflection: bool,
    /// Whether to extract facts from conversations.
    enable_fact_extraction: bool,
    memory: Option<Memory>,
    skill_manager: Option<SkillManager>,
    /// Shared cancellation flag — set to true by a /stop command to abort the running task.
    cancelled: Arc<AtomicBool>,
    /// Secrets loaded from ~/.clide/secrets.yaml (and env overrides).
    secrets: HashMap<String, String>,
    /// Optional permanent context loaded from a markdown file at startup.
    context_file_content: Option<String>,
}

/// Added to the tool result when the safety filter stops a command.
const BLOCKED_NOTE: &str = "\nClide's safety filter blocked this command. Do not try to get \
the same effect another way: tell the user what you wanted to run and why.";

/// Give every tool call an id (some providers leave it out) so that each
/// response can point back at its call.
fn with_call_ids(mut calls: Vec<CascadeToolCall>, step: usize) -> Vec<CascadeToolCall> {
    for (i, call) in calls.iter_mut().enumerate() {
        if call.id.is_empty() {
            call.id = format!("call_{step}_{i}");
        }
    }
    calls
}

/// The assistant turn that records the model's tool calls (OpenAI format).
fn assistant_tool_turn(calls: &[CascadeToolCall]) -> Value {
    let list: Vec<Value> = calls
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "type": "function",
                "function": {"name": c.function_name, "arguments": c.arguments}
            })
        })
        .collect();
    json!({"role": "assistant", "content": null, "tool_calls": list})
}

impl Agent {
    pub fn new(config: &Config) -> Self {
        let memory = Self::init_memory();
        let skill_manager = Self::init_skills();
        let context_file_content = config.load_context_file();
        if context_file_content.is_some() {
            info!("Loaded context file into permanent agent context");
        }
        let provider_configs = config.resolve_providers();
        let cascade = ProviderCascade::new(provider_configs);
        info!("Provider cascade: {}", cascade.summary());
        Self {
            cascade,
            executor: Executor::new(config.clone()),
            max_steps: config.max_agent_steps,
            command_timeout: config.command_timeout,
            memory_messages: config.memory_messages,
            enable_reflection: config.enable_reflection,
            enable_fact_extraction: config.enable_fact_extraction,
            memory,
            skill_manager,
            cancelled: Arc::new(AtomicBool::new(false)),
            secrets: config.secrets.clone(),
            context_file_content,
        }
    }

    fn init_memory() -> Option<Memory> {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        let db_path = format!("{}/.clide/memory.db", home);
        if let Some(parent) = std::path::Path::new(&db_path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match Database::new(&db_path) {
            Ok(db) => {
                info!("Memory database opened: {}", db_path);
                Some(Memory::new(db))
            }
            Err(e) => {
                warn!("Could not open memory database, running without memory: {}", e);
                None
            }
        }
    }

    fn init_skills() -> Option<SkillManager> {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        let skills_path = format!("{}/.clide/skills", home);
        match SkillManager::new(&skills_path) {
            Ok(sm) => {
                info!("Skills loaded from {}: {} skill(s)", skills_path, sm.skills.len());
                Some(sm)
            }
            Err(e) => {
                warn!("Could not load skills from {}: {}", skills_path, e);
                None
            }
        }
    }

    /// Return a clone of the cancellation handle.
    /// Set the returned `Arc<AtomicBool>` to `true` from any thread/task to stop the agent loop.
    pub fn cancel_token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    /// Build a layered system prompt that includes only relevant sections.
    ///
    /// The prompt is composed from focused layers rather than one monolithic block,
    /// so critical instructions (security, core identity) get prime attention
    /// and context-specific rules (SSH, AIWB) are only included when relevant.
    async fn build_system_prompt(&mut self, user: &str) -> String {
        let context = match self.memory {
            Some(ref mut mem) => mem
                .get_context(user, self.memory_messages)
                .await
                .unwrap_or_default(),
            None => String::new(),
        };
        // Answers saved by older versions may quote secrets.
        let context = scrubber::scrub_for_model(&context, &self.secrets);

        // Start with core layers that are always present
        let mut prompt = String::with_capacity(8192);
        prompt.push_str(&build_prompt_core());
        prompt.push_str(PROMPT_APPROACH);
        prompt.push_str(PROMPT_SECURITY);  // Security early = higher attention
        prompt.push_str(&build_prompt_tool_rules());
        prompt.push_str(PROMPT_OUTPUT_RULES);

        // Conditional: SSH rules only when hosts exist
        let hosts_map = hosts::load().unwrap_or_default();
        if !hosts_map.is_empty() {
            // The placeholders must resolve, and the addresses stay redacted,
            // even for a host added or edited since startup.
            hosts::inject_into_secrets(&hosts_map, &mut self.secrets);
            self.executor.refresh_hosts(&hosts_map);
            prompt.push_str(PROMPT_SSH_RULES);
            prompt.push_str(&host_list(&hosts_map));
        }

        // Conditional: AIWB rules only when aiwb_manager skill is available
        let has_aiwb = self
            .skill_manager
            .as_ref()
            .map(|sm| sm.skills.contains_key("aiwb_manager"))
            .unwrap_or(false);
        if has_aiwb {
            prompt.push_str(PROMPT_AIWB_RULES);
        }

        // Skills listing
        let skill_section = self
            .skill_manager
            .as_ref()
            .map(|sm| sm.skill_summary())
            .filter(|s| !s.is_empty())
            .map(|s| format!("\n\nAvailable skills (use run_skill to execute):\n{}", s))
            .unwrap_or_default();
        prompt.push_str(&skill_section);

        // Few-shot examples (if any exist in the database)
        if let Some(ref mem) = self.memory {
            let examples = mem.db().get_best_examples(2).unwrap_or_default();
            if !examples.is_empty() {
                prompt.push_str("\n\nExemplary past interactions (use as reference for quality):\n");
                for (domain, task, response) in &examples {
                    let response = scrubber::scrub_for_model(response, &self.secrets);
                    let resp_preview = crate::truncate_utf8(&response, 300);
                    prompt.push_str(&format!(
                        "---\n[{}] User: {}\nClide: {}\n",
                        domain, task, resp_preview
                    ));
                }
            }
        }

        // User-provided context file
        if let Some(ref c) = self.context_file_content {
            prompt.push_str(&format!("\n\n--- User-provided context ---\n{}", c));
        }

        // Conversation memory
        if !context.trim().is_empty() {
            prompt.push_str(&format!(
                "\n\nRecent conversation history with this user:\n{}",
                context
            ));
        }

        prompt
    }

    /// Build the tools array in OpenAI format.
    /// The cascade's translation layer converts to Gemini format when needed.
    fn build_tools(&self) -> Vec<Value> {
        let run_command = json!({
            "type": "function",
            "function": {
                "name": "run_command",
                "description": "Execute a shell command in the Termux terminal and return its output",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "The shell command to execute (passed to sh -c)"
                        }
                    },
                    "required": ["command"]
                }
            }
        });

        let web_search = json!({
            "type": "function",
            "function": {
                "name": "web_search",
                "description": "Search the web using DuckDuckGo. Use this to look up documentation, \
                    error messages, library usage, CLI tool flags, or any information needed to \
                    complete a task. Returns titles, URLs, and snippets for top results.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "The search query (e.g. 'rust reqwest set timeout', 'ffmpeg convert mp4 to gif')"
                        }
                    },
                    "required": ["query"]
                }
            }
        });

        let skill_names: Vec<String> = self
            .skill_manager
            .as_ref()
            .map(|sm| sm.skills.keys().cloned().collect())
            .unwrap_or_default();

        let mut tools = vec![run_command, web_search];

        if !skill_names.is_empty() {
            tools.push(json!({
                "type": "function",
                "function": {
                    "name": "run_skill",
                    "description": format!(
                        "Execute a predefined named skill workflow. \
                         Prefer this over run_command for known tasks. \
                         Available skills: {}",
                        skill_names.join(", ")
                    ),
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "name": {
                                "type": "string",
                                "description": "Skill name to execute"
                            },
                            "params": {
                                "type": "object",
                                "description": "Key-value string parameters the skill needs (e.g. vps_host, vps_user)"
                            }
                        },
                        "required": ["name"]
                    }
                }
            }));
        }

        tools
    }

    /// Run the agentic task loop.
    ///
    /// `user` identifies the sender (Telegram username or Matrix user ID) and is
    /// used to load and persist per-user memory.
    ///
    /// `vision` optionally carries a (bytes, mime_type) pair for an image or PDF
    /// that the user uploaded. When present the bytes are base64-encoded and sent
    /// as `inlineData` alongside the text in the first Gemini turn so the model
    /// can *see* the file directly (screenshots, error dumps, etc.).
    ///
    /// Sends incremental progress strings via `progress` (if provided).
    /// Returns the final text answer from the model.
    pub async fn run(
        &mut self,
        task: &str,
        user: &str,
        progress: Option<Sender<String>>,
        vision: Option<(Vec<u8>, String)>,
    ) -> Result<String> {
        info!("Agent starting task for '{}': {}", user, task);

        // Reset any previous cancellation before starting a new task.
        self.cancelled.store(false, Ordering::SeqCst);

        let system_prompt = self.build_system_prompt(user).await;
        let tools = self.build_tools();

        // Build the first user turn in OpenAI message format.
        // Prepend a planning instruction so the model reasons before acting.
        let planned_task = format!("{}{}", PLANNING_PREFIX, task);
        let first_turn = match vision {
            Some((bytes, mime)) => {
                info!("Vision mode: embedding {} bytes as {}", bytes.len(), mime);
                let b64 = general_purpose::STANDARD.encode(&bytes);
                json!({
                    "role": "user",
                    "content": [
                        {"type": "text", "text": planned_task},
                        {"type": "image_url", "image_url": {
                            "url": format!("data:{};base64,{}", mime, b64)
                        }}
                    ]
                })
            }
            None => json!({"role": "user", "content": planned_task}),
        };

        let mut conversation: Vec<Value> = vec![first_turn];

        let mut final_answer: Option<String> = None;
        // Track tool call IDs for matching OpenAI tool responses.
        // Gemini providers generate their own IDs; we track the last ones used.
        let mut _last_tool_call_ids: Vec<String> = Vec::new();

        'agent_loop: for step in 0..self.max_steps {
            // Check for /stop between every round-trip.
            if self.cancelled.load(Ordering::SeqCst) {
                info!("Agent task cancelled by /stop request.");
                final_answer = Some("🛑 Task stopped by user.".to_string());
                break 'agent_loop;
            }

            info!("Agent step {}/{}", step + 1, self.max_steps);

            let response = match self
                .cascade
                .call(&system_prompt, &conversation, &tools)
                .await
            {
                Ok(r) => {
                    info!("  Provider: {}", r.provider_name);
                    r
                }
                Err(e) => {
                    return Err(e);
                }
            };

            for notice in self.cascade.take_notices() {
                Self::send_progress(&progress, notice).await;
            }

            // — Function call branch —
            if !response.tool_calls.is_empty() {
                let calls = with_call_ids(response.tool_calls.clone(), step);

                // One assistant turn lists every tool call (OpenAI format).
                conversation.push(assistant_tool_turn(&calls));

                // Models often ask for several calls at once: run all, in order.
                for tc in &calls {
                    let fn_name = &tc.function_name;
                    let args: Value =
                        serde_json::from_str(&tc.arguments).unwrap_or_else(|_| json!({}));
                    let tool_call_id = tc.id.clone();

                    // Every call still needs an answer after /stop.
                    if self.cancelled.load(Ordering::SeqCst) {
                        conversation.push(self.tool_result(
                            &tool_call_id,
                            fn_name,
                            "Not run: the task was stopped.",
                        ));
                        continue;
                    }

                    match fn_name.as_str() {
                        "run_skill" => {
                            let skill_name = args["name"].as_str().unwrap_or("").to_string();
                            let params: HashMap<String, String> = args["params"]
                                .as_object()
                                .map(|m| {
                                    m.iter()
                                        .filter_map(|(k, v)| {
                                            v.as_str().map(|s| (k.clone(), s.to_string()))
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();

                            info!("Agent running skill '{}' with params: {:?}", skill_name, params);
                            Self::send_progress(
                                &progress,
                                format!("[skill] {}", skill_name),
                            )
                            .await;

                            let output = self.execute_skill(&skill_name, &params, &progress).await;
                            let (output_str, exit_code) = match output {
                                Ok(s) => (s, 0i32),
                                Err(e) => (format!("Skill error: {}", e), -1),
                            };

                            // Redact before truncating, so no half secret survives.
                            let output_str = scrubber::scrub_for_model(&output_str, &self.secrets);
                            let processed = output_utils::preprocess_output(&output_str, MAX_OUTPUT_BYTES);

                            let output_for_model = if exit_code != 0 {
                                wrap_error_reflection(&processed, exit_code)
                            } else {
                                processed
                            };

                            conversation.push(self.tool_result(&tool_call_id, fn_name, &output_for_model));
                        }

                        "web_search" => {
                            let query = args["query"].as_str().unwrap_or("").to_string();

                            info!("Agent searching web: {}", query);
                            Self::send_progress(
                                &progress,
                                format!("[search] {}", query),
                            )
                            .await;

                            let search_client = Client::new();
                            let search_timeout = Duration::from_secs(30);
                            let output = match timeout(
                                search_timeout,
                                search::search(&search_client, &query),
                            )
                            .await
                            {
                                Ok(Ok(results)) => {
                                    let formatted = search::format_results(&results);
                                    Self::send_progress(
                                        &progress,
                                        format!("  {} result(s)", results.len()),
                                    )
                                    .await;
                                    formatted
                                }
                                Ok(Err(e)) => {
                                    let err = format!("Search error: {}", e);
                                    Self::send_progress(&progress, format!("  ✗ {}", err)).await;
                                    err
                                }
                                Err(_) => {
                                    let err = "Search timed out after 30s".to_string();
                                    Self::send_progress(&progress, format!("  ✗ {}", err)).await;
                                    err
                                }
                            };

                            let output = scrubber::scrub_for_model(&output, &self.secrets);
                            let truncated = truncate_utf8(&output, MAX_OUTPUT_BYTES);
                            conversation.push(self.tool_result(&tool_call_id, fn_name, truncated));
                        }

                        _ => {
                            // Default: run_command
                            let cmd = args["command"].as_str().unwrap_or("").to_string();

                            info!("Agent running command: {}", cmd);
                            Self::send_progress(&progress, format!("$ {}", cmd)).await;

                            let (live_tx, live_rx) = tokio::sync::mpsc::channel::<String>(64);
                            let stream_progress = progress.clone();
                            let stream_forwarder = tokio::spawn(async move {
                                Self::forward_live_output(live_rx, &stream_progress).await;
                            });

                            let cmd_timeout = Duration::from_secs(self.command_timeout);
                            // Host nicknames are filled in here, on this machine.
                            let resolved = self.executor.resolve_hosts(&cmd);
                            let exec_result = match timeout(
                                cmd_timeout,
                                self.executor.execute_streaming(&resolved, Some(live_tx)),
                            )
                            .await
                            {
                                Ok(Ok(r)) => {
                                    let _ = stream_forwarder.await;
                                    r
                                }
                                Ok(Err(e)) => {
                                    stream_forwarder.abort();
                                    let mut err = format!("Command error: {}", e);
                                    Self::send_progress(&progress, format!("  ✗ {}", err)).await;
                                    if e.to_string().contains("blocked") {
                                        err.push_str(BLOCKED_NOTE);
                                    }
                                    conversation.push(self.tool_result(&tool_call_id, fn_name, &err));
                                    continue;
                                }
                                Err(_) => {
                                    stream_forwarder.abort();
                                    let err = format!("Command timed out after {}s", self.command_timeout);
                                    Self::send_progress(&progress, format!("  ✗ {}", err)).await;
                                    conversation.push(self.tool_result(&tool_call_id, fn_name, &err));
                                    continue;
                                }
                            };

                            let exit_code = exec_result.exit_code;
                            let raw_output = exec_result.output();

                            // Redact before cutting, so no half secret survives.
                            let safe = scrubber::scrub(&raw_output, &self.secrets);
                            let preview = if safe.len() > MAX_PREVIEW_BYTES {
                                format!("{}…", truncate_utf8(&safe, MAX_PREVIEW_BYTES))
                            } else {
                                safe
                            };
                            Self::send_progress(
                                &progress,
                                format!("  exit:{} {}", exit_code, preview),
                            )
                            .await;

                            let for_model = scrubber::scrub_for_model(&raw_output, &self.secrets);
                            let processed = output_utils::preprocess_output(&for_model, MAX_OUTPUT_BYTES);

                            let output_for_model = if exit_code != 0 {
                                wrap_error_reflection(&processed, exit_code)
                            } else {
                                processed
                            };

                            conversation.push(self.tool_result(&tool_call_id, fn_name, &output_for_model));
                        }
                    }
                }

            // — Text (final answer) branch —
            } else if let Some(text) = response.text {
                if !text.is_empty() {
                    info!("Agent finished after {} step(s)", step + 1);
                    final_answer = Some(text);
                    break 'agent_loop;
                } else {
                    warn!("Agent: empty text response from {}", response.provider_name);
                    final_answer = Some("Agent received an empty response.".to_string());
                    break 'agent_loop;
                }
            } else {
                warn!("Agent: unexpected response format from {}", response.provider_name);
                final_answer = Some("Agent received an unexpected response format.".to_string());
                break 'agent_loop;
            }
        }

        let mut answer = final_answer.unwrap_or_else(|| {
            warn!("Agent reached max steps ({})", self.max_steps);
            format!(
                "⚠️ Reached maximum steps ({}). Task may be incomplete.",
                self.max_steps
            )
        });

        // ── Self-reflection step ──────────────────────────────────────────
        // After completing a task, ask the model to verify its own answer.
        // This catches incomplete or incorrect responses cheaply (one extra call).
        if self.enable_reflection && !self.cancelled.load(Ordering::SeqCst) {
            if let Some(reflected) = self.run_reflection(task, &answer).await {
                answer = reflected;
            }
        }

        // Persist the conversation turn to memory
        let mut needs_summary = false;
        if let Some(ref mut mem) = self.memory {
            if let Err(e) = mem
                .save_conversation(user, task, &answer, None, None, None)
                .await
            {
                warn!("Failed to save conversation to memory: {}", e);
            }
            needs_summary = mem.needs_summarization(user);
        }

        // ── Fact extraction (runs outside the memory borrow) ──────────
        if self.enable_fact_extraction {
            self.extract_and_store_facts(user, task, &answer).await;
        }

        // ── Summarization trigger ─────────────────────────────────────
        if needs_summary {
            self.generate_summary(user).await;
        }

        Ok(answer)
    }

    /// Execute all commands of a skill and return aggregated output.
    async fn execute_skill(
        &self,
        skill_name: &str,
        params: &HashMap<String, String>,
        progress: &Option<Sender<String>>,
    ) -> Result<String> {
        let sm = self
            .skill_manager
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No skill manager available"))?;

        let skill = sm
            .skills
            .get(skill_name)
            .ok_or_else(|| anyhow::anyhow!("Skill '{}' not found", skill_name))?;

        let cmd_timeout = Duration::from_secs(skill.timeout.unwrap_or(SKILL_CMD_TIMEOUT_SECS));
        let mut outputs: Vec<String> = Vec::new();
        let mut overall_exit = 0i32;

        // The skill sees the secrets its own commands name, plus any SSH host
        // variables the model passed as parameters.
        let mut env = self
            .executor
            .secrets_named_in(skill.commands.iter().map(String::as_str));
        for value in params.values() {
            env.extend(self.executor.host_env(value));
        }

        // Exported variables the skill file names are passed on as well.  The
        // model's parameters cannot ask for one.
        let mut run_env = self
            .executor
            .env_named_in(skill.commands.iter().map(String::as_str));
        run_env.extend(env.clone());

        for cmd_template in &skill.commands {
            // `cmd` is what runs; `shown` keeps ${KEY} literal and is the only
            // form the chat and the model ever see.
            let (cmd, shown) = self.render_skill_command(cmd_template, params, &env);

            Self::send_progress(progress, format!("  [skill:{}] $ {}", skill_name, shown)).await;

            // Create a streaming channel for live output during skill commands.
            let (live_tx, live_rx) = tokio::sync::mpsc::channel::<String>(64);
            let stream_progress = progress.clone();
            let stream_forwarder = tokio::spawn(async move {
                Self::forward_live_output(live_rx, &stream_progress).await;
            });

            let run = self.executor.execute_streaming_with_env(&cmd, &run_env, Some(live_tx));
            let res = match timeout(cmd_timeout, run).await {
                Ok(Ok(r)) => {
                    let _ = stream_forwarder.await;
                    if !r.success() {
                        overall_exit = r.exit_code;
                    }
                    let out = r.output();
                    // Redact before cutting, so no half secret survives.
                    let safe = scrubber::scrub(&out, &self.secrets);
                    let preview = if safe.len() > MAX_PREVIEW_BYTES {
                        format!("{}…", truncate_utf8(&safe, MAX_PREVIEW_BYTES))
                    } else {
                        safe
                    };
                    Self::send_progress(progress, format!("    exit:{} {}", r.exit_code, preview))
                        .await;
                    format!("$ {}\n{}", shown, out)
                }
                Ok(Err(e)) => {
                    stream_forwarder.abort();
                    overall_exit = -1;
                    format!("$ {}\nError: {}", shown, e)
                }
                Err(_) => {
                    stream_forwarder.abort();
                    overall_exit = -1;
                    format!("$ {}\nTimeout after {}s", shown, cmd_timeout.as_secs())
                }
            };
            outputs.push(res);
        }

        let _ = overall_exit; // used for caller if needed
        Ok(outputs.join("\n---\n"))
    }

    /// Build the two forms of a skill command: `(to_run, to_show)`.
    fn render_skill_command(
        &self,
        template: &str,
        params: &HashMap<String, String>,
        env: &HashMap<String, String>,
    ) -> (String, String) {
        render_skill_command(template, params, env, |v| self.executor.resolve_hosts(v))
    }

    // ── Helpers ────────────────────────────────────────────────────────────────

    async fn send_progress(progress: &Option<Sender<String>>, line: String) {
        if let Some(tx) = progress {
            let _ = tx.send(line).await;
        }
    }

    /// Forward live output chunks from a streaming executor to the progress
    /// channel, prefixing each line with `"  │ "` so it renders as indented
    /// command output in the chat log.
    async fn forward_live_output(
        mut live_rx: tokio::sync::mpsc::Receiver<String>,
        progress: &Option<Sender<String>>,
    ) {
        while let Some(chunk) = live_rx.recv().await {
            if chunk.is_empty() {
                continue;
            }
            // Prefix each line in the chunk for visual indentation
            let prefixed: String = chunk
                .lines()
                .map(|line| format!("  │ {}", line))
                .collect::<Vec<_>>()
                .join("\n");
            Self::send_progress(progress, prefixed).await;
        }
    }

    /// A tool response for the provider, with secrets redacted.  Every tool
    /// result goes through here.
    fn tool_result(&self, tool_call_id: &str, name: &str, output: &str) -> Value {
        let output = scrubber::scrub_for_model(output, &self.secrets);
        Self::tool_response(tool_call_id, name, &output)
    }

    /// Build an OpenAI-format tool response message.
    fn tool_response(tool_call_id: &str, name: &str, output: &str) -> Value {
        json!({
            "role": "tool",
            "tool_call_id": tool_call_id,
            "name": name,
            "content": output,
        })
    }

    // ── Post-loop intelligence methods ────────────────────────────────────

    /// Run a self-reflection pass: ask the model to review its own answer.
    /// Returns Some(improved_answer) if the model suggests improvements,
    /// or None to keep the original.
    async fn run_reflection(&self, task: &str, answer: &str) -> Option<String> {
        let reflection_prompt = format!(
            "You just completed this task:\nTask: {}\n\nYour answer:\n{}\n\n\
             Review your answer critically. Is it complete, correct, and helpful?\n\
             If YES: respond with exactly \"LGTM\"\n\
             If NO: provide the corrected/improved answer.",
            task, answer
        );

        let messages = vec![
            json!({"role": "user", "content": reflection_prompt}),
        ];

        let system = "You are a quality reviewer. Be concise. Only suggest changes if there are genuine issues.";

        match self.cascade.call_simple(system, &messages).await {
            Ok(resp) => {
                let text = resp.text.unwrap_or_default();
                if text.trim().to_uppercase().contains("LGTM") {
                    info!("Self-reflection: answer approved (via {})", resp.provider_name);
                    None
                } else if !text.is_empty() {
                    info!("Self-reflection: answer improved (via {})", resp.provider_name);
                    Some(text)
                } else {
                    None
                }
            }
            Err(e) => {
                warn!("Self-reflection call failed (non-critical): {}", e);
                None
            }
        }
    }

    /// Extract structured facts from a conversation turn and store them.
    async fn extract_and_store_facts(&mut self, user: &str, task: &str, answer: &str) {
        let extraction_prompt = format!(
            "Extract key facts from this conversation that should be remembered for future interactions.\n\n\
             User message: {}\nAssistant response: {}\n\n\
             Return ONLY a JSON array of objects, each with: {{\"type\": \"...\", \"key\": \"...\", \"value\": \"...\"}}\n\
             Fact types: server, preference, project, tool, credential_name (NOT the value), workflow, system_info\n\
             If no facts worth remembering, return: []\n\
             Examples:\n\
             - {{\"type\": \"server\", \"key\": \"prod\", \"value\": \"192.168.1.10 running nginx\"}}\n\
             - {{\"type\": \"preference\", \"key\": \"editor\", \"value\": \"vim\"}}\n\
             Return ONLY the JSON array, no other text.",
            task, crate::truncate_utf8(answer, 1000)
        );

        let messages = vec![
            json!({"role": "user", "content": extraction_prompt}),
        ];

        let system = "You extract structured facts from conversations. Return only valid JSON arrays.";

        let resp = match self.cascade.call_simple(system, &messages).await {
            Ok(r) => r,
            Err(e) => {
                warn!("Fact extraction call failed (non-critical): {}", e);
                return;
            }
        };

        let text_owned = resp.text.unwrap_or_else(|| "[]".to_string());
        let text: &str = &text_owned;

        // Parse the JSON response — be lenient with formatting
        let clean = text.trim().trim_start_matches("```json").trim_start_matches("```").trim_end_matches("```").trim();
        if let Ok(facts) = serde_json::from_str::<Vec<Value>>(clean) {
            if let Some(ref mut mem) = self.memory {
                for fact in facts {
                    let ft = fact["type"].as_str().unwrap_or("other");
                    let key = fact["key"].as_str().unwrap_or("");
                    let value = fact["value"].as_str().unwrap_or("");
                    if !key.is_empty() && !value.is_empty() {
                        if let Err(e) = mem.store_fact(user, ft, key, value, 0.85).await {
                            warn!("Failed to store fact: {}", e);
                        }
                    }
                }
            }
        } else {
            // Not valid JSON — that's fine, just skip
            info!("Fact extraction returned non-JSON, skipping");
        }
    }

    /// Generate a rolling summary of recent conversations and store it.
    async fn generate_summary(&mut self, user: &str) {
        // Get recent conversations to summarize
        let context = match self.memory {
            Some(ref mut mem) => mem
                .get_context(user, 20)
                .await
                .unwrap_or_default(),
            None => return,
        };

        if context.trim().is_empty() {
            return;
        }

        let summary_prompt = format!(
            "Summarize the following conversation history into a concise paragraph (3-5 sentences). \
             Focus on: what tasks were done, what the user cares about, any ongoing projects or issues.\n\n\
             {}\n\nSummary:",
            crate::truncate_utf8(&scrubber::scrub_for_model(&context, &self.secrets), 3000)
        );

        let messages = vec![
            json!({"role": "user", "content": summary_prompt}),
        ];

        let system = "You summarize conversations concisely. Focus on actionable information.";

        match self.cascade.call_simple(system, &messages).await {
            Ok(resp) => {
                let text = resp.text.unwrap_or_default();
                if !text.is_empty() {
                    if let Some(ref mem) = self.memory {
                        if let Err(e) = mem.save_summary(user, &text, 20).await {
                            warn!("Failed to save summary: {}", e);
                        } else {
                            info!("Generated and saved conversation summary for {}", user);
                        }
                    }
                }
            }
            Err(e) => {
                warn!("Summary generation failed (non-critical): {}", e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_transcript_keeps_placeholders_literal() {
        let env: HashMap<String, String> =
            [("API_TOKEN".to_string(), "real-token-value".to_string())].into();
        let params: HashMap<String, String> =
            [("who".to_string(), "${API_TOKEN}".to_string())].into();
        let (cmd, shown) = render_skill_command(
            "curl -H ${API_TOKEN} {{who}}",
            &params,
            &env,
            |v| v.to_string(),
        );
        assert_eq!(shown, "curl -H ${API_TOKEN} ${API_TOKEN}");
        // The model's parameter is not filled in; only the skill's own text is.
        assert_eq!(cmd, "curl -H real-token-value ${API_TOKEN}");
    }

    #[test]
    fn host_list_carries_no_addresses() {
        let mut map = hosts::HostMap::new();
        map.insert(
            "prod".to_string(),
            serde_yaml::from_str("{ip: 10.9.8.7, user: deploy, key_path: /k}").unwrap(),
        );
        let text = host_list(&map);
        assert!(text.contains("${HOST_PROD_IP}"));
        assert!(!text.contains("10.9.8.7") && !text.contains("deploy"));
    }
}
