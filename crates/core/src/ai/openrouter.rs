//! OpenRouter, with a choice of the provider behind it and of zero data retention.
//!
//! Zero data retention is a promise to the user: with the switch on, every request carries
//! `provider.zdr = true`, and a request that finds no such endpoint fails. Nothing here
//! ever repeats a request without it.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{AiError, ChatModel, Reply};
use crate::Cancel;
use crate::config::AiConfig;
use crate::http;
use crate::sse::Parser;
use crate::text::sentence;

pub struct OpenRouter {
    url: String,
    key: String,
    model: String,
    context: u32,
    upstream: String,
    zdr: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    pub id: String,
    pub label: String,
    pub context: u32,
}

/// A provider that serves a model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstream {
    pub slug: String,
    pub label: String,
    pub zdr: bool,
}

/// Models and providers with a zero data retention policy: model id to provider slugs.
pub type ZdrList = BTreeMap<String, HashSet<String>>;

fn check_url(url: &str) -> Result<String, String> {
    let url = url.trim_end_matches('/');
    if url.starts_with("https://") || http::is_loopback(url) {
        Ok(url.into())
    } else {
        Err("The OpenRouter address must use https.".into())
    }
}

fn fetch<T: serde::de::DeserializeOwned>(url: &str) -> Result<T, String> {
    #[derive(Deserialize)]
    struct Envelope<T> {
        data: T,
    }
    let (status, body) = http::get(url, None).map_err(|error| format!("OpenRouter does not answer: {error}"))?;
    if status != 200 {
        return Err(failure(status, &body));
    }
    serde_json::from_str::<Envelope<T>>(&body)
        .map(|envelope| envelope.data)
        .map_err(|_| "OpenRouter sent a list this app cannot read.".into())
}

#[derive(Deserialize)]
struct Pricing {
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    completion: String,
}

impl Pricing {
    /// Dollars per million tokens, in and out.
    fn text(&self) -> String {
        let million = |price: &str| price.parse::<f64>().ok().filter(|p| *p >= 0.0).map(|p| p * 1e6);
        match (million(&self.prompt), million(&self.completion)) {
            (Some(a), Some(b)) if a == 0.0 && b == 0.0 => "free".into(),
            (Some(a), Some(b)) => format!("${a:.2} in, ${b:.2} out per million tokens"),
            _ => "price varies".into(),
        }
    }
}

/// Every model that writes text.
pub fn models(url: &str) -> Result<Vec<Model>, String> {
    #[derive(Deserialize)]
    struct Entry {
        id: String,
        name: String,
        #[serde(default)]
        context_length: Option<u32>,
        pricing: Pricing,
        #[serde(default)]
        architecture: Architecture,
    }
    #[derive(Deserialize, Default)]
    struct Architecture {
        #[serde(default)]
        output_modalities: Vec<String>,
    }
    let entries: Vec<Entry> = fetch(&format!("{}/models", check_url(url)?))?;
    let mut models: Vec<Model> = entries
        .into_iter()
        .filter(|entry| {
            let kinds = &entry.architecture.output_modalities;
            kinds.is_empty() || kinds.iter().any(|kind| kind == "text")
        })
        .map(|entry| Model {
            label: format!("{} ({})", entry.name, entry.pricing.text()),
            id: entry.id,
            context: entry.context_length.unwrap_or(32_768),
        })
        .collect();
    models.sort_by_key(|model| model.label.to_lowercase());
    Ok(models)
}

/// Which endpoints keep no data, according to OpenRouter.
pub fn zdr_list(url: &str) -> Result<ZdrList, String> {
    #[derive(Deserialize)]
    struct Entry {
        model_id: String,
        tag: String,
    }
    let entries: Vec<Entry> = fetch(&format!("{}/endpoints/zdr", check_url(url)?))?;
    let mut list = ZdrList::new();
    for entry in entries {
        list.entry(entry.model_id).or_default().insert(entry.tag);
    }
    Ok(list)
}

/// The providers that serve a model.
pub fn upstreams(url: &str, model: &str, zdr: &ZdrList) -> Result<Vec<Upstream>, String> {
    #[derive(Deserialize)]
    struct Details {
        endpoints: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        tag: String,
        provider_name: String,
        pricing: Pricing,
    }
    if model.chars().any(|c| !(c.is_ascii_alphanumeric() || "/-._:~".contains(c))) || model.contains("..") {
        return Err("This is not a valid model name.".into());
    }
    let details: Details = fetch(&format!("{}/models/{model}/endpoints", check_url(url)?))?;
    let mut seen = HashSet::new();
    let mut upstreams: Vec<Upstream> = details
        .endpoints
        .into_iter()
        .filter(|entry| seen.insert(entry.tag.clone()))
        .map(|entry| {
            let zdr = zdr.get(model).is_some_and(|tags| tags.contains(&entry.tag));
            let variant = entry.tag.split_once('/').map(|(_, variant)| format!(" {variant}")).unwrap_or_default();
            let policy = if zdr { ", keeps no data" } else { "" };
            Upstream {
                label: format!("{}{variant} ({}{policy})", entry.provider_name, entry.pricing.text()),
                slug: entry.tag,
                zdr,
            }
        })
        .collect();
    upstreams.sort_by_key(|upstream| upstream.label.to_lowercase());
    Ok(upstreams)
}

/// Checks the key without using any credit.
pub fn check_key(url: &str, key: &str) -> Result<(), String> {
    let (status, body) = http::get(&format!("{}/key", check_url(url)?), Some(key))
        .map_err(|error| format!("OpenRouter does not answer: {error}"))?;
    if status == 200 { Ok(()) } else { Err(failure(status, &body)) }
}

fn error_words(error: &Value) -> String {
    let message = error["message"].as_str().map_or_else(|| "OpenRouter reported an error.".into(), sentence);
    // "Provider returned error" says nothing; the provider's own words do.
    let raw = &error["metadata"]["raw"];
    let raw = match raw {
        Value::String(text) => {
            let inner = serde_json::from_str::<Value>(text).ok();
            let inner = inner.as_ref().and_then(|value| value["error"]["message"].as_str().or(value["message"].as_str()));
            inner.unwrap_or(text).to_owned()
        }
        _ => String::new(),
    };
    let raw: String = raw.chars().take(300).collect();
    if raw.is_empty() { message } else { format!("{message} {}", sentence(&raw)) }
}

fn failure(status: u16, body: &str) -> String {
    let words = serde_json::from_str::<Value>(body).ok().filter(|v| v["error"].is_object()).map(|v| error_words(&v["error"]));
    match (status, words) {
        (401, words) => format!("OpenRouter did not accept the API key. {}", words.unwrap_or_default()).trim().to_owned(),
        (_, Some(words)) => format!("OpenRouter: {words}"),
        (_, None) => format!("OpenRouter answered with status {status}."),
    }
}

impl OpenRouter {
    pub fn new(config: &AiConfig, key: String) -> Result<Self, String> {
        Ok(Self {
            url: check_url(&config.openrouter_url)?,
            key,
            model: config.openrouter_model.clone(),
            // Beyond this a single request gets slow and expensive to repeat.
            context: config.openrouter_context.clamp(4096, 200_000),
            upstream: config.openrouter_upstream.clone(),
            zdr: config.openrouter_zdr,
        })
    }

    fn body(&self, system: &str, user: &str) -> Value {
        let mut body = json!({
            "model": self.model,
            "messages": [{ "role": "system", "content": system }, { "role": "user", "content": user }],
            "stream": true,
        });
        let mut provider = serde_json::Map::new();
        if !self.upstream.is_empty() {
            provider.insert("only".into(), json!([self.upstream]));
            provider.insert("allow_fallbacks".into(), false.into());
        }
        if self.zdr {
            provider.insert("zdr".into(), true.into());
        }
        if !provider.is_empty() {
            body["provider"] = provider.into();
        }
        body
    }

    /// Adds why a request may have found no endpoint.
    fn explain(&self, status: u16, text: String) -> AiError {
        let mut text = text;
        if self.zdr && matches!(status, 404 | 503) {
            text += " Zero data retention is on, so only endpoints that keep no data may be used, and the transcript was \
not sent anywhere else. Choose another model or provider in the settings.";
        } else if !self.upstream.is_empty() && matches!(status, 404 | 503) {
            text += &format!(" Only the provider {} is allowed in the settings.", self.upstream);
        }
        AiError::Failed(text)
    }
}

impl ChatModel for OpenRouter {
    fn chat(&self, system: &str, user: &str, cancel: &Cancel, received: &mut dyn FnMut(usize)) -> Result<Reply, AiError> {
        let body = self.body(system, user);
        let request =
            http::agent().post(format!("{}/chat/completions", self.url)).header("Authorization", format!("Bearer {}", self.key));
        let mut stream = http::stream(
            move || request.send_json(&body).map_err(|error| error.to_string()),
            cancel,
            Duration::from_secs(180),
            Duration::from_secs(120),
        )
        .map_err(|error| match error {
            http::StreamError::Cancelled => AiError::Cancelled,
            http::StreamError::Connection(detail) => AiError::Failed(format!("OpenRouter does not answer: {detail}")),
        })?;
        if stream.status != 200 {
            let status = stream.status;
            return Err(self.explain(status, failure(status, &stream.rest()?)));
        }
        let mut reply = Reply::default();
        let mut parser = Parser::default();
        let mut finished = false;
        let mut plain = String::new();
        loop {
            let line = stream.next_line()?;
            if let Some(line) = &line
                && line.starts_with('{')
            {
                plain = line.clone();
            }
            if let Some(event) = parser.feed(line.as_deref().unwrap_or_default()) {
                if event.data == "[DONE]" {
                    break;
                }
                let chunk: Value = serde_json::from_str(&event.data)
                    .map_err(|_| AiError::Failed("OpenRouter sent an answer this app cannot read.".into()))?;
                if chunk["error"].is_object() {
                    let status = chunk["error"]["code"].as_u64().and_then(|code| u16::try_from(code).ok()).unwrap_or(500);
                    return Err(self.explain(status, format!("OpenRouter: {}", error_words(&chunk["error"]))));
                }
                if let Some(name) = chunk["provider"].as_str() {
                    reply.served_by = Some(name.into());
                }
                let choice = &chunk["choices"][0];
                reply.text += choice["delta"]["content"].as_str().unwrap_or_default();
                received(reply.text.len());
                match choice["finish_reason"].as_str() {
                    Some("length") => (finished, reply.truncated) = (true, true),
                    Some("content_filter") => {
                        return Err(AiError::Failed("The provider's content filter stopped the answer.".into()));
                    }
                    Some(_) => finished = true,
                    None => {}
                }
            }
            if line.is_none() {
                break;
            }
        }
        if !finished {
            // A failure can also arrive as plain JSON with status 200.
            let error = serde_json::from_str::<Value>(&plain).unwrap_or_default();
            return Err(if error["error"].is_object() {
                let status = error["error"]["code"].as_u64().and_then(|code| u16::try_from(code).ok()).unwrap_or(500);
                self.explain(status, format!("OpenRouter: {}", error_words(&error["error"])))
            } else {
                AiError::Failed("The connection to OpenRouter ended before the answer was complete.".into())
            });
        }
        Ok(reply)
    }

    fn context(&self) -> usize {
        self.context as usize
    }

    fn origin(&self) -> String {
        format!("{} on OpenRouter{}", self.model, if self.zdr { " with zero data retention" } else { "" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(upstream: &str, zdr: bool) -> OpenRouter {
        let config = AiConfig {
            openrouter_model: "a/b".into(),
            openrouter_upstream: upstream.into(),
            openrouter_zdr: zdr,
            ..AiConfig::default()
        };
        OpenRouter::new(&config, "k".into()).unwrap()
    }

    #[test]
    fn routing_is_only_sent_when_chosen() {
        assert!(client("", false).body("s", "u").get("provider").is_none());
        assert_eq!(client("", true).body("s", "u")["provider"], json!({ "zdr": true }));
        assert_eq!(
            client("azure", true).body("s", "u")["provider"],
            json!({ "only": ["azure"], "allow_fallbacks": false, "zdr": true })
        );
    }

    #[test]
    fn the_provider_s_own_words_are_shown() {
        let body = r#"{"error":{"code":400,"message":"Provider returned error","metadata":{"raw":"{\"error\":{\"message\":\"too long\"}}"}}}"#;
        assert_eq!(failure(400, body), "OpenRouter: Provider returned error. Too long.");
    }

    #[test]
    fn keys_are_never_sent_unencrypted() {
        assert!(check_url("http://openrouter.ai/api/v1").is_err());
    }
}
