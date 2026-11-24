//! The muse preset.

use super::{Compat, Preset, Route, Wire};
use crate::catalog::Entry;

/// The endpoint: the Responses wire, which refuses `reasoning.effort` `none`
/// and `tool_choice` `none` on every Muse model, so off is `minimal`.
pub const ROUTE: Route = Route {
    name: "responses",
    wire: Wire::OpenAiResponses,
    base_url: "https://api.meta.ai/v1",
    compat: Compat {
        reasoning_off: Some("minimal"),
        tool_choice_none: false,
        ..Compat::DEFAULT
    },
    ..Route::DEFAULT
};

pub const PRESET: Preset = Preset {
    name: "muse",
    routes: &[ROUTE],
    api_key_env: "META_API_KEY",
    // Pay-as-you-go bills tokens, so the catalogue fills prices too.
    models_dev: super::ModelsDev {
        id: Some("meta"),
        prices: true,
    },
    read_list,
    ..Preset::DEFAULT
};

/// Reads the OpenAI model list, keeping only the Muse chat models.
pub fn read_list(body: &[u8]) -> Result<Vec<Entry>, serde_json::Error> {
    let mut entries = crate::catalog::list::read(body)?;
    entries.retain(|entry| chats(&entry.id));
    Ok(entries)
}

/// Whether `id` is a Muse chat model: the image, voice and asset generators
/// are not, and neither is any model of another family in the same list.
fn chats(id: &str) -> bool {
    id.starts_with("muse-") && !id.contains("-image-") && !id.contains("-voice-")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers;

    #[test]
    fn muse_preset_is_in_every_preset() {
        let preset = providers::get("muse").expect("the muse preset");
        assert!(providers::ALL.iter().any(|one| one.name == PRESET.name));
        assert_eq!(preset.default_route().base_url, ROUTE.base_url);
        assert_eq!(preset.default_route().wire, Wire::OpenAiResponses);
        assert_eq!(preset.default_route().name, "responses");
        assert_eq!(preset.default_route().compat.reasoning_off, Some("minimal"));
        assert_eq!(preset.api_key_env, "META_API_KEY");
        assert_eq!(preset.models_dev.id, Some("meta"));
        assert!(preset.models_dev.prices, "a pay-as-you-go key bills tokens");
        assert_eq!(preset.models_path, "/models");
    }

    /// The list holds image, voice and asset generators, and a model of
    /// another family, none of which take a request.
    #[test]
    fn muse_list_keeps_the_chat_models_only() {
        let body = br#"{"object":"list","data":[
            {"id":"muse-wonder-1.0","object":"model","created":1,"owned_by":"meta"},
            {"id":"muse-ember-1.0","object":"model","created":1,"owned_by":"meta"},
            {"id":"muse-spark-1.3","object":"model","created":1,"owned_by":"meta"},
            {"id":"muse-spark-1.2","object":"model","created":1,"owned_by":"meta"},
            {"id":"muse-spark-1.3-contributor","object":"model","created":1,"owned_by":"meta"},
            {"id":"muse-spark-1.2-contributor","object":"model","created":1,"owned_by":"meta"},
            {"id":"muse-wonder-1.0-contributor","object":"model","created":1,"owned_by":"meta"},
            {"id":"muse-voice-transcribe-1.0","object":"model","created":1,"owned_by":"meta"},
            {"id":"sam-3.1","object":"model","created":1,"owned_by":"meta"},
            {"id":"assetgen-nano-1.0","object":"model","created":1,"owned_by":"meta"},
            {"id":"assetgen-pro-1.0","object":"model","created":1,"owned_by":"meta"},
            {"id":"muse-image-1.0","object":"model","created":1,"owned_by":"meta"}
        ]}"#;
        let entries = read_list(body).expect("the list parses");
        let ids: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "muse-wonder-1.0",
                "muse-ember-1.0",
                "muse-spark-1.3",
                "muse-spark-1.2",
                "muse-spark-1.3-contributor",
                "muse-spark-1.2-contributor",
                "muse-wonder-1.0-contributor"
            ]
        );
    }

    #[test]
    fn muse_head_sends_minimal_for_off_and_the_summary_when_it_thinks() {
        let head = |level| {
            let builder = crate::openai::responses::request::RequestBuilder::with_compat(
                "muse-spark-1.3",
                1024,
                None,
                Some(level),
                None,
                &[],
                ROUTE.compat,
            );
            std::str::from_utf8(builder.head()).unwrap().to_string()
        };
        let off = head("off");
        assert!(off.contains(r#""reasoning":{"effort":"minimal"}"#), "{off}");
        assert!(!off.contains("reasoning.encrypted_content"), "{off}");
        let high = head("high");
        assert!(
            high.contains(r#""include":["reasoning.encrypted_content"]"#),
            "{high}"
        );
        assert!(
            high.contains(r#""reasoning":{"effort":"high","summary":"auto"}"#),
            "{high}"
        );
    }

    /// Muse refuses `tool_choice` `none`, so a forced last turn leaves the
    /// field out and the loop's own ban holds.
    #[test]
    fn muse_sends_no_tool_choice_none() {
        let tools = vec![crate::types::ToolSpec {
            name: "read".into(),
            description: "Read a file.".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }];
        let history = [crate::types::Message::user("hi")];
        let request = crate::Request {
            model: "muse-spark-1.3",
            max_tokens: 128,
            system: None,
            tools: &tools,
            tool_choice: crate::ToolChoice::Off,
            messages: &history,
            images: true,
            reasoning: None,
            cache_key: None,
        };
        let body = crate::openai::responses::OpenAiResponses::new("k", "http://localhost")
            .with_compat(ROUTE.compat)
            .request_body(&request)
            .expect("the body builds");
        let body = std::str::from_utf8(&body).unwrap();
        assert!(!body.contains("tool_choice"), "{body}");
        assert!(body.contains(r#""name":"read""#), "the tools stay: {body}");
    }
}
