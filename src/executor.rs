// ============================================
// executor.rs - Safe Command Execution
// ============================================

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::Sender;
use tracing::{debug, error, warn};

use regex::Regex;

use crate::config::Config;
use crate::scrubber;

/// Maximum length for a single line sent to the live output channel.
/// Lines longer than this are truncated for display (full output still captured).
const MAX_LINE_DISPLAY_BYTES: usize = 4096;

/// Hard cap on stdout per command (2 MB). Output beyond this is drained and
/// discarded so the child process never blocks, but is not held in RAM.
const MAX_STDOUT_BYTES: usize = 2 * 1024 * 1024;
/// Stderr gets a smaller cap — it's rarely useful in bulk.
const MAX_STDERR_BYTES: usize = 512 * 1024;

/// Variables a command inherits from Clide's own environment.  Everything else
/// (API keys, bot tokens, passwords) is kept out of the child shell.  Besides
/// the basics these are what Termux, ssh, systemctl --user and proxies need.
const SAFE_ENV_VARS: &[&str] = &[
    "PATH", "PREFIX", "USER", "LOGNAME", "SHELL", "LANG", "LANGUAGE", "TERM", "TZ",
    "LD_PRELOAD", "LD_LIBRARY_PATH", "BOOTCLASSPATH", "DEX2OATBOOTCLASSPATH",
    "EXTERNAL_STORAGE", "SSH_AUTH_SOCK", "DBUS_SESSION_BUS_ADDRESS", "GNUPGHOME",
    "PASSWORD_STORE_DIR", "http_proxy", "https_proxy", "no_proxy", "HTTP_PROXY",
    "HTTPS_PROXY", "NO_PROXY",
];
const SAFE_ENV_PREFIXES: &[&str] = &["LC_", "XDG_", "TERMUX_", "ANDROID_"];

/// SSH connection details from hosts.yaml (or HOST_* secrets): the model may use
/// these by name, unlike every other secret.
pub fn is_host_key(key: &str) -> bool {
    key.starts_with("HOST_")
        && (["_IP", "_USER", "_PORT", "_KEY_PATH"].iter().any(|s| key.ends_with(s))
            || key == "HOST_SSH_KEY")
}

/// Variables that hold credentials although their prefix looks harmless,
/// such as TERMUX_SSH_PASSPHRASE.
fn is_credential_name(name: &str) -> bool {
    ["PASSPHRASE", "PASSWORD", "TOKEN", "SECRET", "API_KEY"]
        .iter()
        .any(|s| name.contains(s))
}

/// True when `name` occurs in `text` as a whole word.
fn names(text: &str, name: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    !name.is_empty()
        && text.match_indices(name).any(|(i, _)| {
            !text[..i].chars().next_back().is_some_and(word)
                && !text[i + name.len()..].chars().next().is_some_and(word)
        })
}

#[derive(Debug, Clone)]
pub struct Executor {
    config: Config,
    /// Compiled regex patterns for blocked commands.
    blocked_regexes: Vec<Regex>,
}

#[derive(Debug, Clone)]
pub struct ExecutionResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub duration_ms: u64,
}

impl ExecutionResult {
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }

    pub fn output(&self) -> String {
        if self.stderr.is_empty() {
            self.stdout.clone()
        } else if self.stdout.is_empty() {
            self.stderr.clone()
        } else {
            format!("{}\n{}", self.stdout, self.stderr)
        }
    }
}

impl Executor {
    pub fn new(config: Config) -> Self {
        let blocked_regexes: Vec<Regex> = config
            .blocked_patterns
            .iter()
            .filter_map(|p| match Regex::new(p) {
                Ok(r) => Some(r),
                Err(e) => {
                    warn!("Invalid blocked_pattern regex '{}': {}", p, e);
                    None
                }
            })
            .collect();
        debug!("Compiled {} blocked command regex patterns", blocked_regexes.len());
        Self { config, blocked_regexes }
    }

    /// The secrets a skill (or a command the owner wrote) mentions by name.
    pub fn secrets_named_in<'a>(
        &self,
        texts: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<String, String> {
        let texts: Vec<&str> = texts.into_iter().collect();
        self.config
            .secrets
            .iter()
            .filter(|(k, _)| texts.iter().any(|t| names(t, k)))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Everything a command the owner wrote (skill, schedule, workflow) may
    /// see: the environment variables and the secrets it names.
    pub fn owner_env<'a>(
        &self,
        texts: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<String, String> {
        let texts: Vec<&str> = texts.into_iter().collect();
        let mut env = self.env_named_in(texts.iter().copied());
        env.extend(self.secrets_named_in(texts.iter().copied()));
        env
    }

    /// Variables of Clide's own environment that the texts name.  They are
    /// passed on to the shell, never pasted into a command.
    pub fn env_named_in<'a>(
        &self,
        texts: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<String, String> {
        let texts: Vec<&str> = texts.into_iter().collect();
        std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .filter(|(k, _)| texts.iter().any(|t| names(t, k)))
            .collect()
    }

    /// Take in hosts added or edited since startup.
    pub fn refresh_hosts(&mut self, hosts: &crate::hosts::HostMap) {
        crate::hosts::inject_into_secrets(hosts, &mut self.config.secrets);
    }

    /// The SSH host variables mentioned in `text`, and nothing else.
    pub fn host_env(&self, text: &str) -> HashMap<String, String> {
        let mut env = self.secrets_named_in([text]);
        env.retain(|k, _| is_host_key(k));
        env
    }

    /// Fill in `${HOST_<NICK>_*}` placeholders, so the model can address a host
    /// without ever being told its address.
    pub fn resolve_hosts(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (k, v) in &self.config.secrets {
            if is_host_key(k) {
                out = out.replace(&format!("${{{}}}", k), v);
            }
        }
        out
    }

    /// A `sh -c` command with a clean environment plus `extra_env`.
    fn shell(&self, command_str: &str, extra_env: &HashMap<String, String>) -> Command {
        // Always set a valid CWD so the child shell never fails with
        // "getcwd() failed: No such file or directory" (common on Termux
        // when the process was started from an inaccessible directory).
        let home_dir = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());

        // Propagate HOME and TMPDIR explicitly so child processes (including
        // tools like AIWB) inherit correct values even if the parent env is
        // incomplete.  TMPDIR is set by telegram_bot.rs to $HOME/.clide/tmp
        // to avoid /tmp which is read-only on Termux/Android.
        let safe_tmp = std::env::var("TMPDIR")
            .unwrap_or_else(|_| format!("{}/.clide/tmp", home_dir));

        let inherited = std::env::vars_os().filter(|(name, _)| {
            name.to_str().is_some_and(|n| {
                (SAFE_ENV_VARS.contains(&n)
                    || SAFE_ENV_PREFIXES.iter().any(|p| n.starts_with(p)))
                    && !is_credential_name(n)
                    && !self.config.secrets.contains_key(n)
            })
        });

        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(command_str)
            .current_dir(&home_dir)
            .env_clear()
            .envs(inherited)
            .env("HOME", &home_dir)
            .env("TMPDIR", &safe_tmp)
            .env("TEMPDIR", &safe_tmp)
            .env("TMP", &safe_tmp)
            .env("TEMP", &safe_tmp)
            .envs(extra_env)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// A command as it may be written to the log.
    fn redacted(&self, command_str: &str) -> String {
        scrubber::scrub(command_str, &self.config.secrets)
    }

    /// Run a command the AI wrote: its environment holds no secrets, only the
    /// SSH host variables it names.
    pub async fn execute(&self, command_str: &str) -> Result<ExecutionResult> {
        let env = self.host_env(command_str);
        self.execute_with_env(command_str, &env).await
    }

    /// Like `execute`, with the given variables added to the environment.
    pub async fn execute_with_env(
        &self,
        command_str: &str,
        extra_env: &HashMap<String, String>,
    ) -> Result<ExecutionResult> {
        let start = std::time::Instant::now();

        for blocked in &self.config.blocked_commands {
            if command_str.contains(blocked) {
                error!("Blocked command attempt (substring): {}", self.redacted(command_str));
                return Err(anyhow::anyhow!(
                    "Command contains blocked pattern: {}",
                    blocked
                ));
            }
        }

        for re in &self.blocked_regexes {
            if re.is_match(command_str) {
                error!("Blocked command attempt (regex): {}", self.redacted(command_str));
                return Err(anyhow::anyhow!(
                    "Command matches blocked regex pattern: {}",
                    re.as_str()
                ));
            }
        }

        debug!("Executing command: {}", self.redacted(command_str));

        let mut child = self
            .shell(command_str, extra_env)
            .spawn()
            .context("Failed to spawn command")?;

        let mut stdout_pipe = child.stdout.take().expect("stdout piped");
        let mut stderr_pipe = child.stderr.take().expect("stderr piped");

        // Read both streams concurrently with hard size caps.
        // After the cap is reached we drain the remainder to /dev/null so the
        // child is never blocked on a full pipe — avoiding deadlock.
        let (stdout_result, stderr_result) = tokio::join!(
            read_capped(&mut stdout_pipe, MAX_STDOUT_BYTES),
            read_capped(&mut stderr_pipe, MAX_STDERR_BYTES),
        );

        let status = child.wait().await?;
        let duration = start.elapsed().as_millis() as u64;

        let (stdout_bytes, stdout_truncated) = stdout_result.unwrap_or_default();
        let (stderr_bytes, stderr_truncated) = stderr_result.unwrap_or_default();

        let mut stdout = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
        if stdout_truncated {
            warn!("stdout truncated at {} MB for: {}", MAX_STDOUT_BYTES / 1024 / 1024, self.redacted(command_str));
            stdout.push_str(&format!(
                "\n[output truncated at {} MB]",
                MAX_STDOUT_BYTES / 1024 / 1024
            ));
        }

        let mut stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
        if stderr_truncated {
            stderr.push_str("\n[stderr truncated]");
        }

        Ok(ExecutionResult {
            stdout,
            stderr,
            exit_code: status.code().unwrap_or(-1),
            duration_ms: duration,
        })
    }

    /// Execute a command with streaming output.
    ///
    /// Behaves like `execute()` but reads stdout line-by-line, sending each
    /// batch of lines to `live_output` approximately every 500 ms.  This lets
    /// callers relay real-time progress for long-running commands.
    ///
    /// The final `ExecutionResult` contains the full captured output (subject
    /// to `MAX_STDOUT_BYTES` / `MAX_STDERR_BYTES` caps), identical to what
    /// `execute()` would return.
    pub async fn execute_streaming(
        &self,
        command_str: &str,
        live_output: Option<Sender<String>>,
    ) -> Result<ExecutionResult> {
        let env = self.host_env(command_str);
        self.execute_streaming_with_env(command_str, &env, live_output).await
    }

    /// Like `execute_streaming`, with the given variables added to the environment.
    pub async fn execute_streaming_with_env(
        &self,
        command_str: &str,
        extra_env: &HashMap<String, String>,
        live_output: Option<Sender<String>>,
    ) -> Result<ExecutionResult> {
        // If no live_output channel, just fall back to the regular method.
        let live_tx = match live_output {
            Some(tx) => tx,
            None => return self.execute_with_env(command_str, extra_env).await,
        };

        let start = std::time::Instant::now();

        // ── Blocked command checks (same as execute()) ───────────────────
        for blocked in &self.config.blocked_commands {
            if command_str.contains(blocked) {
                error!("Blocked command attempt (substring): {}", self.redacted(command_str));
                return Err(anyhow::anyhow!(
                    "Command contains blocked pattern: {}",
                    blocked
                ));
            }
        }
        for re in &self.blocked_regexes {
            if re.is_match(command_str) {
                error!("Blocked command attempt (regex): {}", self.redacted(command_str));
                return Err(anyhow::anyhow!(
                    "Command matches blocked regex pattern: {}",
                    re.as_str()
                ));
            }
        }

        debug!("Executing command (streaming): {}", self.redacted(command_str));

        let mut child = self
            .shell(command_str, extra_env)
            .spawn()
            .context("Failed to spawn command")?;

        let stdout_pipe = child.stdout.take().expect("stdout piped");
        let mut stderr_pipe = child.stderr.take().expect("stderr piped");

        // ── Stream stdout line-by-line with batching ─────────────────────
        // We read lines from stdout, accumulate them into a batch buffer,
        // and flush the batch to `live_tx` every ~500ms or when the buffer
        // gets large.  The full output is also accumulated (up to the cap).
        let batch_tx = live_tx;
        let stdout_handle: tokio::task::JoinHandle<(Vec<u8>, bool)> = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout_pipe);
            let mut full_buf: Vec<u8> = Vec::new();
            let mut truncated = false;
            let mut batch_lines: Vec<String> = Vec::new();
            let mut last_flush = tokio::time::Instant::now();
            let flush_interval = tokio::time::Duration::from_millis(500);

            loop {
                let mut line_buf = String::new();
                let read_result = tokio::time::timeout(
                    flush_interval,
                    reader.read_line(&mut line_buf),
                )
                .await;

                match read_result {
                    Ok(Ok(0)) => {
                        // EOF — flush remaining batch and break
                        if !batch_lines.is_empty() {
                            let batch = batch_lines.join("");
                            let _ = batch_tx.send(batch).await;
                        }
                        break;
                    }
                    Ok(Ok(_n)) => {
                        // Got a line — accumulate into full buffer (up to cap)
                        if full_buf.len() < MAX_STDOUT_BYTES {
                            let remaining = MAX_STDOUT_BYTES - full_buf.len();
                            if line_buf.len() <= remaining {
                                full_buf.extend_from_slice(line_buf.as_bytes());
                            } else {
                                full_buf.extend_from_slice(&line_buf.as_bytes()[..remaining]);
                                truncated = true;
                            }
                        } else if !truncated {
                            truncated = true;
                        }

                        // Truncate the line for display if too long
                        let display_line = if line_buf.len() > MAX_LINE_DISPLAY_BYTES {
                            let safe = crate::truncate_utf8(&line_buf, MAX_LINE_DISPLAY_BYTES);
                            format!("{}…\n", safe.trim_end_matches('\n'))
                        } else {
                            line_buf
                        };
                        batch_lines.push(display_line);

                        // Flush if enough time has passed or batch is large
                        if last_flush.elapsed() >= flush_interval || batch_lines.len() >= 50 {
                            let batch = batch_lines.join("");
                            let _ = batch_tx.send(batch).await;
                            batch_lines = Vec::new();
                            last_flush = tokio::time::Instant::now();
                        }
                    }
                    Ok(Err(_e)) => {
                        // Read error — flush and break
                        if !batch_lines.is_empty() {
                            let batch = batch_lines.join("");
                            let _ = batch_tx.send(batch).await;
                        }
                        break;
                    }
                    Err(_) => {
                        // Timeout — flush accumulated batch even though no new line arrived
                        if !batch_lines.is_empty() {
                            let batch = batch_lines.join("");
                            let _ = batch_tx.send(batch).await;
                            batch_lines = Vec::new();
                            last_flush = tokio::time::Instant::now();
                        }
                    }
                }
            }

            // If we hit the cap, drain remaining stdout so child doesn't block
            if truncated {
                let mut remaining_reader = reader.into_inner();
                let _ = tokio::io::copy(&mut remaining_reader, &mut tokio::io::sink()).await;
            }

            (full_buf, truncated)
        });

        // Read stderr fully with the existing capped approach
        let stderr_handle = tokio::spawn(async move {
            read_capped(&mut stderr_pipe, MAX_STDERR_BYTES).await.unwrap_or_default()
        });

        // Wait for both streams to finish, then wait for child exit
        let (stdout_result, stderr_result) = tokio::join!(stdout_handle, stderr_handle);

        let status = child.wait().await?;
        let duration = start.elapsed().as_millis() as u64;

        let (stdout_bytes, stdout_truncated) = stdout_result.unwrap_or_default();
        let (stderr_bytes, stderr_truncated) = stderr_result.unwrap_or_default();

        let mut stdout = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
        if stdout_truncated {
            warn!(
                "stdout truncated at {} MB for: {}",
                MAX_STDOUT_BYTES / 1024 / 1024,
                self.redacted(command_str)
            );
            stdout.push_str(&format!(
                "\n[output truncated at {} MB]",
                MAX_STDOUT_BYTES / 1024 / 1024
            ));
        }

        let mut stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
        if stderr_truncated {
            stderr.push_str("\n[stderr truncated]");
        }

        Ok(ExecutionResult {
            stdout,
            stderr,
            exit_code: status.code().unwrap_or(-1),
            duration_ms: duration,
        })
    }
}

/// Read at most `limit` bytes from `reader` into a buffer, then drain the
/// rest into a sink so the writing process is never blocked.
///
/// Returns `(bytes_read, was_truncated)`.
async fn read_capped(
    reader: &mut (impl AsyncReadExt + Unpin),
    limit: usize,
) -> Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    reader.take(limit as u64).read_to_end(&mut buf).await?;

    let truncated = buf.len() >= limit;
    if truncated {
        // Drain remaining bytes so the child can exit cleanly
        tokio::io::copy(reader, &mut tokio::io::sink()).await?;
    }

    Ok((buf, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn executor() -> Executor {
        let mut c: Config = serde_yaml::from_str("gemini_api_key: \"\"").unwrap();
        for (k, v) in [
            ("GEMINI_API_KEY", "gem-secret-value"),
            ("CUSTOM_TOKEN", "custom-secret-value"),
            ("HOST_PROD_IP", "10.9.8.7"),
        ] {
            c.secrets.insert(k.to_string(), v.to_string());
        }
        Executor::new(c)
    }

    #[tokio::test]
    async fn ai_commands_get_no_secrets_even_from_the_parent_environment() {
        std::env::set_var("CLIDE_TEST_PARENT_KEY", "parent-secret-value");
        let out = executor().execute("env").await.unwrap().stdout;
        assert!(!out.contains("secret-value"), "{out}");
        assert!(!out.contains("10.9.8.7"));
        assert!(out.contains("HOME="));
    }

    #[tokio::test]
    async fn host_variables_reach_a_command_that_names_them() {
        let e = executor();
        let out = e.execute("echo $HOST_PROD_IP $GEMINI_API_KEY").await.unwrap();
        assert_eq!(out.stdout, "10.9.8.7");
        assert_eq!(e.resolve_hosts("ping ${HOST_PROD_IP}"), "ping 10.9.8.7");
        assert_eq!(e.resolve_hosts("${GEMINI_API_KEY}"), "${GEMINI_API_KEY}");
    }

    #[tokio::test]
    async fn a_skill_sees_only_the_secrets_it_names() {
        let e = executor();
        let env = e.secrets_named_in(["echo \"$CUSTOM_TOKEN\""]);
        assert_eq!(env.len(), 1);
        let out = e.execute_with_env("env", &env).await.unwrap().stdout;
        assert!(out.contains("custom-secret-value"));
        assert!(!out.contains("gem-secret-value"));
    }

    #[tokio::test]
    async fn exported_variables_reach_only_the_owners_commands() {
        std::env::set_var("CLIDE_T_EXPORTED", "from-the-environment");
        std::env::set_var("TERMUX_T_PASSPHRASE", "keep-me-out");
        let config: Config = serde_yaml::from_str("gemini_api_key: \"\"\n").unwrap();
        let executor = Executor::new(config);
        let cmd = r#"echo "[$CLIDE_T_EXPORTED][$TERMUX_T_PASSPHRASE]""#;

        let by_model = executor.execute(cmd).await.unwrap().output();
        assert!(by_model.contains("[][]"), "{by_model}");

        let env = executor.owner_env(["echo $CLIDE_T_EXPORTED"]);
        let by_owner = executor.execute_with_env(cmd, &env).await.unwrap().output();
        assert!(by_owner.contains("[from-the-environment][]"), "{by_owner}");
    }

    #[tokio::test]
    async fn scheduled_skill_parameters_still_resolve() {
        let dir = std::env::temp_dir().join(format!("clide-skill-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("t.yaml"),
            "name: t\ndescription: t\nversion: \"1\"\ncommands:\n  - echo \"at {{host}}\"\n",
        )
        .unwrap();
        let mut config: Config = serde_yaml::from_str("gemini_api_key: \"\"\n").unwrap();
        config
            .secrets
            .insert("HOST_PROD_IP".into(), "10.9.8.7".into());
        let executor = Executor::new(config);
        let skills = crate::skills::SkillManager::new(dir.to_str().unwrap()).unwrap();
        let params = HashMap::from([("host".to_string(), "${HOST_PROD_IP}".to_string())]);

        let result = skills.execute_skill("t", &params, &executor).await.unwrap();
        assert!(result.results[0].output().contains("at 10.9.8.7"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
