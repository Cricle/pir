use super::*;

/// [`print_transport_hooks`] with the run's model, which the
/// `provider_stream_event` payload names per parsed event.
///
/// The per-chunk hook is fire-and-forget and bounded
/// ([`crate::agent_session::provider_stream_event_hook`]); it is installed
/// only when the unified host has a handler. Without a model the hook is
/// omitted, matching the historical print path (before/after only).
///
/// The payload hook uses the model gate rather than plain handler interest: a
/// host whose only `before_provider_request` handler is provably inert for
/// this model (the builtin `tool-repair` outside `anchorBleedModels`, with no
/// JS or other native handler) installs NO payload hook. That is what lets
/// the OpenAI adapter keep its streamed body path instead of materializing the
/// whole request as a `serde_json::Value` (the print-widen peak); when any
/// handler could run, the value path and the hook's order/merge behavior stay
/// exactly as before. Without a model the historical coarse
/// [`PluginHost::has_handlers`] gate is kept (`None` proves nothing inert).
pub fn print_transport_hooks_with_model(
    plugins: Option<&Arc<PluginHost>>,
    runtime: Option<&crate::extensions::ExtensionHandle>,
    model: Option<&pir_ai_types::Model>,
) -> pir_ai_types::ProviderStreamHooks {
    let Some(plugins) = plugins else {
        return extension_transport_hooks(runtime);
    };
    let mut hooks = pir_ai_types::ProviderStreamHooks::default();
    if plugins.has_active_handlers_for(
        "before_provider_request",
        model.map(|model| model.id.as_str()),
    ) {
        let plugins = Arc::clone(plugins);
        hooks.before_provider_request = Some(Arc::new(move |payload: serde_json::Value| {
            let plugins = Arc::clone(&plugins);
            Box::pin(async move {
                let mut event = serde_json::json!({
                    "type": "before_provider_request",
                    "payload": payload,
                });
                match plugins.emit("before_provider_request", &mut event).await {
                    Ok(outcome) => {
                        if outcome.result.is_null() {
                            payload
                        } else {
                            outcome.result
                        }
                    }
                    Err(error) => {
                        eprintln!("[ext] before_provider_request dispatch failed: {error}");
                        payload
                    }
                }
            })
        }));
    }
    if plugins.has_handlers("after_provider_response") {
        let plugins = Arc::clone(plugins);
        hooks.after_provider_response = Some(Arc::new(
            move |status: u16, headers: std::collections::BTreeMap<String, String>| {
                let plugins = Arc::clone(&plugins);
                Box::pin(async move {
                    let mut event = serde_json::json!({
                        "type": "after_provider_response",
                        "status": status,
                        "headers": headers,
                    });
                    if let Err(error) = plugins.emit("after_provider_response", &mut event).await {
                        eprintln!("[ext] after_provider_response dispatch failed: {error}");
                    }
                })
            },
        ));
    }
    if plugins.has_handlers("before_provider_headers") {
        let plugins = Arc::clone(plugins);
        hooks.before_provider_headers =
            Some(Arc::new(move |headers: pir_ai_types::ProviderHeaders| {
                let plugins = Arc::clone(&plugins);
                Box::pin(async move {
                    let original = headers.clone();
                    let mut event = serde_json::json!({
                        "type": "before_provider_headers",
                        "headers": headers,
                    });
                    if let Err(error) = plugins.emit("before_provider_headers", &mut event).await {
                        eprintln!("[ext] before_provider_headers dispatch failed: {error}");
                        return original;
                    }
                    let Some(updated) = event.get("headers").and_then(serde_json::Value::as_object)
                    else {
                        return original;
                    };
                    let mut merged = pir_ai_types::ProviderHeaders::new();
                    for (name, value) in updated {
                        if let Some(value) = value.as_str() {
                            pir_ai_types::insert_header(&mut merged, name, value.to_owned());
                        }
                    }
                    merged
                })
            }));
    }
    if let Some(model) = model {
        if plugins.has_handlers("provider_stream_event") {
            hooks.on_provider_stream_event = Some(
                crate::agent_session::provider_stream_event_hook(plugins, model),
            );
        }
    }
    hooks
}
