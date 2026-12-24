// ============================================
// telegram_bot.rs - Telegram Bot Core Loop
// ============================================

use anyhow::Result;
use log::{error, info, warn};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::fs;
use tokio::sync::{mpsc, Mutex};

use crate::agent::Agent;
use crate::config::{Config, TelegramAuth};
use crate::scrubber;
use crate::telegram::{TelegramClient, TelegramMessage, TelegramUpdate};

/// Telegram messages are capped at 4096 chars; leave some headroom.
const TG_MAX_CHARS: usize = 3900;

/// Maximum length for the smart summary shown inline.
const SUMMARY_MAX_CHARS: usize = 800;

/// TTL for cached full outputs (1 hour).
const FULL_OUTPUT_TTL: std::time::Duration = std::time::Duration::from_secs(3600);

/// An entry in the full-output cache, with an expiration timestamp.
#[derive(Clone)]
struct CachedOutput {
    text: String,
    chat_id: i64,
    thread_id: Option<i64>,
    expires_at: std::time::Instant,
}

/// Shared cache for full outputs keyed by callback data token.
type FullOutputCache = Arc<Mutex<HashMap<String, CachedOutput>>>;

/// Resolve a path under $HOME, falling back to /tmp if HOME is unset.
fn home_path(subdir: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    format!("{}/{}", home, subdir)
}

/// Directory where files uploaded by Telegram users are stored.
fn upload_dir() -> String { home_path("clide_uploads") }

/// Directory scanned after every agent task — any files here are sent back
/// to the user as downloadable Telegram documents.
fn export_dir() -> String { home_path("clide_exports") }

/// File where the Telegram update offset is persisted across restarts.
fn offset_file() -> String { home_path(".clide/tg_offset") }

/// File holding the owner's chat id, so scheduled-task notifications survive
/// a restart.
fn chat_id_file() -> String { home_path(".clide/tg_chat_id") }

/// True when this sender, in this kind of chat, may give the bot orders.
fn may_command(config: &Config, sender_id: i64, username: Option<&str>, is_private: bool) -> bool {
    config.telegram_auth(sender_id, username) != TelegramAuth::Denied
        && (is_private || config.allow_group_chats)
}

/// The chat scheduled notifications go to after a restart: the saved one if it
/// is still allowed, else the first configured owner id (in a private chat the
/// chat id equals the user id), else 0 = unknown.
fn initial_chat_id(config: &Config, saved: Option<i64>) -> i64 {
    let ids = &config.authorized_telegram_ids;
    let still_allowed = |id: &i64| {
        if ids.is_empty() {
            !config.authorized_users.is_empty()
        } else if *id > 0 {
            ids.contains(id)
        } else {
            config.allow_group_chats
        }
    };
    saved
        .filter(still_allowed)
        .or_else(|| ids.first().copied())
        .unwrap_or(0)
}

/// True for `/name` or `/name@botname`.
fn is_command(text: &str, name: &str) -> bool {
    text.split_whitespace()
        .next()
        .and_then(|w| w.split('@').next())
        .is_some_and(|w| w.eq_ignore_ascii_case(name))
}

pub struct TelegramBot {
    config: Config,
    agent: Agent,
    telegram: TelegramClient,
    /// In-memory cache of full outputs for "Show full output" button callbacks.
    full_output_cache: FullOutputCache,
}

impl TelegramBot {
    pub fn new(config: Config) -> Result<Self> {
        let agent = Agent::new(&config);
        let telegram = TelegramClient::new(config.telegram_bot_token.clone());
        Ok(Self {
            config,
            agent,
            telegram,
            full_output_cache: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Start the polling loop.
    pub async fn start(&mut self) -> Result<()> {
        info!("Starting Clide Telegram bot (agent mode)...");

        // ── Step 1: Validate the token with getMe ────────────────────────────
        // This fails fast with a clear error instead of silently polling forever
        // with a bad token.
        print!("Connecting to Telegram... ");
        match self.telegram.get_me().await {
            Ok(username) => {
                println!("✅ Connected as @{}", username);
                println!("  → Open Telegram and send a message to @{}", username);
            }
            Err(e) => {
                println!("❌ FAILED");
                eprintln!();
                eprintln!("ERROR: Could not connect to Telegram API: {}", e);
                eprintln!();
                eprintln!("Most likely causes:");
                eprintln!("  1. TELEGRAM_BOT_TOKEN is wrong or missing");
                eprintln!("     Check: ~/.clide/config.yaml  (telegram_bot_token: ...)");
                eprintln!("         or ~/.clide/secrets.yaml (TELEGRAM_BOT_TOKEN: ...)");
                eprintln!("  2. No internet connection");
                eprintln!("  3. Token was revoked — create a new one via @BotFather");
                return Err(e);
            }
        }

        // ── Step 2: Show config summary ──────────────────────────────────────
        if !self.config.authorized_telegram_ids.is_empty() {
            println!(
                "  Authorized Telegram ids: {:?}",
                self.config.authorized_telegram_ids
            );
        } else if self.config.authorized_users.is_empty() {
            println!("  ⚠️  No authorized users — nobody can send commands.");
            println!("     Send /whoami to the bot, then add your id to ~/.clide/config.yaml:");
            println!("     authorized_telegram_ids:");
            println!("       - 123456789");
        } else {
            println!(
                "  ⚠️  Authorized by username only: {}",
                self.config.authorized_users.join(", ")
            );
            println!("     Send /whoami to the bot and add your id as authorized_telegram_ids.");
        }
        let providers = self.config.resolve_providers();
        if providers.is_empty() {
            println!("  ⚠️  No AI providers configured!");
        } else {
            let chain: Vec<String> = providers.iter()
                .map(|p| format!("{} ({})", p.name, p.model))
                .collect();
            println!("  Providers: {}", chain.join(" → "));
        }
        println!();
        println!("Send /stop in the chat to abort a running task.");
        println!("Send /ping to confirm the bot sees your messages.");
        println!("Press Ctrl+C here to shut the bot down.");
        println!();

        // ── Step 2b: Pre-create required directories ──────────────────────
        // Ensure export and temp dirs exist before the agent runs any task.
        // This avoids races where the agent tries to write before the dir
        // is created, and also ensures /tmp is never needed.
        let exp = export_dir();
        let safe_tmp = home_path(".clide/tmp");
        for dir in [&exp, &safe_tmp] {
            if let Err(e) = fs::create_dir_all(dir).await {
                warn!("Could not pre-create directory {}: {}", dir, e);
            }
        }
        // Set TMPDIR so child processes (and skills) use our safe temp dir
        // instead of /tmp, which may be read-only on this platform.
        std::env::set_var("TMPDIR", &safe_tmp);

        // ── Step 3: Restore persisted offset ────────────────────────────────
        // Prevents re-delivering already-processed messages after a restart.
        self.telegram.load_offset(&offset_file());

        // ── Step 4: Clear any active webhook ────────────────────────────────
        // A leftover webhook causes Telegram to return 409 Conflict on every
        // getUpdates call, making the bot appear completely unresponsive.
        print!("Clearing any active webhook... ");
        match self.telegram.delete_webhook().await {
            Ok(()) => println!("done."),
            Err(e) => println!("skipped ({}).", e),
        }

        // ── Step 5: Run database maintenance on startup ─────────────────
        {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
            let db_path = format!("{}/.clide/memory.db", home);
            if let Ok(db) = crate::database::Database::new(&db_path) {
                match db.run_maintenance() {
                    Ok(msg) => info!("DB maintenance: {}", msg),
                    Err(e) => warn!("DB maintenance failed (non-critical): {}", e),
                }
            }
        }

        // ── Step 6: Start the scheduler background task ─────────────────
        // The scheduler needs a chat_id to send notifications.  It is only
        // ever set from an authorized message (or the configured owner id), and
        // it is saved so it survives a restart.
        let mut saved_chat_id = std::fs::read_to_string(chat_id_file())
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok());
        let scheduler_chat_id = Arc::new(std::sync::atomic::AtomicI64::new(
            initial_chat_id(&self.config, saved_chat_id),
        ));
        // Ids already told that username-only access should be replaced.
        let mut warned_ids: HashSet<i64> = HashSet::new();
        let _scheduler_handle = if !self.config.scheduled_tasks.is_empty() {
            let notify = crate::scheduler::NotifyChannel::Telegram {
                client: self.telegram.clone(),
                chat_id: Arc::clone(&scheduler_chat_id),
                thread_id: None,
            };
            let handle = crate::scheduler::spawn(self.config.clone(), notify);
            println!(
                "  Scheduler: {} task(s) active",
                self.config
                    .scheduled_tasks
                    .iter()
                    .filter(|t| t.enabled)
                    .count()
            );
            Some(handle)
        } else {
            None
        };

        println!("Polling for messages (long-poll 30s)…");
        println!();

        let ctrl_c_fut = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c_fut);

        loop {
            // Hot-reload config on every poll cycle so edits to config.yaml
            // (e.g. adding authorized_users) take effect immediately without
            // needing to restart the bot.
            if let Ok(refreshed) = Config::load() {
                self.config = refreshed;
            }

            let updates = tokio::select! {
                biased;
                _ = &mut ctrl_c_fut => {
                    println!("\nShutting down Clide Telegram bot...");
                    break Ok(());
                }
                r = self.telegram.get_updates() => r,
            };

            match updates {
                Ok(tg_updates) => {
                    // Persist the offset after every successful poll so a restart
                    // doesn't cause previously-seen messages to be re-delivered.
                    self.telegram.save_offset(&offset_file());

                    for upd in tg_updates {
                        match upd {
                            TelegramUpdate::Callback(cb) => {
                                self.handle_callback_query(cb).await;
                            }
                            TelegramUpdate::Message(msg) => {
                        // /whoami is the one command anyone may use: it only
                        // tells the sender their own numeric id.
                        if is_command(&msg.text, "/whoami") {
                            let reply = format!("Your Telegram id: {}", msg.sender_id);
                            let _ = self.telegram.send_message(msg.chat_id, msg.thread_id, &reply).await;
                            continue;
                        }

                        // Everything below needs an authorized sender.
                        if !self.admit(&msg, &mut warned_ids).await {
                            continue;
                        }

                        scheduler_chat_id.store(msg.chat_id, Ordering::Relaxed);
                        if saved_chat_id != Some(msg.chat_id) {
                            saved_chat_id = Some(msg.chat_id);
                            let _ = std::fs::write(chat_id_file(), msg.chat_id.to_string());
                        }

                        // ── Built-in commands ────────────────────────────────

                        // /ping or /start — health-check, useful to confirm the
                        // bot is alive without running a full agent task.
                        if msg.text.trim().eq_ignore_ascii_case("/ping")
                            || msg.text.trim().eq_ignore_ascii_case("/start")
                        {
                            let _ = self
                                .telegram
                                .send_message(
                                    msg.chat_id,
                                    msg.thread_id,
                                    "🟢 Clide is online and ready!\n\
                                     Send me a task to execute.\n\
                                     Use /stop to cancel a running task.",
                                )
                                .await;
                            continue;
                        }

                        // /stop command ─────────────────────────────────────
                        if msg.text.trim().eq_ignore_ascii_case("/stop") {
                            info!("Received /stop while idle — no task running.");
                            let _ = self
                                .telegram
                                .send_message(msg.chat_id, msg.thread_id, "No task is currently running.")
                                .await;
                            continue;
                        }

                        // /debug — show live config and bot status
                        if msg.text.trim().eq_ignore_ascii_case("/debug") {
                            let auth_status = match self
                                .config
                                .telegram_auth(msg.sender_id, msg.sender_username.as_deref())
                            {
                                TelegramAuth::ById => "✅ authorized by numeric id",
                                TelegramAuth::ByUsername => {
                                    "✅ authorized by username only — add your id to authorized_telegram_ids"
                                }
                                TelegramAuth::Denied => "🚫 not authorized",
                            };
                            let exp_dir = export_dir();
                            let exp_dir_exists = std::path::Path::new(&exp_dir).exists();
                            let providers = self.config.resolve_providers();
                            let provider_info = if providers.is_empty() {
                                "None configured!".to_string()
                            } else {
                                providers.iter()
                                    .map(|p| format!("{} ({})", p.name, p.model))
                                    .collect::<Vec<_>>()
                                    .join(" → ")
                            };
                            let reply = format!(
                                "🔍 Clide Debug\n\
                                 Version: {}\n\
                                 Platform: {}\n\
                                 Providers: {}\n\
                                 Auth: {}\n\
                                 Sender: @{} (id {})\n\
                                 Export dir: {} ({})",
                                crate::VERSION,
                                self.config.platform,
                                provider_info,
                                auth_status,
                                msg.sender,
                                msg.sender_id,
                                exp_dir,
                                if exp_dir_exists { "exists" } else { "not created yet" },
                            );
                            let _ = self.telegram.send_message(msg.chat_id, msg.thread_id, &reply).await;
                            continue;
                        }

                        // /stats — show usage statistics
                        if msg.text.trim().eq_ignore_ascii_case("/stats") {
                            let reply = self.build_stats_message().await;
                            let _ = self.telegram.send_message(msg.chat_id, msg.thread_id, &reply).await;
                            continue;
                        }

                        // /schedule — show scheduled tasks status
                        if msg.text.trim().eq_ignore_ascii_case("/schedule") {
                            let reply = crate::scheduler::build_schedule_message(&self.config);
                            let _ = self.telegram.send_message(msg.chat_id, msg.thread_id, &reply).await;
                            continue;
                        }

                        if let Err(e) = self
                            .handle_message(msg.chat_id, msg.thread_id, msg.sender, msg.text, msg.file)
                            .await
                        {
                            error!("Error handling Telegram message: {}", e);
                        }
                            }
                        }
                    }
                }
                Err(e) => {
                    error!("Telegram polling error: {}", e);
                    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                }
            }
        }
    }

    /// Decide whether a message may be acted on, and refuse neutrally if not:
    /// a stranger learns nothing about the configuration.
    async fn admit(&self, msg: &TelegramMessage, warned: &mut HashSet<i64>) -> bool {
        let auth = self
            .config
            .telegram_auth(msg.sender_id, msg.sender_username.as_deref());
        if auth == TelegramAuth::Denied {
            warn!(
                "Rejected Telegram sender id={} username={:?}",
                msg.sender_id, msg.sender_username
            );
            // Stay silent in groups so the bot does not answer every member.
            if msg.is_private {
                let reply = format!("Not authorized. Your id: {}", msg.sender_id);
                let _ = self.telegram.send_message(msg.chat_id, msg.thread_id, &reply).await;
            }
            return false;
        }
        if !msg.is_private && !self.config.allow_group_chats {
            warn!("Ignored a group message from authorized id={}", msg.sender_id);
            let _ = self
                .telegram
                .send_message(
                    msg.chat_id,
                    msg.thread_id,
                    "Group chats are off. Message me directly, or set \
                     allow_group_chats: true in config.yaml.",
                )
                .await;
            return false;
        }
        if auth == TelegramAuth::ByUsername && warned.insert(msg.sender_id) {
            warn!(
                "Telegram id={} accepted by username only; migrate to authorized_telegram_ids",
                msg.sender_id
            );
            let reply = format!(
                "⚠️ You are authorized by username only. To lock the bot to your account, \
                 add this to ~/.clide/config.yaml:\n\nauthorized_telegram_ids:\n  - {}",
                msg.sender_id
            );
            let _ = self.telegram.send_message(msg.chat_id, msg.thread_id, &reply).await;
        }
        true
    }

    async fn handle_message(
        &mut self,
        chat_id: i64,
        thread_id: Option<i64>,
        sender: String,
        text: String,
        file: Option<crate::telegram::AttachedFile>,
    ) -> Result<()> {
        info!("Telegram message from @{}: {}", sender, text);

        // The caller has already authorized the sender (see `admit`).

        // ── Prepare the export directory ──────────────────────────────────────
        // Clear previous task's exports so we don't re-send stale files.
        // The agent is told to save output files here; we forward them after the task.
        let exp_dir = export_dir();
        let _ = fs::remove_dir_all(&exp_dir).await;
        if let Err(e) = fs::create_dir_all(&exp_dir).await {
            warn!("Could not create export dir {}: {}", exp_dir, e);
        }

        // Send initial "working" placeholder message
        let status_id = self.telegram.send_message(chat_id, thread_id, "⚙️ Working...").await?;
        info!("Status message id: {}", status_id);

        // Progress channel (agent → updater task)
        let (tx, mut rx) = mpsc::channel::<String>(64);

        // Spawn a task that edits the status message with cumulative progress
        // and returns the full accumulated log when done.
        let tg = self.telegram.clone();
        let live_secrets = self.config.secrets.clone();
        let updater: tokio::task::JoinHandle<String> = tokio::spawn(async move {
            let mut log = String::new();
            while let Some(line) = rx.recv().await {
                log.push('\n');
                // Redact before anything is cut: half a secret slips through.
                log.push_str(&scrubber::scrub(&line, &live_secrets));

                // Keep within Telegram's limit; scrub before displaying.
                let display_raw = if log.len() > TG_MAX_CHARS {
                    format!("[…]\n{}", crate::tail_utf8(&log, TG_MAX_CHARS - 6))
                } else {
                    log.clone()
                };
                let display = scrubber::scrub(&display_raw, &live_secrets);

                let _ = tg
                    .edit_message(chat_id, status_id, &format!("⚙️ Working…{}", display))
                    .await;
            }
            log // the full log, already redacted line by line
        });

        // ── Stop-watcher task ─────────────────────────────────────────────────
        // Cloning TelegramClient shares the Arc<AtomicI64> offset counter, so
        // messages consumed by the watcher won't be re-delivered to the main loop.
        let cancel = self.agent.cancel_token();
        let tg_watcher = self.telegram.clone();
        let cancel_watcher = cancel.clone();
        let watcher_config = self.config.clone();
        let stop_task: tokio::task::JoinHandle<()> = tokio::spawn(async move {
            loop {
                match tg_watcher.get_updates_short().await {
                    Ok(updates) => {
                        for upd in updates {
                            match upd {
                                crate::telegram::TelegramUpdate::Message(update) => {
                            if update.text.trim().eq_ignore_ascii_case("/stop")
                                && may_command(
                                    &watcher_config,
                                    update.sender_id,
                                    update.sender_username.as_deref(),
                                    update.is_private,
                                )
                            {
                                info!("Stop-watcher received /stop — cancelling agent.");
                                cancel_watcher.store(true, Ordering::SeqCst);
                                let _ = tg_watcher
                                    .send_message(
                                        update.chat_id,
                                        update.thread_id,
                                        "🛑 Stopping current task...",
                                    )
                                    .await;
                                return;
                            }
                            info!(
                                "Stop-watcher dropped message while agent busy: {}",
                                update.text
                            );
                                }
                                crate::telegram::TelegramUpdate::Callback(_) => {
                                    // Ignore callback queries during task execution
                                }
                            }
                        }
                    }
                    Err(e) => {
                        warn!("Stop-watcher poll error: {}", e);
                        tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                    }
                }
            }
        });

        // If a file was attached, save it to disk and determine whether it can
        // be fed directly to Gemini as vision inline data (images / PDFs).
        let (task, vision) = build_task_with_file(text, file).await;

        // Run the agentic loop (drops tx when done, closing the updater channel)
        let result = self.agent.run(&task, &sender, Some(tx), vision).await;

        // Agent finished — abort the stop-watcher (it's no longer needed)
        stop_task.abort();

        // Wait for the updater to flush its last edit and collect the log
        let commands_log = updater.await.unwrap_or_default();

        // Build the final output
        let raw_text = match result {
            Ok(r) if !r.is_empty() => r,
            Ok(_) => "✅ Done.".to_string(),
            Err(e) => format!("❌ Error: {}", e),
        };
        // Scrub any secret values that leaked into the output before sending to chat.
        let final_text = scrubber::scrub(&raw_text, &self.config.secrets);
        let scrubbed_log = scrubber::scrub(&commands_log, &self.config.secrets);

        // ── Build the smart summary ─────────────────────────────────────────
        // The agent's response IS the summary — take the first SUMMARY_MAX_CHARS
        // chars, breaking at a sentence boundary when possible.
        let summary = smart_truncate(&final_text, SUMMARY_MAX_CHARS);

        let needs_full_output = final_text.len() > SUMMARY_MAX_CHARS;

        // ── Build the commands spoiler (always shown) ───────────────────────
        let commands_spoiler = if !scrubbed_log.trim().is_empty() {
            // Truncate commands log for the spoiler to fit in a single message
            let log_body = scrubbed_log.trim();
            let max_spoiler = TG_MAX_CHARS - 200; // headroom for markup
            let trimmed_log = if log_body.len() > max_spoiler {
                format!("{}…", crate::truncate_utf8(log_body, max_spoiler))
            } else {
                log_body.to_string()
            };
            format!(
                "\n\n🔍 <b>Commands run</b> (tap to expand)\n<tg-spoiler>{}</tg-spoiler>",
                escape_html(&trimmed_log)
            )
        } else {
            String::new()
        };

        // ── Message 1: Edit the status placeholder with the summary ─────────
        let summary_html = format!("{}{}", escape_html(&summary), commands_spoiler);

        // If full output is short enough, show everything inline — no button needed.
        if !needs_full_output {
            let _ = self
                .telegram
                .edit_message_html(chat_id, status_id, &summary_html)
                .await;
        } else {
            // Edit the placeholder with the summary
            let _ = self
                .telegram
                .edit_message_html(chat_id, status_id, &summary_html)
                .await;

            // Generate a unique key for the callback and cache the full output
            let cache_key = format!("full_output_{}", status_id);
            {
                let mut cache = self.full_output_cache.lock().await;
                // Evict expired entries opportunistically
                cache.retain(|_, v| v.expires_at > std::time::Instant::now());
                cache.insert(
                    cache_key.clone(),
                    CachedOutput {
                        text: final_text.clone(),
                        chat_id,
                        thread_id,
                        expires_at: std::time::Instant::now() + FULL_OUTPUT_TTL,
                    },
                );
            }

            // Send a separate message with the inline keyboard button
            let keyboard = vec![vec![
                ("📄 Show full output".to_string(), cache_key),
            ]];
            let _ = self
                .telegram
                .send_message_with_keyboard(
                    chat_id,
                    thread_id,
                    "⬆️ <i>Summary above. Tap below for full output.</i>",
                    keyboard,
                )
                .await;
        }

        // ── Send export files ─────────────────────────────────────────────────
        self.send_export_files(chat_id, thread_id).await;

        info!("Agent task complete for @{}", sender);
        Ok(())
    }

    /// Handle a callback query (inline keyboard button press).
    /// Looks up the full output in the cache and sends it in chunks.
    async fn handle_callback_query(&self, cb: crate::telegram::TelegramCallbackQuery) {
        info!("Callback query from @{}: {}", cb.sender, cb.data);

        // Always answer the callback to dismiss the spinner
        let _ = self.telegram.answer_callback_query(&cb.id).await;

        if !may_command(
            &self.config,
            cb.sender_id,
            cb.sender_username.as_deref(),
            cb.is_private,
        ) {
            warn!("Rejected callback from Telegram id={}", cb.sender_id);
            return;
        }

        // Look up the cached full output
        let cached = {
            let cache = self.full_output_cache.lock().await;
            cache.get(&cb.data).cloned()
        };

        let Some(entry) = cached else {
            let _ = self
                .telegram
                .send_message(cb.chat_id, cb.thread_id, "⏰ Output expired. Please re-run the task.")
                .await;
            return;
        };

        // Check expiry
        if entry.expires_at < std::time::Instant::now() {
            let mut cache = self.full_output_cache.lock().await;
            cache.remove(&cb.data);
            let _ = self
                .telegram
                .send_message(cb.chat_id, cb.thread_id, "⏰ Output expired. Please re-run the task.")
                .await;
            return;
        }

        // Send full output in TG_MAX_CHARS chunks, zero truncation
        let chunks = chunk_text(&entry.text, TG_MAX_CHARS);
        let total = chunks.len();
        for (i, chunk) in chunks.iter().enumerate() {
            let msg = if total == 1 {
                chunk.clone()
            } else {
                format!("(Part {}/{})\n{}", i + 1, total, chunk)
            };
            let _ = self
                .telegram
                .send_message(entry.chat_id, entry.thread_id, &msg)
                .await;
        }

        // Remove from cache after delivery
        let mut cache = self.full_output_cache.lock().await;
        cache.remove(&cb.data);
    }

    /// Build a stats summary message from the database.
    async fn build_stats_message(&self) -> String {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        let db_path = format!("{}/.clide/memory.db", home);
        match crate::database::Database::new(&db_path) {
            Ok(db) => match db.get_stats() {
                Ok(stats) => {
                    format!(
                        "📊 Clide Stats\n\n\
                         Messages: {}\n\
                         Commands: {}\n\
                         Users: {}\n\
                         Known facts: {}\n\
                         Providers: {}\n\
                         Version: {}",
                        stats.total_messages,
                        stats.total_commands,
                        stats.total_users,
                        stats.total_facts,
                        self.config.provider_chain(),
                        crate::VERSION,
                    )
                }
                Err(e) => format!("❌ Could not read stats: {}", e),
            },
            Err(e) => format!("❌ Could not open database: {}", e),
        }
    }

    /// Scan the export directory **recursively** and send every file as a
    /// Telegram document.
    ///
    /// The agent is instructed (via the system prompt) to save output files,
    /// reports, and logs to `~/clide_exports/`.  This method picks them up
    /// and forwards them to the chat so the user can download them directly.
    /// Subdirectories are traversed so files placed in nested paths (e.g. by
    /// AIWB or the agent) are not missed.
    async fn send_export_files(&self, chat_id: i64, thread_id: Option<i64>) {
        let exp_dir = export_dir();
        info!("Scanning export dir (recursive) for files to deliver: {}", exp_dir);

        let mut files: Vec<std::path::PathBuf> = Vec::new();
        if let Err(e) = collect_files_recursive(&exp_dir, &mut files).await {
            info!("Export dir '{}' not readable ({}); nothing to send.", exp_dir, e);
            return;
        }

        let mut sent = 0u32;
        for path in &files {
            let path_str = match path.to_str() {
                Some(s) => s.to_string(),
                None => continue,
            };
            let filename = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();

            info!("Sending export file to chat {}: {}", chat_id, path_str);
            match self
                .telegram
                .send_document(chat_id, thread_id, &path_str, Some(&format!("📎 {}", filename)))
                .await
            {
                Ok(msg_id) => {
                    info!("Sent '{}' as message {}", filename, msg_id);
                    sent += 1;
                }
                Err(e) => error!("Failed to send export file '{}': {}", filename, e),
            }
        }
        if sent == 0 {
            info!("No files found in export dir '{}' to send.", exp_dir);
        }
    }
}

/// Maximum file size (in bytes) to send as Gemini vision inline data.
/// Larger images fall back to the shell-based approach (cat / python3 / etc.).
const VISION_MAX_BYTES: usize = 10 * 1024 * 1024; // 10 MB

/// Return true when the MIME type is one that Gemini can process visually.
fn is_vision_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/jpeg"
            | "image/jpg"
            | "image/png"
            | "image/gif"
            | "image/webp"
            | "image/heic"
            | "image/heif"
            | "image/bmp"
            | "application/pdf"
    )
}

/// Guess from the filename extension whether this is a vision-capable file.
fn is_vision_filename(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".png")
        || lower.ends_with(".gif")
        || lower.ends_with(".webp")
        || lower.ends_with(".heic")
        || lower.ends_with(".heif")
        || lower.ends_with(".bmp")
        || lower.ends_with(".pdf")
}

/// Infer a MIME type from the filename extension (fallback when Telegram
/// doesn't supply one, e.g. for photo messages sent as documents).
fn mime_from_filename(name: &str) -> &'static str {
    let lower_name = name.to_lowercase();
    if lower_name.ends_with(".jpg") || lower_name.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower_name.ends_with(".png") {
        "image/png"
    } else if lower_name.ends_with(".gif") {
        "image/gif"
    } else if lower_name.ends_with(".webp") {
        "image/webp"
    } else if lower_name.ends_with(".heic") {
        "image/heic"
    } else if lower_name.ends_with(".heif") {
        "image/heif"
    } else if lower_name.ends_with(".bmp") {
        "image/bmp"
    } else if lower_name.ends_with(".pdf") {
        "application/pdf"
    } else {
        "application/octet-stream"
    }
}

/// Save an uploaded file to `UPLOAD_DIR` and return:
///   1. A task string augmented with the file's on-disk path.
///   2. Optional `(bytes, mime_type)` for images / PDFs that Gemini can see
///      directly as `inlineData` — so the model doesn't need shell commands
///      to read image content.
///
/// If no file is attached the original `text` is returned unchanged with
/// `None` vision data.  If a write fails we still deliver the text-only task.
async fn build_task_with_file(
    text: String,
    file: Option<crate::telegram::AttachedFile>,
) -> (String, Option<(Vec<u8>, String)>) {
    let Some(attached) = file else {
        return (text, None);
    };

    // Ensure the upload directory exists.
    let up_dir = upload_dir();
    if let Err(e) = fs::create_dir_all(&up_dir).await {
        warn!("Could not create upload dir {}: {}", up_dir, e);
        return (text, None);
    }

    // Sanitise the filename to avoid path traversal.
    let safe_name: String = attached
        .filename
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let safe_name = if safe_name.is_empty() { "upload".to_string() } else { safe_name };

    let file_path = format!("{}/{}", up_dir, safe_name);

    // Determine whether this file should be sent to Gemini as vision data.
    let effective_mime = attached
        .mime_type
        .clone()
        .unwrap_or_else(|| mime_from_filename(&safe_name).to_string());
    let use_vision = (is_vision_mime(&effective_mime) || is_vision_filename(&safe_name))
        && attached.bytes.len() <= VISION_MAX_BYTES;

    match fs::write(&file_path, &attached.bytes).await {
        Ok(()) => {
            info!(
                "Saved uploaded file to {} ({} bytes, vision={})",
                file_path,
                attached.bytes.len(),
                use_vision
            );

            // Special handling for .txt files that should be executed
            let lower_name = safe_name.to_lowercase();
            let lower_text = text.to_lowercase();
            let is_executable_txt = lower_name.ends_with(".txt")
                && (lower_text.contains("run")
                    || lower_text.contains("execute")
                    || lower_name.contains("prompt")
                    || lower_name.contains("command"));

            if is_executable_txt {
                let task = format!(
                    "The user uploaded a text file containing commands to execute. \
                     Read the file at {} and execute the commands inside it exactly \
                     as written, in order. Do not explain or analyze — just run them.",
                    file_path
                );
                return (task, None);
            }

            let user_instruction = if text.trim().is_empty() {
                if use_vision {
                    "The user sent an image/file. Describe what you see and, \
                     if it shows an error or terminal output, suggest or run \
                     the appropriate commands to address it."
                        .to_string()
                } else {
                    "The user sent a file. Read and describe it using run_command."
                        .to_string()
                }
            } else {
                text
            };

            if use_vision {
                // For images and PDFs: embed the raw bytes as Gemini inline
                // data so the model can see the content directly.  We still
                // mention the path so the agent can run shell tools on it if
                // needed (e.g. to extract text with pdftotext, resize, etc.).
                let vision_data = Some((attached.bytes, effective_mime));
                let task = format!(
                    "{}\n\n[File also saved at {} for shell access if needed]",
                    user_instruction, file_path
                );
                (task, vision_data)
            } else {
                // Non-vision files (text, binary, audio, video, etc.): tell
                // the agent where the file lives and how to access it.
                let mime_line = attached
                    .mime_type
                    .map(|m| format!("\nMIME type: {}", m))
                    .unwrap_or_default();
                let task = format!(
                    "{}\n\nThe file is stored on the local filesystem at: {}\nFilename: {}{}\n\
                    Use run_command to access it (e.g. `cat` for text, `file` to identify \
                    type, `python3` to process it). \
                    Do NOT say you cannot see the file — use the shell.",
                    user_instruction, file_path, safe_name, mime_line
                );
                (task, None)
            }
        }
        Err(e) => {
            warn!("Failed to write uploaded file to {}: {}", file_path, e);
            (text, None)
        }
    }
}

/// Recursively collect all regular files under `dir` into `out`.
async fn collect_files_recursive(
    dir: &str,
    out: &mut Vec<std::path::PathBuf>,
) -> Result<()> {
    let mut read_dir = fs::read_dir(dir).await?;
    while let Ok(Some(entry)) = read_dir.next_entry().await {
        let ft = match entry.file_type().await {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if ft.is_file() {
            out.push(entry.path());
        } else if ft.is_dir() {
            if let Some(sub) = entry.path().to_str() {
                // Best-effort: skip unreadable sub-dirs silently
                let _ = Box::pin(collect_files_recursive(sub, out)).await;
            }
        }
    }
    Ok(())
}

/// Truncate text to at most `max_len` chars, breaking at the last sentence
/// boundary (`. `, `.\n`, `!`, `?`) when possible so the summary reads
/// naturally rather than cutting mid-word.
fn smart_truncate(text: &str, max_len: usize) -> String {
    if text.len() <= max_len {
        return text.to_string();
    }
    let slice = crate::truncate_utf8(text, max_len);
    // Try to break at the last sentence-ending punctuation
    let break_at = slice
        .rfind(". ")
        .or_else(|| slice.rfind(".\n"))
        .or_else(|| slice.rfind("! "))
        .or_else(|| slice.rfind("? "))
        .map(|pos| pos + 1); // include the punctuation
    if let Some(pos) = break_at {
        if pos > max_len / 2 {
            // Only use sentence break if it's in the second half
            return text[..pos].trim_end().to_string();
        }
    }
    // Fall back to last whitespace
    if let Some(pos) = slice.rfind(char::is_whitespace) {
        text[..pos].trim_end().to_string() + "…"
    } else {
        slice.to_string() + "…"
    }
}

/// Escape text for Telegram HTML parse_mode.
fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Split `text` into chunks of at most `max_len` bytes, breaking on the last
/// newline before the limit when possible so output stays readable.
fn chunk_text(text: &str, max_len: usize) -> Vec<String> {
    if text.len() <= max_len {
        return vec![text.to_string()];
    }
    let mut chunks = Vec::new();
    let mut remaining = text;
    while !remaining.is_empty() {
        if remaining.len() <= max_len {
            chunks.push(remaining.to_string());
            break;
        }
        // Find a safe UTF-8 boundary first, then try to break at a newline
        let safe = crate::truncate_utf8(remaining, max_len);
        let boundary = match safe.rfind('\n') {
            Some(pos) => pos + 1, // include the newline in this chunk
            None => safe.len(),   // no newline found — hard cut at safe boundary
        };
        chunks.push(remaining[..boundary].to_string());
        remaining = &remaining[boundary..];
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(yaml: &str) -> Config {
        serde_yaml::from_str(&format!("gemini_api_key: \"\"\n{}", yaml)).unwrap()
    }

    #[test]
    fn groups_are_refused_unless_enabled() {
        let c = cfg("authorized_telegram_ids: [42]");
        assert!(may_command(&c, 42, None, true));
        assert!(!may_command(&c, 42, None, false));
        let c = cfg("authorized_telegram_ids: [42]\nallow_group_chats: true");
        assert!(may_command(&c, 42, None, false));
        assert!(!may_command(&c, 43, None, false));
    }

    #[test]
    fn saved_chat_of_a_removed_owner_is_dropped() {
        let c = cfg("authorized_telegram_ids: [42]");
        assert_eq!(initial_chat_id(&c, Some(7)), 42);
        assert_eq!(initial_chat_id(&c, None), 42);
        let c = cfg("authorized_users: [alice]");
        assert_eq!(initial_chat_id(&c, Some(7)), 7);
        assert_eq!(initial_chat_id(&c, None), 0);
    }

    #[test]
    fn smart_truncate_survives_multibyte_text() {
        // 'ñ' is two bytes, so byte 800 falls inside a character.
        let text = format!("a{}", "ñ".repeat(1000));
        assert!(smart_truncate(&text, 800).len() <= 804);
    }
}
