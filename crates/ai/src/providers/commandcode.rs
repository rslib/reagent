//! The commandcode preset.

use super::{Compat, Models, Preset, Route, Wire};

/// The provider API refuses a request without a session id (400
/// `session_id_required`) from 2026-12-23, and the id keeps the prompt cache.
const SESSION: Option<&str> = Some("commandcode-session-id");

/// The endpoint for every other model; it serves the Responses API too.
const CHAT: Route = Route {
    base_url: "https://api.commandcode.ai/provider/v1",
    compat: Compat {
        reasoning_off: Some("off"),
        session_header: SESSION,
        ..Compat::DEFAULT
    },
    ..Route::DEFAULT
};

pub const PRESET: Preset = Preset {
    name: "commandcode",
    // Claude models answer on the Messages endpoint only; chat refuses them.
    routes: &[
        Route {
            name: "messages",
            models: Models::Prefix("claude-"),
            wire: Wire::Anthropic,
            base_url: "https://api.commandcode.ai/provider",
            compat: Compat {
                session_header: SESSION,
                ..Compat::DEFAULT
            },
            ..Route::DEFAULT
        },
        CHAT,
        Route {
            name: "responses",
            wire: Wire::OpenAiResponses,
            ..CHAT
        },
    ],
    api_key_env: "COMMANDCODE_API_KEY",
    ..Preset::DEFAULT
};
