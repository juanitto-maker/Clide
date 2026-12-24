// ============================================
// gemini.rs - Google Gemini API Client (UPDATED)
// ============================================

use anyhow::{Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};

const GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta/models";

pub struct GeminiClient {
    client: Client,
    api_key: String,
    model: String,
    temperature: f32,
    max_tokens: usize,
    system_prompt: String,
}

#[derive(Debug, Serialize)]
struct GeminiRequest {
    contents: Vec<Content>,
    #[serde(rename = "generationConfig")]
    generation_config: GenerationConfig,
    #[serde(rename = "systemInstruction")]
    system_instruction: Option<Content>,
}

#[derive(Debug, Serialize)]
struct Content {
    parts: Vec<Part>,
}

#[derive(Debug, Serialize)]
struct Part {
    text: String,
}

#[derive(Debug, Serialize)]
struct GenerationConfig {
    temperature: f32,
    #[serde(rename = "maxOutputTokens")]
    max_output_tokens: usize,
    #[serde(rename = "responseMimeType")]
    response_mime_type: String,
}

#[derive(Debug, Deserialize)]
struct GeminiResponse {
    candidates: Vec<Candidate>,
}

#[derive(Debug, Deserialize)]
struct Candidate {
    content: ResponseContent,
}

#[derive(Debug, Deserialize)]
struct ResponseContent {
    parts: Vec<ResponsePart>,
}

#[derive(Debug, Deserialize)]
struct ResponsePart {
    text: String,
}

#[derive(Debug, Deserialize)]
struct GeminiError {
    error: Option<ApiError>,
}

#[derive(Debug, Deserialize)]
struct ApiError {
    code: u16,
    message: String,
}

impl GeminiClient {
    pub fn new(
        api_key: String,
        model: String,
        temperature: f32,
        max_tokens: usize,
        system_prompt: String,
    ) -> Self {
        Self {
            client: crate::provider::llm_client(),
            api_key,
            model,
            temperature,
            max_tokens,
            system_prompt,
        }
    }

    pub async fn analyze_command(&self, command: &str, context: &str) -> Result<CommandAnalysis> {
        let prompt = format!(
            "Context of previous conversation:\n{}\n\nUser input: \"{}\"\n\n\
            Analyze the input and decide if it's safe to run as a shell command.",
            context, command
        );

        let url = format!(
            "{}/{}:generateContent",
            GEMINI_BASE_URL, self.model
        );

        let request = GeminiRequest {
            contents: vec![Content { parts: vec![Part { text: prompt }] }],
            generation_config: GenerationConfig {
                temperature: self.temperature,
                max_output_tokens: self.max_tokens,
                response_mime_type: "application/json".to_string(),
            },
            system_instruction: Some(Content {
                parts: vec![Part { text: self.system_prompt.clone() }],
            }),
        };

        let resp = self.client.post(&url).header("x-goog-api-key", &self.api_key).json(&request).send().await?;

        let body_text = resp.text().await?;

        // Handle API error responses
        if let Ok(err_body) = serde_json::from_str::<GeminiError>(&body_text) {
            if let Some(err) = err_body.error {
                return Err(anyhow::anyhow!("Gemini API error {}: {}", err.code, err.message));
            }
        }

        let body: GeminiResponse = serde_json::from_str(&body_text)
            .context("Failed to parse Gemini response")?;

        let json_text = body.candidates.first()
            .context("No response candidates from Gemini")?
            .content.parts.first()
            .context("Empty response parts from Gemini")?
            .text
            .clone();

        let analysis: CommandAnalysis = serde_json::from_str(&json_text)
            .context("Failed to parse analysis JSON")?;

        Ok(analysis)
    }

    pub async fn generate(&self, prompt: &str) -> Result<String> {
        let url = format!(
            "{}/{}:generateContent",
            GEMINI_BASE_URL, self.model
        );

        let request = GeminiRequest {
            contents: vec![Content { parts: vec![Part { text: prompt.to_string() }] }],
            generation_config: GenerationConfig {
                temperature: self.temperature,
                max_output_tokens: self.max_tokens,
                response_mime_type: "text/plain".to_string(),
            },
            system_instruction: None,
        };

        let resp = self.client.post(&url).header("x-goog-api-key", &self.api_key).json(&request).send().await?;
        let body_text = resp.text().await?;
        
        // Try parse error first
        if let Ok(err_body) = serde_json::from_str::<GeminiError>(&body_text) {
            if let Some(err) = err_body.error {
                return Err(anyhow::anyhow!("Gemini API error {}: {}", err.code, err.message));
            }
        }

        let body: GeminiResponse = serde_json::from_str(&body_text)
            .context("Failed to parse Gemini response")?;

        Ok(body.candidates.first()
            .context("No response candidates from Gemini")?
            .content.parts.first()
            .context("Empty response parts from Gemini")?
            .text
            .clone())
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct CommandAnalysis {
    pub safe: bool,
    pub risk_level: String,
    pub explanation: String,
    pub suggestion: Option<String>,
}
