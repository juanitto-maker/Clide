// ============================================
// config.rs - Configuration (YAML, ~/.clide/config.yaml)
// ============================================

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledTask {
    pub name: String,
    pub schedule: String, // cron expression
    #[serde(default = "default_true")]
    pub enabled: bool,
    // One of these three must be set:
    pub task: Option<String>,    // natural language for agent
    pub skill: Option<String>,   // skill name
    pub command: Option<String>, // raw shell command
    #[serde(default)]
    pub params: HashMap<String, String>, // skill params
}

use crate::hosts;
use crate::pass_store;
use crate::provider::{ApiType, ProviderConfig, ProviderConfigYaml};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Config {
    pub gemini_api_key: String,
    #[serde(default = "default_model")]
    pub gemini_model: String,

    /// Fallback model for complex tasks when primary model fails twice.
    /// Defaults to "gemini-2.5-pro" if not set.
    #[serde(default = "default_fallback_model")]
    pub fallback_model: String,

    /// Which messaging platform(s) to use: "matrix", "telegram", or "both"
    #[serde(default = "default_platform")]
    pub platform: String,

    // Matrix/Element settings (required when platform is "matrix" or "both")
    #[serde(default)]
    pub matrix_homeserver: String,
    #[serde(default)]
    pub matrix_user: String,
    #[serde(default)]
    pub matrix_access_token: String,
    #[serde(default)]
    pub matrix_room_id: String,

    // Telegram settings (required when platform is "telegram" or "both")
    #[serde(default)]
    pub telegram_bot_token: String,

    // Additional AI provider keys — loaded from secrets.yaml or env vars.
    // These are available as ${ANTHROPIC_API_KEY} etc. in skill commands.
    #[serde(default)]
    pub anthropic_api_key: String,
    #[serde(default)]
    pub openai_api_key: String,
    #[serde(default)]
    pub groq_api_key: String,
    #[serde(default)]
    pub xai_api_key: String,

    #[serde(default)]
    pub require_confirmation: bool,
    #[serde(default = "default_timeout")]
    pub confirmation_timeout: u64,

    // Matrix user IDs allowed to send commands to the bot
    #[serde(default)]
    pub authorized_users: Vec<String>,

    /// Numeric Telegram user ids allowed to command the bot (send /whoami to
    /// the bot to get yours).  When this list is set it is the only Telegram
    /// check; usernames in `authorized_users` are then ignored for Telegram.
    #[serde(default, deserialize_with = "deserialize_ids")]
    pub authorized_telegram_ids: Vec<i64>,

    /// Accept Telegram commands from group chats too (default: private only).
    #[serde(default)]
    pub allow_group_chats: bool,

    // Commands blocked from execution in executor.rs (simple substring match)
    #[serde(default = "default_blocked_commands")]
    pub blocked_commands: Vec<String>,

    /// Regex patterns for blocked commands (more powerful than simple substring).
    /// These are compiled at startup and checked on every command execution.
    #[serde(default = "default_blocked_patterns")]
    pub blocked_patterns: Vec<String>,

    /// Number of recent messages to include as hot-tier context (default 10).
    #[serde(default = "default_memory_messages")]
    pub memory_messages: usize,

    /// Enable self-reflection step after task completion (default true).
    #[serde(default = "default_true")]
    pub enable_reflection: bool,

    /// Enable automatic fact extraction from conversations (default true).
    #[serde(default = "default_true")]
    pub enable_fact_extraction: bool,

    /// The name config.example.yaml uses for `enable_reflection`.
    #[serde(default)]
    pub self_reflection: Option<bool>,

    /// The name config.example.yaml uses for `enable_fact_extraction`.
    #[serde(default)]
    pub extract_facts: Option<bool>,

    /// Maximum tool-call steps per agent task (default 40)
    #[serde(default = "default_agent_steps")]
    pub max_agent_steps: usize,

    /// Per-command timeout in seconds for run_command calls (default 120).
    /// Skills override this with their own `timeout` field.
    #[serde(default = "default_command_timeout")]
    pub command_timeout: u64,

    #[serde(default)]
    pub logging: LoggingConfig,

    /// Optional path to a markdown file whose contents are injected into the
    /// agent's system prompt on every startup.  Supports `~` for the home
    /// directory.  Example: `~/.clide/context.md`
    #[serde(default)]
    pub context_file: Option<String>,

    /// Scheduled tasks (cron-like) that run in the background.
    /// Each task can be a natural language prompt, a skill name, or a raw command.
    #[serde(default)]
    pub scheduled_tasks: Vec<ScheduledTask>,

    /// Provider cascade configuration (tried in order).
    /// If empty, a single Gemini provider is created from gemini_api_key/gemini_model.
    #[serde(default)]
    pub providers: Vec<ProviderConfigYaml>,

    /// All secrets from ~/.clide/secrets.yaml plus env overrides.
    /// Available as ${KEY_NAME} placeholders in skill commands.
    /// Never serialised back to disk.
    #[serde(skip)]
    pub secrets: HashMap<String, String>,
}

fn default_model() -> String {
    "gemini-2.5-flash".to_string()
}

fn default_fallback_model() -> String {
    "gemini-2.5-pro".to_string()
}

fn default_memory_messages() -> usize {
    10
}

fn default_true() -> bool {
    true
}

fn default_platform() -> String {
    "matrix".to_string()
}

fn default_timeout() -> u64 {
    60
}

fn default_agent_steps() -> usize {
    40
}

fn default_command_timeout() -> u64 {
    120
}

fn default_blocked_commands() -> Vec<String> {
    vec![
        "rm -rf /".to_string(),
        "mkfs".to_string(),
        "dd if=".to_string(),
    ]
}

fn default_blocked_patterns() -> Vec<String> {
    vec![
        // Block rm on system root paths only (allows /home, /tmp)
        r"rm\s+(-[a-zA-Z]*\s+)*/$".to_string(),           // rm -rf / (root itself)
        r"rm\s+(-[a-zA-Z]*\s+)*/boot\b".to_string(),      // rm ... /boot
        r"rm\s+(-[a-zA-Z]*\s+)*/etc\b".to_string(),       // rm ... /etc
        r"rm\s+(-[a-zA-Z]*\s+)*/usr\b".to_string(),       // rm ... /usr
        r"rm\s+(-[a-zA-Z]*\s+)*/var\b".to_string(),       // rm ... /var
        r"rm\s+(-[a-zA-Z]*\s+)*/sys\b".to_string(),       // rm ... /sys
        r"rm\s+(-[a-zA-Z]*\s+)*/proc\b".to_string(),      // rm ... /proc
        r"rm\s+(-[a-zA-Z]*\s+)*/dev\b".to_string(),       // rm ... /dev
        r"mkfs\b".to_string(),
        r"dd\s+.*\bof=/dev/".to_string(),
        r">\s*/dev/sd[a-z]".to_string(),
        // Dangerous system commands
        r":\(\)\s*\{\s*:\s*\|\s*:\s*&\s*\}".to_string(), // fork bomb
        r"chmod\s+(-[a-zA-Z]*\s+)?[0-7]*777\s+/".to_string(),
        // chown of / or of a whole system directory (paths below them pass).
        // The regex crate has no look-ahead: a pattern using it is dropped.
        r"\bchown[ \t]+(?:[^\s;&|]+[ \t]+)+/(?:(?:bin|boot|dev|etc|lib|lib64|proc|sbin|sys|usr|var)/?)?\*?(?:\s|$|[;&|])".to_string(),
        // Credential exfiltration
        r"curl\s+.*\bupload\b.*\b(secrets|config|\.env|\.ssh|id_rsa)".to_string(),
        r"wget\s+.*--post-file".to_string(),
        // Process/system manipulation
        r"kill\s+-9\s+1\b".to_string(),
        r"shutdown\b".to_string(),
        r"reboot\b".to_string(),
        r"init\s+0".to_string(),
    ]
}

/// Accept `[123, "456"]` — people often quote numbers in YAML.
fn deserialize_ids<'de, D>(d: D) -> Result<Vec<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Option<Vec<serde_yaml::Value>> = Option::deserialize(d)?;
    raw.unwrap_or_default()
        .into_iter()
        .map(|v| match &v {
            serde_yaml::Value::Number(n) => n.as_i64(),
            serde_yaml::Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
        .ok_or_else(|| {
            serde::de::Error::custom("authorized_telegram_ids must be a list of numbers")
        }))
        .collect()
}

/// How a Telegram sender was recognised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelegramAuth {
    /// Numeric id is in `authorized_telegram_ids`.
    ById,
    /// No ids configured and the real @username is in `authorized_users`.
    ByUsername,
    Denied,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct LoggingConfig {
    #[serde(default)]
    pub level: String,
}

impl Config {
    /// Load config from ~/.clide/config.yaml, then overlay secrets.yaml,
    /// then override with environment variables (highest priority).
    pub fn load() -> anyhow::Result<Self> {
        let path = Self::path();
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| {
                anyhow::anyhow!(
                    "Cannot read config {:?}: {}\nRun installer or copy config.example.yaml",
                    path,
                    e,
                )
            })?;
        // Strip control characters that YAML doesn't allow.
        // Only tab (0x09) and newline (0x0A) are valid control chars in YAML.
        // This silently removes \r (Windows line endings) and stray control
        // chars that can creep in when copy-pasting tokens from apps like
        // Telegram, email clients, or web browsers.
        let content: String = raw
            .chars()
            .filter(|&c| c == '\t' || c == '\n' || (c >= ' ' && c != '\x7f'))
            .collect();
        let mut cfg: Config = serde_yaml::from_str(&content).map_err(|e| {
            anyhow::anyhow!(
                "{}\n\nHint: Make sure all values (especially matrix_access_token and matrix_room_id) \
are wrapped in double quotes in your config file.\n\
Example:  matrix_access_token: \"syt_abc123...\"\n\
Tokens or IDs containing special characters (like ':') must be quoted.",
                e
            )
        })?;

        // ── 1. Load ~/.clide/secrets.yaml (optional) ──────────────────────────
        let secrets_path = Self::secrets_path();
        if secrets_path.exists() {
            match std::fs::read_to_string(&secrets_path) {
                Ok(raw_secrets) => {
                    let secrets_content = raw_secrets.replace('\r', "");
                    match serde_yaml::from_str::<HashMap<String, String>>(&secrets_content) {
                        Ok(map) => {
                            // Apply known keys to their first-class config fields.
                            apply_secret(&map, "GEMINI_API_KEY",        &mut cfg.gemini_api_key);
                            apply_secret(&map, "MATRIX_ACCESS_TOKEN",   &mut cfg.matrix_access_token);
                            apply_secret(&map, "TELEGRAM_BOT_TOKEN",    &mut cfg.telegram_bot_token);
                            apply_secret(&map, "ANTHROPIC_API_KEY",     &mut cfg.anthropic_api_key);
                            apply_secret(&map, "OPENAI_API_KEY",        &mut cfg.openai_api_key);
                            apply_secret(&map, "GROQ_API_KEY",          &mut cfg.groq_api_key);
                            apply_secret(&map, "XAI_API_KEY",           &mut cfg.xai_api_key);
                            // Store everything — custom secrets are available in skills too.
                            cfg.secrets = map;
                        }
                        Err(e) => {
                            eprintln!("Warning: could not parse {:?}: {}", secrets_path, e);
                        }
                    }
                }
                Err(e) => {
                    eprintln!("Warning: could not read {:?}: {}", secrets_path, e);
                }
            }
        }

        // ── 2. Environment variables (highest priority) ────────────────────────
        override_from_env("GEMINI_API_KEY",       &mut cfg.gemini_api_key,       &mut cfg.secrets);
        override_from_env("MATRIX_ACCESS_TOKEN",  &mut cfg.matrix_access_token,  &mut cfg.secrets);
        override_from_env("TELEGRAM_BOT_TOKEN",   &mut cfg.telegram_bot_token,   &mut cfg.secrets);
        override_from_env("ANTHROPIC_API_KEY",    &mut cfg.anthropic_api_key,    &mut cfg.secrets);
        override_from_env("OPENAI_API_KEY",       &mut cfg.openai_api_key,       &mut cfg.secrets);
        override_from_env("GROQ_API_KEY",         &mut cfg.groq_api_key,         &mut cfg.secrets);
        override_from_env("XAI_API_KEY",          &mut cfg.xai_api_key,          &mut cfg.secrets);

        // Sync first-class fields back into the secrets map so skills can
        // reference them as ${GEMINI_API_KEY} etc. even when set in config.yaml.
        sync_to_secrets(&cfg.gemini_api_key,       "GEMINI_API_KEY",       &mut cfg.secrets);
        sync_to_secrets(&cfg.matrix_access_token,  "MATRIX_ACCESS_TOKEN",  &mut cfg.secrets);
        sync_to_secrets(&cfg.telegram_bot_token,   "TELEGRAM_BOT_TOKEN",   &mut cfg.secrets);
        sync_to_secrets(&cfg.anthropic_api_key,    "ANTHROPIC_API_KEY",    &mut cfg.secrets);
        sync_to_secrets(&cfg.openai_api_key,       "OPENAI_API_KEY",       &mut cfg.secrets);
        sync_to_secrets(&cfg.groq_api_key,         "GROQ_API_KEY",         &mut cfg.secrets);
        sync_to_secrets(&cfg.xai_api_key,          "XAI_API_KEY",          &mut cfg.secrets);

        // ── 3. Inject named host entries as ${HOST_<NICK>_IP} etc. ────────────
        // This runs silently — missing hosts.yaml is not an error.
        if let Ok(host_map) = hosts::load() {
            hosts::inject_into_secrets(&host_map, &mut cfg.secrets);
        }

        // ── 4. Resolve any "pass:..." references via GNU pass ─────────────────
        // Optional: requires `pkg install gnupg pass` and a GPG key.
        // Values that can't be resolved are left as-is with a stderr warning.
        pass_store::resolve_all(&mut cfg.secrets);

        cfg.apply_documented_keys();
        Ok(cfg)
    }

    /// The models actually tried, in order (shown by /stats).
    pub fn provider_chain(&self) -> String {
        let chain: Vec<String> = self
            .resolve_providers()
            .iter()
            .map(|p| format!("{} ({})", p.name, p.model))
            .collect();
        if chain.is_empty() {
            "none configured".to_string()
        } else {
            chain.join(" → ")
        }
    }

    /// Either name switches the feature off.
    fn apply_documented_keys(&mut self) {
        self.enable_reflection &= self.self_reflection.unwrap_or(true);
        self.enable_fact_extraction &= self.extract_facts.unwrap_or(true);
    }

    pub fn path() -> PathBuf {
        let home = std::env::var("HOME").unwrap_or_default();
        PathBuf::from(home).join(".clide/config.yaml")
    }

    /// Path to the optional centralised secrets file.
    pub fn secrets_path() -> PathBuf {
        let home = std::env::var("HOME").unwrap_or_default();
        PathBuf::from(home).join(".clide/secrets.yaml")
    }

    pub fn get_model(&self) -> &str {
        &self.gemini_model
    }

    /// Resolve the `providers` list into concrete `ProviderConfig` values.
    ///
    /// Looks up each provider's `api_key_env` in the `secrets` map and
    /// skips providers with empty/missing keys. If no providers are
    /// configured but `gemini_api_key` is set, creates a single Gemini
    /// provider for backward compatibility.
    pub fn resolve_providers(&self) -> Vec<ProviderConfig> {
        if !self.providers.is_empty() {
            let mut resolved = Vec::new();
            for p in &self.providers {
                let api_key = self
                    .secrets
                    .get(&p.api_key_env)
                    .cloned()
                    .unwrap_or_default();
                if api_key.is_empty() {
                    continue;
                }
                resolved.push(ProviderConfig {
                    name: p.name.clone(),
                    api_type: p.api_type.clone(),
                    api_base: p.api_base.clone(),
                    api_key,
                    model: p.model.clone(),
                    rpm_limit: p.rpm,
                    rpd_limit: p.rpd,
                });
            }
            if !resolved.is_empty() {
                return resolved;
            }
            // All provider keys empty — fall through to Gemini default
        }

        // Backward compatibility: use gemini_api_key if set
        if !self.gemini_api_key.is_empty() {
            vec![ProviderConfig {
                name: "Gemini".to_string(),
                api_type: ApiType::Gemini,
                api_base: "https://generativelanguage.googleapis.com/v1beta".to_string(),
                api_key: self.gemini_api_key.clone(),
                model: self.gemini_model.clone(),
                rpm_limit: 10,
                rpd_limit: 250,
            }]
        } else {
            vec![]
        }
    }

    /// Load the contents of the configured `context_file`, if any.
    /// Returns `None` when no file is configured or the file cannot be read.
    /// Tildes in the path are expanded to `$HOME`.
    pub fn load_context_file(&self) -> Option<String> {
        let raw_path = self.context_file.as_deref()?;
        if raw_path.is_empty() {
            return None;
        }
        let expanded = if raw_path.starts_with('~') {
            let home = std::env::var("HOME").unwrap_or_default();
            raw_path.replacen('~', &home, 1)
        } else {
            raw_path.to_string()
        };
        match std::fs::read_to_string(&expanded) {
            Ok(content) if !content.trim().is_empty() => Some(content),
            Ok(_) => {
                eprintln!("Warning: context_file {:?} is empty, skipping", expanded);
                None
            }
            Err(e) => {
                eprintln!("Warning: could not read context_file {:?}: {}", expanded, e);
                None
            }
        }
    }

    /// Check if a user (Matrix user ID or Telegram @username) is in the
    /// authorized_users list.  Comparison is case-insensitive because Telegram
    /// usernames are case-insensitive (the API may return them in a different
    /// case than the user configured).
    pub fn is_authorized(&self, user: &str) -> bool {
        let lower = user.to_lowercase();
        self.authorized_users.iter().any(|u| u.to_lowercase() == lower)
    }

    /// Authorize a Telegram sender by numeric id, or — only while no ids are
    /// configured — by real username.  A first name is never accepted: anyone
    /// can set it to anything.
    pub fn telegram_auth(&self, sender_id: i64, username: Option<&str>) -> TelegramAuth {
        if !self.authorized_telegram_ids.is_empty() {
            return if self.authorized_telegram_ids.contains(&sender_id) {
                TelegramAuth::ById
            } else {
                TelegramAuth::Denied
            };
        }
        match username {
            Some(name) if !name.is_empty() && self.is_authorized(name) => TelegramAuth::ByUsername,
            _ => TelegramAuth::Denied,
        }
    }
}

// ── Private helpers ────────────────────────────────────────────────────────

/// If `map` contains `key` with a non-empty value, copy it into `field`.
fn apply_secret(map: &HashMap<String, String>, key: &str, field: &mut String) {
    if let Some(v) = map.get(key) {
        if !v.is_empty() {
            *field = v.clone();
        }
    }
}

/// If the environment variable `key` is set and non-empty, override both the
/// config `field` and the `secrets` map entry.
fn override_from_env(key: &str, field: &mut String, secrets: &mut HashMap<String, String>) {
    if let Ok(v) = std::env::var(key) {
        if !v.is_empty() {
            *field = v.clone();
            secrets.insert(key.to_string(), v);
        }
    }
}

/// If `value` is non-empty and not yet present in `secrets`, add it so that
/// values set directly in config.yaml are also reachable as ${KEY} in skills.
fn sync_to_secrets(value: &str, key: &str, secrets: &mut HashMap<String, String>) {
    if !value.is_empty() {
        secrets.entry(key.to_string()).or_insert_with(|| value.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(yaml: &str) -> Config {
        serde_yaml::from_str(&format!("gemini_api_key: \"\"\n{}", yaml)).unwrap()
    }

    #[test]
    fn first_name_equal_to_authorized_username_is_rejected() {
        // The sender has no username; their first name is "alice".
        let c = cfg("authorized_users: [alice]");
        assert_eq!(c.telegram_auth(999, None), TelegramAuth::Denied);
    }

    #[test]
    fn real_username_is_accepted_only_while_no_ids_are_set() {
        let c = cfg("authorized_users: [alice]");
        assert_eq!(c.telegram_auth(999, Some("Alice")), TelegramAuth::ByUsername);
        let c = cfg("authorized_users: [alice]\nauthorized_telegram_ids: [42]");
        assert_eq!(c.telegram_auth(999, Some("alice")), TelegramAuth::Denied);
        assert_eq!(c.telegram_auth(42, None), TelegramAuth::ById);
    }

    #[test]
    fn quoted_ids_are_accepted_and_nothing_is_open_by_default() {
        let c = cfg("authorized_telegram_ids: [\"42\", 7]");
        assert_eq!(c.authorized_telegram_ids, vec![42, 7]);
        assert!(!c.allow_group_chats);
        let c = cfg("");
        assert_eq!(c.telegram_auth(0, Some("")), TelegramAuth::Denied);
    }

    #[test]
    fn default_block_patterns_compile_and_match_what_they_say() {
        let res: Vec<regex::Regex> = default_blocked_patterns()
            .iter()
            .map(|p| regex::Regex::new(p).unwrap_or_else(|e| panic!("{p}: {e}")))
            .collect();
        let blocked = |c: &str| res.iter().any(|r| r.is_match(c));
        for cmd in [
            ":(){ :|:& };:",
            "chown -R me /",
            "chown -R me:me /etc",
            "sudo chown -R me /usr/",
            "chown --recursive me /*",
            "chown me /tmp/x /var",
        ] {
            assert!(blocked(cmd), "should block: {cmd}");
        }
        for cmd in [
            "chown -R me /home/me",
            "chown www-data /var/www/site",
            "chown me /tmp/file",
            "chown -R me ./dir",
            "chown me file && ls /",
            "chown me file\ncd /",
            "sudo chown -R me ./app\nfind / -name x",
        ] {
            assert!(!blocked(cmd), "should allow: {cmd}");
        }
    }

    #[test]
    fn switches_named_in_the_example_config_work() {
        let mut c = cfg("self_reflection: false\nextract_facts: false\n");
        c.apply_documented_keys();
        assert!(!c.enable_reflection && !c.enable_fact_extraction);
        let mut c = cfg("");
        c.apply_documented_keys();
        assert!(c.enable_reflection && c.enable_fact_extraction);
    }
}
