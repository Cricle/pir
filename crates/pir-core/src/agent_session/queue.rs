use super::*;

/// Replace one queued message's images with model-normalized ones and append
/// the processing hints to its text (upstream `_normalizeQueuedMessageImages`,
/// `agent-session.ts:2481-2494`): a queued steer/follow-up is normalized at
/// DELIVERY, not at enqueue time, so it gets the same resize the idle prompt
/// path applies with the MODEL CURRENT AT DELIVERY (`#11738`).
///
/// Only a user-shaped message whose first block is text is touched; anything
/// else (custom projections, image-first content) is left verbatim, exactly
/// like upstream's early returns. `auto_resize` false keeps the images
/// untouched (upstream passes `autoResizeImages: settings`).
#[cfg(feature = "image-resize")]
fn normalize_queued_images(
    prompt: crate::agent::agent_loop::PromptMessage,
    auto_resize: bool,
    limits: Option<(u32, u32, usize, u8)>,
) -> crate::agent::agent_loop::PromptMessage {
    use pir_ai_types::{ContentBlock, ImageContent, TextContent, UserMessage};

    if !auto_resize {
        return prompt;
    }
    let (message, wire, persist) = (prompt.message, prompt.wire, prompt.persist);
    let pir_ai_types::Message::User(UserMessage { content, .. }) = &message else {
        return crate::agent::agent_loop::PromptMessage {
            message,
            wire,
            persist,
        };
    };
    let Some((ContentBlock::Text(first), rest)) = content.split_first() else {
        return crate::agent::agent_loop::PromptMessage {
            message,
            wire,
            persist,
        };
    };
    if !rest
        .iter()
        .any(|block| matches!(block, ContentBlock::Image(_)))
    {
        return crate::agent::agent_loop::PromptMessage {
            message,
            wire,
            persist,
        };
    }
    let (max_width, max_height, max_bytes, jpeg_quality) = limits.unwrap_or_else(|| {
        crate::coding_agent::tools::image::image_resize_limits_for_model(
            Option::<&pir_ai_types::Model>::None,
        )
    });
    let mut normalized = Vec::new();
    let mut hints: Vec<String> = Vec::new();
    for block in rest {
        match block {
            ContentBlock::Image(image) => {
                let Ok(bytes) =
                    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &image.data)
                else {
                    // Undecodable payloads keep the upstream failure text.
                    hints.push(
                        crate::coding_agent::tools::image::ProcessImageError::Convert
                            .message()
                            .to_string(),
                    );
                    continue;
                };
                match crate::coding_agent::tools::image::process_image(
                    &bytes,
                    &image.mime_type,
                    max_width,
                    max_height,
                    max_bytes,
                    jpeg_quality,
                ) {
                    Ok(processed) => {
                        normalized.push(ContentBlock::Image(ImageContent {
                            data: processed.data_base64,
                            mime_type: processed.mime_type,
                        }));
                        hints.extend(processed.hints);
                    }
                    Err(error) => hints.push(error.message().to_string()),
                }
            }
            block => normalized.push(block.clone()),
        }
    }
    let text = if hints.is_empty() {
        first.text.clone()
    } else {
        format!("{}\n\n{}", first.text, hints.join("\n"))
    };
    let mut content = vec![ContentBlock::Text(TextContent {
        text,
        text_signature: first.text_signature.clone(),
    })];
    content.extend(normalized);
    crate::agent::agent_loop::PromptMessage {
        message: pir_ai_types::Message::User(UserMessage {
            content,
            ..match message {
                pir_ai_types::Message::User(user) => user,
                _ => unreachable!("filtered above"),
            }
        }),
        wire,
        persist,
    }
}

/// Feature-off twin: image tools are not compiled in, so a queued message
/// travels verbatim (there is no resize path to apply).
#[cfg(not(feature = "image-resize"))]
fn normalize_queued_images(
    prompt: crate::agent::agent_loop::PromptMessage,
    _auto_resize: bool,
    _limits: Option<(u32, u32, usize, u8)>,
) -> crate::agent::agent_loop::PromptMessage {
    prompt
}

/// The resize limits of `model` for queued-image normalization (upstream
/// `_limitsModel()?.inputLimits?.images?.resize`), or `None` when the resize
/// half is not compiled in.
fn queued_image_limits(model: &pir_ai_types::Model) -> Option<(u32, u32, usize, u8)> {
    #[cfg(feature = "image-resize")]
    {
        Some(crate::coding_agent::tools::image::image_resize_limits_for_model(Some(model)))
    }
    #[cfg(not(feature = "image-resize"))]
    {
        let _ = model;
        None
    }
}

/// The delivery-time image normalization inputs a queue drain carries
/// (upstream `_normalizeQueuedMessageImages` reads the settings and the model
/// limits at delivery time): `auto_resize` is the live settings value, the
/// model handle is sampled per drain so a mid-run `/model` switch applies.
/// Cheap to clone (one bool + one Arc handle), so both drain closures hold it.
#[derive(Clone)]
pub struct QueuedImageDelivery {
    auto_resize: bool,
    model: Arc<RwLock<pir_ai_types::Model>>,
}

impl QueuedImageDelivery {
    pub(super) fn new(auto_resize: bool, model: Arc<RwLock<pir_ai_types::Model>>) -> Self {
        Self { auto_resize, model }
    }

    /// Normalize the images of every freshly drained queued message (upstream
    /// `_normalizeQueuedMessageImages` at the `message_start` of a user
    /// message from either queue).
    fn normalize(
        &self,
        delivered: Vec<crate::agent::agent_loop::PromptMessage>,
    ) -> Vec<crate::agent::agent_loop::PromptMessage> {
        if !self.auto_resize {
            return delivered;
        }
        // The model at DELIVERY time, so a `/model` switch during the run is
        // honored (upstream `_limitsModel()`).
        let model = self
            .model
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let limits = queued_image_limits(&model);
        delivered
            .into_iter()
            .map(|prompt| normalize_queued_images(prompt, true, limits))
            .collect()
    }

    /// Test seam: run the delivery normalization on `prompt` as one drain
    /// would, without a live inbox (the queue drain itself is covered by the
    /// session-level tests; this pins the `autoResize` gate and the hint
    /// append in isolation).
    #[doc(hidden)]
    #[cfg(feature = "image-resize")]
    pub fn normalize_for_tests(
        auto_resize: bool,
        limits: Option<(u32, u32, usize, u8)>,
        prompt: crate::agent::agent_loop::PromptMessage,
    ) -> crate::agent::agent_loop::PromptMessage {
        normalize_queued_images(prompt, auto_resize, limits)
    }
}

impl AgentSession {
    // ------------------------------------------------------------------
    // Queue modes (upstream steeringMode / followUpMode)
    // ------------------------------------------------------------------

    /// The live steering queue mode (upstream `session.steeringMode`).
    pub fn steering_mode(&self) -> SteeringMode {
        *self
            .steering_mode
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The live follow-up queue mode (upstream `session.followUpMode`).
    pub fn follow_up_mode(&self) -> FollowUpMode {
        *self
            .follow_up_mode
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Set the steering queue mode (upstream `setSteeringMode`). Applies from
    /// the next drain on, including inside a running prompt.
    pub fn set_steering_mode(&self, mode: SteeringMode) {
        *self
            .steering_mode
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
    }

    /// Set the follow-up queue mode (upstream `setFollowUpMode`).
    pub fn set_follow_up_mode(&self, mode: FollowUpMode) {
        *self
            .follow_up_mode
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
    }

    /// Drop every queued steering/follow-up message (upstream `clearQueue`)
    /// and report what was dropped (the message texts, the historical wire
    /// shape).
    pub async fn clear_queue(&self) -> ClearedQueue {
        let steering = self.steering_inbox.drain_all().await;
        let follow_up = self.follow_up_inbox.drain_all().await;
        let dropped = steering.len() + follow_up.len();
        if dropped > 0 {
            let _ =
                self.pending_messages
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                        Some(current.saturating_sub(dropped))
                    });
        }
        let steering: Vec<String> = steering
            .into_iter()
            .map(|prompt| prompt.text_content())
            .collect();
        let follow_up: Vec<String> = follow_up
            .into_iter()
            .map(|prompt| prompt.text_content())
            .collect();
        // Mirror + `queue_update`: the queues emptied (upstream
        // `_emitQueueUpdate` fires from `clearQueue` too).
        let snapshot = {
            let mut mirror = self
                .queue_mirror
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            mirror.steering.clear();
            mirror.follow_up.clear();
            (mirror.steering.clone(), mirror.follow_up.clone())
        };
        self.emit_session_event(SessionEvent::QueueUpdate {
            steering: snapshot.0,
            follow_up: snapshot.1,
            delivered_steering: Vec::new(),
            delivered_follow_up: Vec::new(),
        });
        ClearedQueue {
            steering,
            follow_up,
        }
    }

    /// Drop one still-queued steering or follow-up message whose text equals
    /// `text` (the per-message recall behind `phone_cancel_pending_message`).
    ///
    /// Consults the steering queue first, then the follow-up queue, and removes
    /// the FIRST match in each (the queue mirror keeps the same order). Keeps
    /// the pending counter, the mirror and the wire event in step with the
    /// removal, the same way [`Self::clear_queue`] does. `false` when nothing
    /// matched: the message was already delivered or never queued.
    pub async fn cancel_pending_message(&self, text: &str) -> bool {
        let removed_steer = self.steering_inbox.remove_text(text).await;
        let removed_follow_up = if removed_steer {
            false
        } else {
            self.follow_up_inbox.remove_text(text).await
        };
        if !removed_steer && !removed_follow_up {
            return false;
        }
        let _ = self
            .pending_messages
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                Some(current.saturating_sub(1))
            });
        let snapshot = {
            let mut mirror = self
                .queue_mirror
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if removed_steer {
                if let Some(index) = mirror.steering.iter().position(|queued| queued == text) {
                    mirror.steering.remove(index);
                }
            } else if let Some(index) = mirror.follow_up.iter().position(|queued| queued == text) {
                mirror.follow_up.remove(index);
            }
            (mirror.steering.clone(), mirror.follow_up.clone())
        };
        self.emit_session_event(SessionEvent::QueueUpdate {
            steering: snapshot.0,
            follow_up: snapshot.1,
            delivered_steering: Vec::new(),
            delivered_follow_up: Vec::new(),
        });
        true
    }
}

/// Account delivered messages against the pending counter
/// (`ctx.hasPendingMessages()` / `pendingMessageCount`).
fn account_delivered(pending: &AtomicUsize, delivered: usize) {
    if delivered > 0 {
        let _ = pending.try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
            Some(current.saturating_sub(delivered))
        });
    }
}

/// Drain the session's steering queue per the live `steeringMode` (upstream
/// `PendingMessageQueue.drain`): the mode is read at poll time, so a
/// mid-session change applies to the next turn. After the drain the queue
/// mirror is updated and a `queue_update` event is emitted (upstream
/// `_emitQueueUpdate` fires from the drain sites).
pub(super) fn steering_fn(
    inbox: Inbox,
    pending: Arc<AtomicUsize>,
    mode: Arc<RwLock<SteeringMode>>,
    mirror: Arc<Mutex<QueueMirror>>,
    events: Arc<notifications::SessionEventHandlers>,
    image_delivery: QueuedImageDelivery,
) -> FollowUpFn {
    Box::new(move || {
        let inbox = inbox.clone();
        let pending = Arc::clone(&pending);
        let mode = Arc::clone(&mode);
        let mirror = Arc::clone(&mirror);
        let events = Arc::clone(&events);
        let image_delivery = image_delivery.clone();
        Box::pin(async move {
            let mode = match *mode
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
            {
                SteeringMode::All => QueueMode::All,
                SteeringMode::OneAtATime => QueueMode::OneAtATime,
            };
            let delivered = inbox.drain(mode).await;
            let delivered = image_delivery.normalize(delivered);
            account_delivered(&pending, delivered.len());
            if delivered.is_empty() {
                // No change, no event (upstream _emitQueueUpdate fires on
                // the shift/push/clear sites only).
                return delivered;
            }
            let delivered_texts: Vec<String> = delivered
                .iter()
                .map(|prompt| prompt.text_content())
                .collect();
            let snapshot = {
                let mut mirror = mirror
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                QueueMirror::remove_delivered(&mut mirror.steering, &delivered_texts);
                (mirror.steering.clone(), mirror.follow_up.clone())
            };
            emit_session_event_to(
                &events,
                SessionEvent::QueueUpdate {
                    steering: snapshot.0,
                    follow_up: snapshot.1,
                    delivered_steering: delivered_texts,
                    delivered_follow_up: Vec::new(),
                },
            );
            delivered
        })
    })
}

/// Drain the session's follow-up queue per the live `followUpMode` (see
/// [`steering_fn`] for the `queue_update` semantics).
pub(super) fn follow_up_fn(
    inbox: Inbox,
    pending: Arc<AtomicUsize>,
    mode: Arc<RwLock<FollowUpMode>>,
    mirror: Arc<Mutex<QueueMirror>>,
    events: Arc<notifications::SessionEventHandlers>,
    image_delivery: QueuedImageDelivery,
) -> FollowUpFn {
    Box::new(move || {
        let inbox = inbox.clone();
        let pending = Arc::clone(&pending);
        let mode = Arc::clone(&mode);
        let mirror = Arc::clone(&mirror);
        let events = Arc::clone(&events);
        let image_delivery = image_delivery.clone();
        Box::pin(async move {
            let mode = match *mode
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
            {
                FollowUpMode::All => QueueMode::All,
                FollowUpMode::OneAtATime => QueueMode::OneAtATime,
            };
            let delivered = inbox.drain(mode).await;
            let delivered = image_delivery.normalize(delivered);
            account_delivered(&pending, delivered.len());
            if delivered.is_empty() {
                // No change, no event (upstream _emitQueueUpdate fires on
                // the shift/push/clear sites only).
                return delivered;
            }
            let delivered_texts: Vec<String> = delivered
                .iter()
                .map(|prompt| prompt.text_content())
                .collect();
            let snapshot = {
                let mut mirror = mirror
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                QueueMirror::remove_delivered(&mut mirror.follow_up, &delivered_texts);
                (mirror.steering.clone(), mirror.follow_up.clone())
            };
            emit_session_event_to(
                &events,
                SessionEvent::QueueUpdate {
                    steering: snapshot.0,
                    follow_up: snapshot.1,
                    delivered_steering: Vec::new(),
                    delivered_follow_up: delivered_texts,
                },
            );
            delivered
        })
    })
}

/// What a `clear_queue` call dropped (upstream `clearQueue` returns the
/// drained steering and follow-up message texts).
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ClearedQueue {
    pub steering: Vec<String>,
    #[serde(rename = "followUp")]
    pub follow_up: Vec<String>,
}

impl AgentSession {
    /// The storage sink for one queued CUSTOM message
    /// ([`agent_loop::PromptMessage::custom`]): append a custom-message entry
    /// (upstream `appendCustomMessageEntry`) and dispatch `entry_appended`,
    /// mirroring the starting-message sink
    /// (`prompt_loop::AgentSession::preamble_persist_fn`).
    ///
    /// `None` for a store-less (ephemeral) session: the loop keeps the
    /// projected message in the run's produced list, which is the in-memory
    /// transcript's only copy.
    pub(super) fn queued_custom_persist_fn(
        &self,
        custom: CustomRunMessage,
        wire: JsonValue,
    ) -> Option<agent_loop::PreamblePersistFn> {
        let session = self.session.clone()?;
        let plugins = self.plugins.clone();
        let session_events = Arc::clone(&self.session_events);
        let session_event_subscribers = self.has_session_event_subscribers();
        Some(Arc::new(move |_message: Message| {
            let session = Arc::clone(&session);
            let plugins = plugins.clone();
            let session_events = Arc::clone(&session_events);
            let custom = custom.clone();
            let wire = wire.clone();
            Box::pin(async move {
                let appended = tokio::task::spawn_blocking(move || -> crate::Result<String> {
                    let mut session = session.blocking_lock();
                    session.append_custom_message_entry(
                        &custom.custom_type,
                        custom.content,
                        custom.display,
                        custom.details,
                    )
                })
                .await
                .map_err(|error| {
                    anyhow::anyhow!("queued custom-message persistence task failed: {error}")
                })?;
                let entry_id = appended?;
                let entry_json = serde_json::json!({
                    "id": entry_id,
                    "message": wire,
                });
                if let Some(plugins) = &plugins {
                    if plugins.has_handlers("entry_appended") {
                        emit_plugin_event(
                            plugins,
                            "entry_appended",
                            serde_json::json!({
                                "type": "entry_appended",
                                "entry": entry_json.clone(),
                            }),
                        )
                        .await;
                    }
                }
                if session_event_subscribers {
                    emit_session_event_to(
                        &session_events,
                        SessionEvent::EntryAppended { entry: entry_json },
                    );
                }
                Ok(())
            })
        }))
    }
}
