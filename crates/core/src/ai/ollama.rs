//! A local Ollama server.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{AiError, ChatModel, Reply};
use crate::Cancel;
use crate::config::AiConfig;
use crate::http;
use crate::text::sentence;

pub struct Ollama {
    url: String,
    model: String,
    context: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    pub name: String,
    pub label: String,
}

/// The address without a trailing slash; a bare host gets `http://`.
pub fn normalize_url(text: &str) -> Result<String, String> {
    let text = text.trim().trim_end_matches('/');
    let text = text.strip_suffix("/api").unwrap_or(text);
    let url = if text.contains("://") { text.to_owned() } else { format!("http://{text}") };
    if http::host(&url).is_none() || !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("This is not a valid Ollama address.".into());
    }
    Ok(url)
}

/// The installed models that can write text.
pub fn models(url: &str) -> Result<Vec<Model>, String> {
    #[derive(Deserialize)]
    struct List {
        models: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        name: String,
        #[serde(default)]
        size: u64,
        #[serde(default)]
        remote_host: String,
        #[serde(default)]
        capabilities: Vec<String>,
    }
    let url = normalize_url(url)?;
    let (status, body) =
        http::get(&format!("{url}/api/tags"), None).map_err(|error| format!("Ollama does not answer at {url}: {error}"))?;
    if status != 200 {
        return Err(format!("Ollama answered with status {status}."));
    }
    let list: List = serde_json::from_str(&body).map_err(|_| "This address does not belong to Ollama.".to_owned())?;
    let mut models: Vec<Model> = list
        .models
        .into_iter()
        .filter(|entry| entry.capabilities.is_empty() || entry.capabilities.iter().any(|c| c == "completion"))
        .map(|entry| {
            let place = if entry.remote_host.is_empty() {
                format!("{:.1} GB", entry.size as f64 / 1e9)
            } else {
                "not local: runs in Ollama's cloud".into()
            };
            Model { label: format!("{} ({place})", entry.name), name: entry.name }
        })
        .collect();
    models.sort_by_key(|model| model.name.to_lowercase());
    Ok(models)
}

impl Ollama {
    pub fn new(config: &AiConfig) -> Result<Self, String> {
        Ok(Self {
            url: normalize_url(&config.ollama_url)?,
            model: config.ollama_model.clone(),
            context: config.ollama_context.max(2048),
        })
    }

    fn body(&self, system: &str, user: &str, think: Option<bool>) -> Value {
        let mut body = json!({
            "model": self.model,
            "messages": [{ "role": "system", "content": system }, { "role": "user", "content": user }],
            "stream": true,
            "options": { "num_ctx": self.context, "temperature": 0.2 },
        });
        if let Some(think) = think {
            body["think"] = think.into();
        }
        body
    }

    fn request(&self, body: Value, cancel: &Cancel) -> Result<http::LineStream, AiError> {
        let url = format!("{}/api/chat", self.url);
        http::stream(
            move || http::agent().post(&url).send_json(&body).map_err(|error| error.to_string()),
            cancel,
            // Loading a big model and reading a long prompt can take a while.
            Duration::from_secs(900),
            Duration::from_secs(300),
        )
        .map_err(|error| match error {
            http::StreamError::Cancelled => AiError::Cancelled,
            http::StreamError::Connection(detail) => AiError::Failed(format!("Ollama does not answer at {}: {detail}", self.url)),
        })
    }
}

fn error_text(body: &str) -> Option<String> {
    serde_json::from_str::<Value>(body).ok()?.get("error")?.as_str().map(sentence)
}

impl ChatModel for Ollama {
    fn chat(&self, system: &str, user: &str, cancel: &Cancel, received: &mut dyn FnMut(usize)) -> Result<Reply, AiError> {
        // Reasoning first makes a summary many times slower without making it better. Models
        // and versions that do not know the switch get the request without it.
        let mut stream = self.request(self.body(system, user, Some(false)), cancel)?;
        if stream.status == 400 {
            let body = stream.rest()?;
            if !body.contains("think") {
                return Err(AiError::Failed(error_text(&body).unwrap_or_else(|| "Ollama refused the request.".into())));
            }
            stream = self.request(self.body(system, user, None), cancel)?;
        }
        if stream.status != 200 {
            let status = stream.status;
            let words = error_text(&stream.rest()?).unwrap_or_else(|| format!("Ollama answered with status {status}."));
            return Err(AiError::Failed(words));
        }
        let mut reply = Reply::default();
        while let Some(line) = stream.next_line()? {
            if line.trim().is_empty() {
                continue;
            }
            let event: Value =
                serde_json::from_str(&line).map_err(|_| AiError::Failed("Ollama sent an answer this app cannot read.".into()))?;
            if let Some(error) = event["error"].as_str() {
                return Err(AiError::Failed(sentence(error)));
            }
            reply.text += event["message"]["content"].as_str().unwrap_or_default();
            received(reply.text.len());
            if event["done"] == true {
                reply.truncated = event["done_reason"] == "length";
                return Ok(reply);
            }
        }
        Err(AiError::Failed("Ollama stopped before the answer was complete.".into()))
    }

    fn context(&self) -> usize {
        self.context as usize
    }

    fn origin(&self) -> String {
        format!("{} on Ollama", self.model)
    }
}
