// ============================================
// telegram.rs - Telegram Bot API HTTP Client
// ============================================

use anyhow::Result;
use log::{error, warn};
use reqwest::Client;
use serde::Deserialize;
use std::sync::{
    atomic::{AtomicI64, Ordering},
    Arc,
};

#[derive(Clone)]
pub struct TelegramClient {
    token: String,
    client: Client,
    /// Next offset to pass to getUpdates (prevents re-delivering old messages).
    /// Wrapped in Arc so clones share the same counter — critical for the
    /// stop-watcher task that runs concurrently with the main polling loop.
    offset: Arc<AtomicI64>,
}

/// A file attached to an incoming Telegram message.
#[derive(Debug, Clone)]
pub struct AttachedFile {
    /// Original filename (may be synthesised, e.g. "photo.jpg" for photos).
    pub filename: String,
    /// MIME type when provided by Telegram.
    pub mime_type: Option<String>,
    /// Raw file bytes downloaded from Telegram's CDN.
    pub bytes: Vec<u8>,
}

/// A single incoming Telegram message, simplified for the bot loop
#[derive(Debug, Clone)]
pub struct TelegramMessage {
    pub chat_id: i64,
    pub thread_id: Option<i64>,
    /// Display name (username, else first name).  Never use it to authorize.
    pub sender: String,
    /// Numeric Telegram user id of the sender (0 when Telegram sends none).
    pub sender_id: i64,
    /// The sender's real @username, if the account has one.
    pub sender_username: Option<String>,
    /// True for a one-to-one chat with the bot.
    pub is_private: bool,
    /// Text body of the message, or caption for media messages.
    pub text: String,
    /// Optional file attached to the message (document, photo, audio, video, voice).
    pub file: Option<AttachedFile>,
}

/// A callback query triggered by an inline keyboard button press.
#[derive(Debug, Clone)]
pub struct TelegramCallbackQuery {
    pub id: String,
    pub chat_id: i64,
    pub thread_id: Option<i64>,
    pub sender: String,
    pub sender_id: i64,
    pub sender_username: Option<String>,
    pub is_private: bool,
    pub data: String,
}

/// A single update from Telegram — either a message or a callback query.
#[derive(Debug, Clone)]
pub enum TelegramUpdate {
    Message(TelegramMessage),
    Callback(TelegramCallbackQuery),
}

// ── Telegram API response types ────────────────────────────────────────────────

/// BUG FIX: `result` must be `#[serde(default)]` so that error responses like
/// `{"ok":false,"error_code":409,"description":"Conflict: can't use getUpdates…"}`
/// (returned when a webhook is active) deserialise without panicking the loop.
#[derive(Deserialize)]
struct GetUpdatesResponse {
    ok: bool,
    #[serde(default)]
    result: Vec<Update>,
    /// Present when ok=false (e.g. 401 Unauthorized, 409 Conflict).
    error_code: Option<i64>,
    description: Option<String>,
}

#[derive(Deserialize)]
struct Update {
    update_id: i64,
    message: Option<Message>,
    callback_query: Option<CallbackQuery>,
}

#[derive(Deserialize)]
struct CallbackQuery {
    id: String,
    from: Option<User>,
    message: Option<CallbackMessage>,
    data: Option<String>,
}

/// Minimal message info embedded in a callback_query (different shape from Message).
#[derive(Deserialize)]
struct CallbackMessage {
    chat: Chat,
    message_thread_id: Option<i64>,
}

#[derive(Deserialize)]
struct Message {
    chat: Chat,
    from: Option<User>,
    /// Present when the message belongs to a forum topic (thread).
    message_thread_id: Option<i64>,
    /// Set for plain text messages.
    text: Option<String>,
    /// Set for media messages (photo, document, …) when the user adds a caption.
    caption: Option<String>,
    // ── Media attachment types ──────────────────────────────────────────────
    document: Option<Document>,
    /// Telegram sends photos as an array of sizes; we pick the largest one.
    photo: Option<Vec<PhotoSize>>,
    audio: Option<Document>,
    video: Option<Document>,
    voice: Option<Document>,
    video_note: Option<VideoNote>,
}

/// Shared shape for document / audio / video / voice attachments.
#[derive(Deserialize)]
struct Document {
    file_id: String,
    file_name: Option<String>,
    mime_type: Option<String>,
}

#[derive(Deserialize)]
struct PhotoSize {
    file_id: String,
}

#[derive(Deserialize)]
struct VideoNote {
    file_id: String,
}

#[derive(Deserialize)]
struct Chat {
    id: i64,
    /// "private", "group", "supergroup" or "channel".
    #[serde(rename = "type", default)]
    kind: String,
}

#[derive(Deserialize)]
struct User {
    id: i64,
    username: Option<String>,
    first_name: String,
}

/// Split a Telegram `from` object into (display name, numeric id, real username).
/// The display name may fall back to the first name, which anyone can set to
/// anything, so authorization must only look at the id and the real username.
fn identify(from: Option<User>) -> (String, i64, Option<String>) {
    match from {
        Some(u) => (
            u.username.clone().unwrap_or(u.first_name),
            u.id,
            u.username,
        ),
        None => ("unknown".to_string(), 0, None),
    }
}

/// Response from getFile — gives us the CDN path to download a file.
#[derive(Deserialize)]
struct GetFileResponse {
    ok: bool,
    result: Option<FileInfo>,
}

#[derive(Deserialize)]
struct FileInfo {
    file_path: Option<String>,
}

/// Minimal wrapper around a Telegram API response that carries a result.message_id
#[derive(Deserialize)]
struct SentMessage {
    message_id: i64,
}

#[derive(Deserialize)]
struct SendResponse {
    ok: bool,
    result: Option<SentMessage>,
    description: Option<String>,
}

// ── Client implementation ──────────────────────────────────────────────────────

impl TelegramClient {
    pub fn new(token: String) -> Self {
        // Set a connect timeout so the bot doesn't hang indefinitely on Android
        // when the network is unavailable (e.g. after screen-off).
        let client = Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .build()
            .unwrap_or_default();
        Self {
            token,
            client,
            offset: Arc::new(AtomicI64::new(0)),
        }
    }

    /// Call getMe to verify the bot token and return the bot's username.
    /// Use this on startup to confirm the token is valid before polling.
    pub async fn get_me(&self) -> Result<String> {
        let url = format!("https://api.telegram.org/bot{}/getMe", self.token);
        let resp: serde_json::Value = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?
            .json()
            .await
            .map_err(reqwest::Error::without_url)?;

        if resp["ok"].as_bool() == Some(true) {
            let username = resp["result"]["username"]
                .as_str()
                .unwrap_or("unknown")
                .to_string();
            Ok(username)
        } else {
            let desc = resp["description"]
                .as_str()
                .unwrap_or("Unknown error — check your TELEGRAM_BOT_TOKEN");
            Err(anyhow::anyhow!("{}", desc))
        }
    }

    /// Load the last acknowledged offset from disk so restarts don't re-deliver
    /// already-processed messages.  Call this once after `new()`.
    pub fn load_offset(&self, path: &str) {
        if let Ok(s) = std::fs::read_to_string(path) {
            if let Ok(v) = s.trim().parse::<i64>() {
                self.offset.store(v, Ordering::SeqCst);
            }
        }
    }

    /// Persist the current offset to disk so it survives restarts.
    pub fn save_offset(&self, path: &str) {
        let v = self.offset.load(Ordering::SeqCst);
        let _ = std::fs::write(path, v.to_string());
    }

    /// Delete any active webhook so getUpdates long-polling can work.
    /// Call this once on startup to clear a webhook that may have been set
    /// previously (e.g. by another bot framework or during manual testing).
    /// Telegram returns 409 Conflict when getUpdates is called while a webhook
    /// is active, which would otherwise cause the polling loop to fail silently.
    pub async fn delete_webhook(&self) -> Result<()> {
        let url = format!(
            "https://api.telegram.org/bot{}/deleteWebhook?drop_pending_updates=false",
            self.token
        );
        let _: serde_json::Value = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?
            .json()
            .await
            .map_err(reqwest::Error::without_url)?;
        Ok(())
    }

    /// Long-poll Telegram for new updates (timeout=30s).
    /// Updates the shared offset so each update is delivered exactly once.
    /// Takes `&self` because the offset is behind an Arc — clones share it.
    pub async fn get_updates(&self) -> Result<Vec<TelegramUpdate>> {
        self.fetch_updates(30).await
    }

    /// Short-poll Telegram for new updates (timeout=5s).
    /// Used by the stop-watcher task so it can react quickly without blocking
    /// the 30-second long-poll window.
    pub async fn get_updates_short(&self) -> Result<Vec<TelegramUpdate>> {
        self.fetch_updates(5).await
    }

    /// Inner helper: call getUpdates with a configurable timeout.
    async fn fetch_updates(&self, timeout_secs: u32) -> Result<Vec<TelegramUpdate>> {
        let offset = self.offset.load(Ordering::SeqCst);
        let url = format!(
            "https://api.telegram.org/bot{}/getUpdates?offset={}&timeout={}&allowed_updates={}",
            self.token, offset, timeout_secs,
            "[\"message\",\"callback_query\"]"
        );

        let resp: GetUpdatesResponse = self.client.get(&url).send().await.map_err(reqwest::Error::without_url)?.json().await.map_err(reqwest::Error::without_url)?;

        if !resp.ok {
            error!(
                "Telegram getUpdates returned ok=false (code={:?}): {:?}",
                resp.error_code,
                resp.description
            );
            return Ok(vec![]);
        }

        let mut updates = Vec::new();
        for update in resp.result {
            // Advance the shared offset past this update so it isn't re-delivered.
            self.offset.store(update.update_id + 1, Ordering::SeqCst);

            if let Some(cb) = update.callback_query {
                let (sender, sender_id, sender_username) = identify(cb.from);
                let (chat_id, thread_id, is_private) = cb
                    .message
                    .map(|m| (m.chat.id, m.message_thread_id, m.chat.kind == "private"))
                    .unwrap_or((0, None, false));
                if let Some(data) = cb.data {
                    updates.push(TelegramUpdate::Callback(TelegramCallbackQuery {
                        id: cb.id,
                        chat_id,
                        thread_id,
                        sender,
                        sender_id,
                        sender_username,
                        is_private,
                        data,
                    }));
                }
            } else if let Some(msg) = update.message {
                // Use text for plain messages, caption for media messages.
                let text = msg.text.or(msg.caption).unwrap_or_default();

                let (sender, sender_id, sender_username) = identify(msg.from);
                let is_private = msg.chat.kind == "private";

                // Detect an attached file and try to download it.
                let file = self.extract_file(&msg.document, &msg.photo, &msg.audio, &msg.video, &msg.voice, &msg.video_note).await;

                // Only deliver the message if it has text, a caption, or a file.
                if !text.is_empty() || file.is_some() {
                    updates.push(TelegramUpdate::Message(TelegramMessage {
                        chat_id: msg.chat.id,
                        thread_id: msg.message_thread_id,
                        sender,
                        sender_id,
                        sender_username,
                        is_private,
                        text,
                        file,
                    }));
                }
            }
        }
        Ok(updates)
    }

    /// Inspect the message's media fields and download the first attachment found.
    /// Returns `None` if there is no attachment or if downloading fails.
    async fn extract_file(
        &self,
        document: &Option<Document>,
        photo: &Option<Vec<PhotoSize>>,
        audio: &Option<Document>,
        video: &Option<Document>,
        voice: &Option<Document>,
        video_note: &Option<VideoNote>,
    ) -> Option<AttachedFile> {
        // Determine (file_id, filename, mime_type) from whichever field is present.
        let (file_id, filename, mime_type): (&str, String, Option<String>) =
            if let Some(doc) = document {
                (
                    &doc.file_id,
                    doc.file_name.clone().unwrap_or_else(|| "document".to_string()),
                    doc.mime_type.clone(),
                )
            } else if let Some(photos) = photo {
                // Telegram sends multiple sizes; the last entry is the largest.
                let p = photos.last()?;
                (&p.file_id, "photo.jpg".to_string(), Some("image/jpeg".to_string()))
            } else if let Some(aud) = audio {
                (
                    &aud.file_id,
                    aud.file_name.clone().unwrap_or_else(|| "audio".to_string()),
                    aud.mime_type.clone(),
                )
            } else if let Some(vid) = video {
                (
                    &vid.file_id,
                    vid.file_name.clone().unwrap_or_else(|| "video".to_string()),
                    vid.mime_type.clone(),
                )
            } else if let Some(v) = voice {
                (
                    &v.file_id,
                    "voice.ogg".to_string(),
                    v.mime_type.clone().or_else(|| Some("audio/ogg".to_string())),
                )
            } else if let Some(vn) = video_note {
                (&vn.file_id, "video_note.mp4".to_string(), Some("video/mp4".to_string()))
            } else {
                return None;
            };

        // Resolve file_id → CDN path via getFile.
        let cdn_path = match self.get_file_path(file_id).await {
            Ok(p) => p,
            Err(e) => {
                warn!("getFile failed for file_id={}: {}", file_id, e);
                return None;
            }
        };

        // Download the raw bytes.
        let bytes = match self.download_file(&cdn_path).await {
            Ok(b) => b,
            Err(e) => {
                warn!("File download failed ({}): {}", cdn_path, e);
                return None;
            }
        };

        Some(AttachedFile { filename, mime_type, bytes })
    }

    /// Call Telegram's getFile API to resolve a file_id into a CDN path.
    async fn get_file_path(&self, file_id: &str) -> Result<String> {
        let url = format!(
            "https://api.telegram.org/bot{}/getFile?file_id={}",
            self.token, file_id
        );
        let resp: GetFileResponse = self.client.get(&url).send().await.map_err(reqwest::Error::without_url)?.json().await.map_err(reqwest::Error::without_url)?;
        if !resp.ok {
            return Err(anyhow::anyhow!("getFile returned ok=false for file_id={}", file_id));
        }
        resp.result
            .and_then(|f| f.file_path)
            .ok_or_else(|| anyhow::anyhow!("No file_path in getFile response"))
    }

    /// Download a file from Telegram's CDN using the path returned by getFile.
    async fn download_file(&self, file_path: &str) -> Result<Vec<u8>> {
        let url = format!(
            "https://api.telegram.org/file/bot{}/{}",
            self.token, file_path
        );
        let bytes = self.client.get(&url).send().await.map_err(reqwest::Error::without_url)?.bytes().await.map_err(reqwest::Error::without_url)?;
        Ok(bytes.to_vec())
    }

    /// Send a text reply to a chat. Returns the new message's message_id.
    /// When `thread_id` is `Some`, the message is posted into that forum topic.
    pub async fn send_message(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        text: &str,
    ) -> Result<i64> {
        let url = format!("https://api.telegram.org/bot{}/sendMessage", self.token);
        let mut body = serde_json::json!({
            "chat_id": chat_id,
            "text": text,
        });
        if let Some(tid) = thread_id {
            body["message_thread_id"] = serde_json::json!(tid);
        }
        let resp: SendResponse = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?
            .json()
            .await
            .map_err(reqwest::Error::without_url)?;

        if !resp.ok {
            let desc = resp.description.as_deref().unwrap_or("unknown error");
            return Err(anyhow::anyhow!("sendMessage failed: {}", desc));
        }
        Ok(resp.result.map(|m| m.message_id).unwrap_or(0))
    }

    /// Edit an existing message in a chat (best-effort; ignores "not modified" errors).
    pub async fn edit_message(&self, chat_id: i64, message_id: i64, text: &str) -> Result<()> {
        let url = format!(
            "https://api.telegram.org/bot{}/editMessageText",
            self.token
        );
        self.client
            .post(&url)
            .json(&serde_json::json!({
                "chat_id": chat_id,
                "message_id": message_id,
                "text": text,
            }))
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        Ok(())
    }

    /// Send an HTML-formatted message. Returns the new message's message_id.
    /// When `thread_id` is `Some`, the message is posted into that forum topic.
    pub async fn send_message_html(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        html: &str,
    ) -> Result<i64> {
        let url = format!("https://api.telegram.org/bot{}/sendMessage", self.token);
        let mut body = serde_json::json!({
            "chat_id": chat_id,
            "text": html,
            "parse_mode": "HTML",
        });
        if let Some(tid) = thread_id {
            body["message_thread_id"] = serde_json::json!(tid);
        }
        let resp: SendResponse = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?
            .json()
            .await
            .map_err(reqwest::Error::without_url)?;
        if !resp.ok {
            let desc = resp.description.as_deref().unwrap_or("unknown error");
            return Err(anyhow::anyhow!("send_message_html failed: {}", desc));
        }
        Ok(resp.result.map(|m| m.message_id).unwrap_or(0))
    }

    /// Edit an existing message with HTML formatting (best-effort).
    pub async fn edit_message_html(
        &self,
        chat_id: i64,
        message_id: i64,
        html: &str,
    ) -> Result<()> {
        let url = format!(
            "https://api.telegram.org/bot{}/editMessageText",
            self.token
        );
        self.client
            .post(&url)
            .json(&serde_json::json!({
                "chat_id": chat_id,
                "message_id": message_id,
                "text": html,
                "parse_mode": "HTML",
            }))
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        Ok(())
    }

    /// Send a local file as a Telegram document for the user to download.
    ///
    /// `file_path` must be a valid path on the local filesystem.
    /// `caption` is optional text shown below the file.
    /// When `thread_id` is `Some`, the document is posted into that forum topic.
    /// Returns the sent message's message_id.
    pub async fn send_document(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        file_path: &str,
        caption: Option<&str>,
    ) -> Result<i64> {
        let bytes = tokio::fs::read(file_path).await?;
        let filename = std::path::Path::new(file_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();
        self.send_document_bytes(chat_id, thread_id, bytes, &filename, caption).await
    }

    /// Send raw bytes as a Telegram document (file download).
    ///
    /// Useful when the file is already in memory (e.g. just generated).
    /// `filename` is shown in Telegram's UI as the document name.
    /// When `thread_id` is `Some`, the document is posted into that forum topic.
    /// Returns the sent message's message_id.
    pub async fn send_document_bytes(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        bytes: Vec<u8>,
        filename: &str,
        caption: Option<&str>,
    ) -> Result<i64> {
        let url = format!("https://api.telegram.org/bot{}/sendDocument", self.token);

        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(filename.to_string());

        let mut form = reqwest::multipart::Form::new()
            .text("chat_id", chat_id.to_string())
            .part("document", part);

        if let Some(tid) = thread_id {
            form = form.text("message_thread_id", tid.to_string());
        }
        if let Some(cap) = caption {
            form = form.text("caption", cap.to_string());
        }

        let resp: SendResponse = self
            .client
            .post(&url)
            .multipart(form)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?
            .json()
            .await
            .map_err(reqwest::Error::without_url)?;

        if !resp.ok {
            let desc = resp.description.as_deref().unwrap_or("unknown error");
            return Err(anyhow::anyhow!("sendDocument failed: {}", desc));
        }
        Ok(resp.result.map(|m| m.message_id).unwrap_or(0))
    }

    /// Send a text message with an inline keyboard. Returns the message_id.
    /// `inline_keyboard` is a 2D array of buttons: Vec<row>, each row is Vec<(text, callback_data)>.
    pub async fn send_message_with_keyboard(
        &self,
        chat_id: i64,
        thread_id: Option<i64>,
        html: &str,
        inline_keyboard: Vec<Vec<(String, String)>>,
    ) -> Result<i64> {
        let url = format!("https://api.telegram.org/bot{}/sendMessage", self.token);
        let keyboard_json: Vec<Vec<serde_json::Value>> = inline_keyboard
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|(text, data)| {
                        serde_json::json!({ "text": text, "callback_data": data })
                    })
                    .collect()
            })
            .collect();
        let mut body = serde_json::json!({
            "chat_id": chat_id,
            "text": html,
            "parse_mode": "HTML",
            "reply_markup": { "inline_keyboard": keyboard_json },
        });
        if let Some(tid) = thread_id {
            body["message_thread_id"] = serde_json::json!(tid);
        }
        let resp: SendResponse = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?
            .json()
            .await
            .map_err(reqwest::Error::without_url)?;
        if !resp.ok {
            let desc = resp.description.as_deref().unwrap_or("unknown error");
            return Err(anyhow::anyhow!("send_message_with_keyboard failed: {}", desc));
        }
        Ok(resp.result.map(|m| m.message_id).unwrap_or(0))
    }

    /// Answer a callback query to dismiss the "loading" spinner on the button.
    pub async fn answer_callback_query(&self, callback_query_id: &str) -> Result<()> {
        let url = format!(
            "https://api.telegram.org/bot{}/answerCallbackQuery",
            self.token
        );
        let _: serde_json::Value = self
            .client
            .post(&url)
            .json(&serde_json::json!({
                "callback_query_id": callback_query_id,
            }))
            .send()
            .await
            .map_err(reqwest::Error::without_url)?
            .json()
            .await
            .map_err(reqwest::Error::without_url)?;
        Ok(())
    }
}
