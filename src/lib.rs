use plugin_toolkit::anyhow::{anyhow, bail, Context, Result};
use plugin_toolkit::contract::config::OrcaEnv;
use plugin_toolkit::contract::model_backend::{
    CatalogQuery, ChatReply, ChatStop, ModelBackendProvider, ModelOffer, PromptMessage,
    PromptRequest, TaskKind,
};
use plugin_toolkit::contract::BoxFuture;
use plugin_toolkit::contract::ToolCall;
use plugin_toolkit::http::Client;
use plugin_toolkit::instances::{instances, InstanceConfig};
use plugin_toolkit::json::JsonRpcValue;
use plugin_toolkit::prelude::orca;
use plugin_toolkit::serde_json::{self, json};
use plugin_toolkit::service::{Runtime, ServiceBackend, ServiceCapability};
use plugin_toolkit::tool_manifest::minimal_ctx;

pub const NAME: &str = "lmstudio";

#[orca::object]
pub struct LmstudioInstance {
    pub base_url: String,
}

impl InstanceConfig for LmstudioInstance {
    const PLUGIN: &'static str = NAME;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Lmstudio;

impl ServiceBackend for Lmstudio {
    fn provider(&self) -> &str {
        NAME
    }

    fn runtimes(&self) -> Vec<Runtime> {
        Vec::new()
    }

    fn capabilities(&self) -> Vec<ServiceCapability> {
        vec![
            ServiceCapability::Backup,
            ServiceCapability::Restore,
            ServiceCapability::Configure,
            ServiceCapability::Status,
        ]
    }

    fn default_port(&self) -> u16 {
        1234
    }

    fn data_paths(&self) -> Vec<String> {
        vec!["/config".to_owned()]
    }
}

#[orca::object(deserialize_only, no_schema, no_clone, rename_all = "snake_case")]
struct ModelList {
    #[orca(default)]
    data: Vec<ModelEntry>,
}

#[orca::object(deserialize_only, no_schema, no_clone, rename_all = "snake_case")]
struct ModelEntry {
    id: String,
}

#[orca::object(deserialize_only, no_schema, no_clone, rename_all = "snake_case")]
struct Completion {
    #[orca(default)]
    choices: Vec<Choice>,
    #[orca(default)]
    usage: Usage,
}

#[orca::object(deserialize_only, no_schema, no_clone, rename_all = "snake_case")]
struct Choice {
    message: Message,
    #[orca(default)]
    finish_reason: Option<String>,
}

#[orca::object(deserialize_only, no_schema, no_clone, rename_all = "snake_case")]
struct Message {
    #[orca(default)]
    content: Option<String>,
    #[orca(default)]
    tool_calls: Vec<WireToolCall>,
}

#[orca::object(deserialize_only, no_schema, no_clone, rename_all = "snake_case")]
struct WireToolCall {
    id: String,
    function: WireFunction,
}

#[orca::object(deserialize_only, no_schema, no_clone, rename_all = "snake_case")]
struct WireFunction {
    name: String,
    #[orca(default)]
    arguments: String,
}

#[orca::object(
    deserialize_only,
    no_schema,
    no_clone,
    default,
    rename_all = "snake_case"
)]
struct Usage {
    #[orca(default)]
    prompt_tokens: u32,
    #[orca(default)]
    completion_tokens: u32,
}

fn base_url() -> Result<String> {
    let mut ctx = minimal_ctx(OrcaEnv::default());
    ctx.set_plugin_principal(NAME);
    instances::<LmstudioInstance>(&ctx)?
        .into_iter()
        .filter(|i| i.enabled)
        .min_by(|a, b| a.name.cmp(&b.name))
        .map(|i| i.config.base_url.trim_end_matches('/').to_owned())
        .ok_or_else(|| anyhow!("no enabled lmstudio instance"))
}

fn wire_messages(request: &PromptRequest) -> Vec<JsonRpcValue> {
    let mut out = vec![json!({"role": "system", "content": request.system})];
    for message in &request.messages {
        match message {
            PromptMessage::User { content } => {
                out.push(json!({"role": "user", "content": content}))
            }
            PromptMessage::Assistant { text, tool_calls } => {
                let calls: Vec<JsonRpcValue> = tool_calls
                    .iter()
                    .map(|c| {
                        json!({
                            "id": c.id,
                            "type": "function",
                            "function": {"name": c.name, "arguments": c.input.to_string()},
                        })
                    })
                    .collect();
                out.push(json!({"role": "assistant", "content": text, "tool_calls": calls}));
            }
            PromptMessage::ToolResults { results } => out.extend(results.iter().map(
                |r| json!({"role": "tool", "tool_call_id": r.tool_use_id, "content": r.content}),
            )),
        }
    }
    out
}

fn wire_request(request: &PromptRequest) -> JsonRpcValue {
    let mut body = json!({
        "model": request.model,
        "messages": wire_messages(request),
        "stream": false,
    });
    if !request.tools.is_empty() {
        body["tools"] = request
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {"name": t.name, "description": t.description, "parameters": t.input_schema},
                })
            })
            .collect();
    }
    body
}

fn reply(completion: Completion) -> Result<ChatReply> {
    let choice = completion
        .choices
        .into_iter()
        .next()
        .context("LM Studio returned no choices")?;
    let tool_calls = choice
        .message
        .tool_calls
        .into_iter()
        .map(|c| ToolCall {
            id: c.id,
            name: c.function.name,
            input: serde_json::from_str(&c.function.arguments).unwrap_or(JsonRpcValue::Null),
        })
        .collect::<Vec<_>>();
    let stop = match choice.finish_reason.as_deref() {
        Some("length") => ChatStop::MaxTokens,
        _ if !tool_calls.is_empty() => ChatStop::ToolUse,
        _ => ChatStop::EndTurn,
    };
    Ok(ChatReply {
        text: choice.message.content.unwrap_or_default(),
        tool_calls,
        input_tokens: completion.usage.prompt_tokens,
        output_tokens: completion.usage.completion_tokens,
        stop,
    })
}

fn offer(id: String) -> ModelOffer {
    ModelOffer {
        id,
        supports_tools: true,
        is_reasoning: false,
        context_window: 8192,
        preferred_tasks: vec![TaskKind::Chat],
        rank: 5,
    }
}

async fn catalog_at(base: &str) -> Result<Vec<ModelOffer>> {
    let response = Client::new()
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .context("failed to connect to LM Studio")?;
    let list: ModelList = response.json()?;
    Ok(list.data.into_iter().map(|m| offer(m.id)).collect())
}

async fn chat_at(base: &str, request: &PromptRequest) -> Result<ChatReply> {
    let response = Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(wire_request(request))
        .send()
        .await
        .context("failed to connect to LM Studio")?;
    if !(200..300).contains(&response.status) {
        bail!("LM Studio error: {}", response.text());
    }
    reply(response.json()?)
}

impl ModelBackendProvider for Lmstudio {
    fn name(&self) -> &str {
        NAME
    }

    fn catalog(&self, _query: CatalogQuery) -> BoxFuture<'_, Result<Vec<ModelOffer>>> {
        Box::pin(async move { catalog_at(&base_url()?).await })
    }

    fn chat(&self, request: PromptRequest) -> BoxFuture<'_, Result<ChatReply>> {
        Box::pin(async move { chat_at(&base_url()?, &request).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_toolkit::contract::ToolResult;

    fn completion(body: JsonRpcValue) -> Completion {
        serde_json::from_value(body).unwrap()
    }

    #[test]
    fn maps_text_reply() {
        let r = reply(completion(json!({
            "choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 1},
        })))
        .unwrap();
        assert_eq!(r.text, "hi");
        assert_eq!(r.stop, ChatStop::EndTurn);
        assert_eq!((r.input_tokens, r.output_tokens), (3, 1));
    }

    #[test]
    fn maps_tool_calls() {
        let r = reply(completion(json!({
            "choices": [{"message": {"tool_calls": [{"id": "t1", "function": {"name": "f", "arguments": "{\"a\":1}"}}]}, "finish_reason": "tool_calls"}],
        })))
        .unwrap();
        assert_eq!(r.stop, ChatStop::ToolUse);
        assert_eq!(r.tool_calls[0].input, json!({"a": 1}));
    }

    #[test]
    fn wires_tool_results_as_tool_messages() {
        let request = PromptRequest {
            model: "m".into(),
            api_key: None,
            system: "s".into(),
            messages: vec![PromptMessage::ToolResults {
                results: vec![ToolResult {
                    tool_use_id: "t1".into(),
                    content: "ok".into(),
                    is_error: false,
                }],
            }],
            tools: vec![],
        };
        let body = wire_request(&request);
        assert_eq!(body["messages"][1]["role"], "tool");
        assert!(body.get("tools").is_none());
    }
}
