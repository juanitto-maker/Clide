// ============================================
// lib.rs - Library Root
// ============================================

pub mod agent;
pub mod bot;
pub mod config;
pub mod database;
pub mod executor;
pub mod gemini;
pub mod hosts;
pub mod logger;
pub mod pass_store;
pub mod matrix;
pub mod memory;
pub mod openai_client;
pub mod output_utils;
pub mod provider;
pub mod scrubber;
pub mod search;
pub mod skills;
pub mod ssh;
pub mod telegram;
pub mod telegram_bot;
pub mod update;
pub mod scheduler;
pub mod workflow;

pub use agent::Agent;
pub use bot::Bot;
pub use config::Config;
pub use database::{Conversation, ConversationSummary, Database, KnowledgeFact, Stats};
pub use executor::{ExecutionResult, Executor};
pub use gemini::{CommandAnalysis, GeminiClient};
pub use matrix::MatrixClient;
pub use telegram::TelegramClient;
pub use telegram_bot::TelegramBot;
pub use memory::Memory;
pub use ssh::{SshClient, SshOutput};
pub use skills::{Skill, SkillManager, SkillResult};
pub use workflow::{Workflow, WorkflowExecutor, WorkflowResult};

/// Truncate a string to at most `max_bytes` bytes without splitting a multi-byte
/// UTF-8 character. Returns a sub-slice of the original string.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut boundary = max_bytes;
    while !s.is_char_boundary(boundary) {
        boundary -= 1;
    }
    &s[..boundary]
}

/// The last `max_bytes` bytes of a string, without splitting a multi-byte
/// UTF-8 character. Returns a sub-slice of the original string.
pub fn tail_utf8(s: &str, max_bytes: usize) -> &str {
    let mut start = s.len().saturating_sub(max_bytes);
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const NAME: &str = env!("CARGO_PKG_NAME");

pub fn version() -> String {
    format!("{} v{}", NAME, VERSION)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_never_splits_a_character() {
        let s = "añ€🙂".repeat(5);
        for n in 0..=s.len() + 1 {
            assert!(truncate_utf8(&s, n).len() <= n.min(s.len()));
            assert!(tail_utf8(&s, n).len() <= n.min(s.len()));
        }
    }
}
