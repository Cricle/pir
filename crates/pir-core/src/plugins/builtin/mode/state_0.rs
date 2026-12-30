use super::*;

/// Pending approvals one mode may hold. At the cap a NEW request is refused
/// with an actionable block reason; a pending record is never evicted to make
/// room (the model would wait forever for a decision that no longer exists).
const MAX_PENDING_APPROVALS: usize = 64;

/// Total approval records kept in memory. The journal remains the full
/// history; this only bounds the live vector, and trimming drops the oldest
/// TERMINAL records first, never a pending one.
const MAX_APPROVAL_RECORDS: usize = 256;

/// The atomic outcome of asking for an approval.
///
/// The pending cap is checked inside the same `approvals` write lock that
/// inserts (or reopens) the record, so concurrent nested/codemode dispatches
/// cannot both pass a check-then-act race and exceed
/// [`MAX_PENDING_APPROVALS`].
pub(crate) enum ApprovalRequestOutcome {
    Accepted {
        id: String,
        created: bool,
    },
    /// The queue is full; nothing was inserted and no existing record was
    /// modified. The caller builds the actionable block reason.
    QueueFull,
}

/// Trim terminal approval history down to [`MAX_APPROVAL_RECORDS`].
///
/// Pending records are always kept: they are live decisions the user still
/// owes. Only when the vector is over the cap are the oldest terminal
/// (approved/denied/expired) records dropped.
fn trim_approval_history(approvals: &mut Vec<ApprovalRecord>) {
    if approvals.len() <= MAX_APPROVAL_RECORDS {
        return;
    }
    let mut excess = approvals.len() - MAX_APPROVAL_RECORDS;
    approvals.retain(|record| {
        if excess > 0 && !record.is_pending() {
            excess -= 1;
            false
        } else {
            true
        }
    });
}

impl ModeState {
    pub(crate) fn new() -> Self {
        Self {
            mode: RwLock::new(ModeId::normal()),
            mode_definitions: RwLock::new(std::collections::BTreeMap::new()),
            phase: AtomicU8::new(Phase::Idle as u8),
            context: RwLock::new(None),
            session_id: RwLock::new(None),
            session_path: RwLock::new(None),
            worker_generation: AtomicU32::new(0),
            last_worker_call_id: RwLock::new(None),
            last_reviewer_call_id: RwLock::new(None),
            gate_nudges: AtomicU32::new(0),
            unverified_counted: AtomicBool::new(true),
            review_passed_generation: RwLock::new(None),
            settings: RwLock::new(ModeSettings::default()),
            approvals: RwLock::new(Vec::new()),
            allow_next_worker_ids: RwLock::new(HashSet::new()),
            submitted_plan: RwLock::new(None),
            plan_submit_seen: AtomicBool::new(false),
            plan_prose_nudges: AtomicU32::new(0),
            evidence: RwLock::new(None),
            restored_judge_agent: RwLock::new(None),
            judge_pass_replayed: AtomicBool::new(false),
            active_contract: RwLock::new(None),
            verification_passed_id: RwLock::new(None),
            verified_call: RwLock::new(None),
            band_snapshot: Arc::new(RwLock::new(panel::ForemanSnapshot::default())),
            band_registered: AtomicBool::new(false),
            pending_transition: RwLock::new(None),
            declared_checks: RwLock::new(Vec::new()),
            check_source: RwLock::new(CheckSource::None),
            chosen_lane: RwLock::new(None),
            user_chose_mode: AtomicBool::new(false),
            todo_progress: RwLock::new(None),
            running_tool: RwLock::new(None),
            workers: RwLock::new(Vec::new()),
            main_usage: RwLock::new(journal::MainUsage::default()),
            last_report: RwLock::new(None),
            last_report_line: RwLock::new(None),
            report_generation: RwLock::new(None),
            plan_cache: RwLock::new(None),
            journal: RwLock::new(None),
        }
    }

    pub(crate) fn mode(&self) -> ModeId {
        self.mode
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set_mode(&self, mode: ModeId) {
        let changed = {
            let mut guard = self
                .mode
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *guard == mode {
                false
            } else {
                *guard = mode;
                true
            }
        };
        if changed {
            // The band names the mode, and a foreman↔plan switch keeps the
            // same PLANNING phase, so `set_phase`'s change check alone would
            // leave the band on the old label. Repaint here.
            self.refresh_status();
        }
    }

    /// The definition for the active mode, when a loaded plugin contributed
    /// one. `None` is the baseline, which restricts nothing.
    pub(crate) fn active_definition(
        &self,
    ) -> Option<crate::plugins::mode_registry::ModeDefinition> {
        let label = self.mode();
        self.definition(label.label())
    }

    /// The definition for `label`, cloned out of the snapshot so callers do not
    /// hold a lock across a tool gate.
    pub(crate) fn definition(
        &self,
        label: &str,
    ) -> Option<crate::plugins::mode_registry::ModeDefinition> {
        self.mode_definitions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(label)
            .cloned()
    }

    /// The verification guarantee a mode promises, if any.
    ///
    /// 0 is "no extra guarantee", 1 is "an independent reviewer gates the
    /// result". Only a mode whose definition installs a settle handler makes a
    /// promise a lane could lose, so the number is derived from that flag
    /// rather than from a label: a plugin that gates its own work gets the same
    /// protection the built-in foreman has.
    pub(crate) fn lane_guarantee(&self, mode: &ModeId) -> Option<u8> {
        if mode.is_normal() {
            return None;
        }
        let definition = self.definition(mode.label())?;
        Some(u8::from(
            definition.wants_settle_handler || definition.evidence.is_some(),
        ))
    }

    /// The mode with the strongest guarantee this host defines.
    ///
    /// Later definitions win a tie, so a plugin that registers after a builtin
    /// can offer a stronger lane without the engine naming it.
    pub(crate) fn strongest_mode(&self) -> Option<ModeId> {
        let mut best: Option<(u8, ModeId)> = None;
        for label in self.mode_labels() {
            let Some(definition) = self.definition(&label) else {
                continue;
            };
            let strength =
                u8::from(definition.wants_settle_handler || definition.evidence.is_some());
            if strength == 0 {
                continue;
            }
            if best
                .as_ref()
                .is_none_or(|(current, _)| strength >= *current)
            {
                best = Some((strength, ModeId::new(label)));
            }
        }
        best.map(|(_, mode)| mode)
    }

    /// Write `<session>.plan.json` for a submission.
    ///
    /// A session without a file has nowhere to put it; the journal still has
    /// the plan, so this is a missing convenience rather than a failure.
    pub(crate) fn write_plan_file(
        &self,
        plan: &str,
        verification: Option<&Verification>,
        tasks: &[pir_builtin_mode::PlanTask],
        approval: Option<&str>,
        details: &pir_builtin_mode::PlanDetails,
    ) {
        let Some(path) = self.plan_file_path() else {
            return;
        };
        let file = pir_builtin_mode::PlanFile::submitted_with_details(
            plan,
            verification
                .map(|verification| verification.commands().to_vec())
                .unwrap_or_default(),
            tasks.to_vec(),
            approval.map(str::to_owned),
            details.clone(),
        );
        if let Err(error) = file.write(&path) {
            crate::ext_diag!(
                "[mode] failed to write plan file {}: {error}",
                path.display()
            );
        }
        self.invalidate_plan_cache();
    }

    /// `<session>.plan.json`, when this session has a transcript path.
    pub(crate) fn plan_file_path(&self) -> Option<PathBuf> {
        self.session_path
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            // An empty base is the in-memory placeholder: no transcript means
            // no plan sidecar (and a relative `.plan.json` in the cwd).
            .filter(|path| !path.as_os_str().is_empty())
            .map(|path| pir_builtin_mode::plan_path(path))
    }

    /// Read the plan sidecar with a small (path, mtime, len) cache.
    ///
    /// The band refreshes on every worker progress tick and the panel re-reads
    /// its snapshot on every frame; neither should hit the filesystem for the
    /// same unchanged plan file. The mtime + length pair invalidates on any
    /// rewrite (submission, revision, approval id); a freshly written file
    /// with the same length and same coarse mtime is the one miss the panel's
    /// own explicit re-read after submit/revise/approve covers via
    /// [`Self::invalidate_plan_cache`].
    pub(crate) fn read_plan_file_cached(
        &self,
        path: &Path,
    ) -> std::io::Result<Option<pir_builtin_mode::PlanFile>> {
        let meta = match std::fs::metadata(path) {
            Ok(meta) => Some((meta.modified().ok(), meta.len())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let Some(key) = meta else {
            *self
                .plan_cache
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            return Ok(None);
        };
        if let Some((cached_path, cached_key, file)) = self
            .plan_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            if cached_path == path && *cached_key == key {
                return Ok(file.clone());
            }
        }
        let file = pir_builtin_mode::PlanFile::read(path)?;
        *self
            .plan_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((path.to_path_buf(), key, file.clone()));
        Ok(file)
    }

    pub(crate) fn invalidate_plan_cache(&self) {
        *self
            .plan_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// The plan of record as display data, read from the sidecar.
    ///
    /// Reads the file rather than the in-memory submission so the panel and the
    /// execution contract agree with what a resumed process would see.
    ///
    /// A plan-mode session without a sidecar still yields a view: the panel
    /// then says "none submitted yet" instead of silently dropping its plan
    /// section, which made an empty plan mode look like a normal session.
    pub(crate) fn plan_view(&self) -> Option<panel::PlanView> {
        let path = self.plan_file_path()?;
        let file = match self.read_plan_file_cached(&path) {
            Ok(file) => file,
            Err(error) => {
                // Surface the read failure instead of pretending no plan
                // exists. The path stays visible so the user can inspect it.
                return Some(panel::PlanView {
                    path: format!("{} (unreadable: {error})", path.display()),
                    ..panel::PlanView::default()
                });
            }
        };
        let Some(file) = file else {
            // No sidecar: still in plan mode before the first submission.
            if self
                .active_definition()
                .is_some_and(|definition| definition.accepts_plans)
            {
                return Some(panel::PlanView {
                    path: path.display().to_string(),
                    ..panel::PlanView::default()
                });
            }
            return None;
        };
        // `file.approval` is the decision id written at submission, so it
        // cannot say whether anyone decided. The live queue can: a plan-kind
        // record still pending is the only "awaiting" there is.
        // Only *this* plan's record matters. A superseded submission leaves its
        // own `Requested` record in the queue (a revision produces a new id), and
        // testing "any plan record is pending" made an approved plan read as
        // `awaiting approval` for as long as the stale request lived — up to the
        // 24 h expiry.
        let awaiting = file.approval.as_deref().is_some_and(|id| {
            self.approvals
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|record| {
                    record.kind == ApprovalKind::Plan && record.id == id && record.is_pending()
                })
        });
        // The sidecar keeps the submission-time id, so the *decision* has to
        // come from the journal: a deny clears the in-memory submission and
        // never rewrites the file, and reading "id present, nothing queued" as
        // approval rendered a rejected plan as `approval p1`.
        let decision = {
            let session_path = self
                .session_path
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            file.approval
                .as_deref()
                .zip(session_path.as_deref())
                .and_then(|(id, session_path)| plan_decision(session_path, id))
                .filter(|decision| *decision != "expired")
        };
        Some(panel::PlanView {
            path: path.display().to_string(),
            // The mode panel and the band only count steps and read the
            // verdict; the plan panel owns the prose. Cloning it here would
            // put the whole plan into every status refresh and widget datum.
            body: String::new(),
            submitted: !file.plan.trim().is_empty() || !file.tasks.is_empty(),
            tasks: file
                .tasks
                .iter()
                .map(|task| panel::PlanTaskLine {
                    id: task.id,
                    subject: task.subject.clone(),
                    status: task.status.label().to_owned(),
                })
                .collect(),
            approval: file.approval,
            awaiting,
            decision: decision.map(str::to_owned),
            verification: file.verification,
        })
    }

    /// Whether `label` is a mode this host can enter.
    ///
    /// The baseline always resolves; anything else needs a definition. A
    /// persisted label whose plugin is not loaded must be refused rather than
    /// entered in a mode nobody governs.
    pub(crate) fn knows_mode(&self, label: &str) -> bool {
        label == pir_builtin_mode::NORMAL_LABEL || self.definition(label).is_some()
    }

    /// Every mode this host loaded, in registration order (the baseline is not
    /// listed: it is the absence of a definition).
    ///
    /// The definitions map is a `BTreeMap` for deterministic lookup, so its
    /// key order is alphabetical; the registry's insertion order is carried
    /// separately and restored here. Falling back to the map order for a
    /// label the registry no longer has keeps a reloaded-away mode visible
    /// until `refresh_mode_definitions` drops it.
    pub(crate) fn mode_labels(&self) -> Vec<String> {
        let definitions = self
            .mode_definitions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut labels: Vec<String> = self
            .context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|context| context.modes())
            .map(|service| service.labels())
            .unwrap_or_default();
        for label in definitions.keys() {
            if !labels.iter().any(|known| known == label.as_ref()) {
                labels.push(label.to_string());
            }
        }
        labels
    }

    /// Re-read the registry a bound context shares, for a mode registered
    /// since the last refresh.
    ///
    /// [`Self::refresh_mode_definitions`] also drops an active mode whose
    /// definition went away, which is right after a `/reload` and wrong here:
    /// this runs while the session is live, and must never move the user out
    /// of a mode because of when it happened to look. It only ADDS to the
    /// snapshot — a label that is gone stays until a bind or reload cleans up.
    pub(crate) fn adopt_late_modes(&self) {
        let definitions = self.late_mode_snapshot();
        let mut snapshot = self
            .mode_definitions
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (label, definition) in definitions.into_iter().flatten() {
            // First wins, as in the registry: a late duplicate cannot
            // replace a definition a session already resolved.
            snapshot.entry(label).or_insert(definition);
        }
    }

    /// The registry behind the bound context's shared handle, as it is now.
    fn late_mode_snapshot(
        &self,
    ) -> Option<std::collections::BTreeMap<Arc<str>, crate::plugins::mode_registry::ModeDefinition>>
    {
        self.context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|context| context.modes_arc())
            .and_then(|service| {
                service
                    .as_any()
                    .downcast_ref::<crate::plugins::mode_registry::SharedModeRegistry>()
                    .map(|handle| handle.load().snapshot())
            })
    }

    /// Refresh the snapshot from the bound context.
    ///
    /// Called on bind and on `/reload`: the registry is derived from the
    /// plugin list, so it changes exactly when the plugin list does.
    pub(crate) fn refresh_mode_definitions(&self) {
        let definitions = self
            .context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|context| context.modes_arc())
            .and_then(|service| {
                service
                    .as_any()
                    // The shared handle, not the registry inside it: it reads
                    // the registry as it is NOW, so a mode registered after
                    // the bind (a JS `pi.registerMode`) is visible here.
                    .downcast_ref::<crate::plugins::mode_registry::SharedModeRegistry>()
                    .map(|handle| handle.load().snapshot())
            })
            .unwrap_or_default();
        *self
            .mode_definitions
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = definitions;
        // A mode whose definition disappeared (its plugin was dropped by a
        // reload) must not stay active: fall back to the baseline the way an
        // unknown persisted label does.
        let current = self.mode();
        if !current.is_normal() && self.definition(current.label()).is_none() {
            self.set_mode_silent(ModeId::normal());
        }
    }

    /// Set the mode without publishing a refresh.
    ///
    /// Bulk restores (`restore_journal`) assign several fields in sequence and
    /// publish once at the end. A refresh in the middle would render the band
    /// from a half-restored state — most visibly an approval queue the journal
    /// has not been loaded into yet.
    pub(crate) fn set_mode_silent(&self, mode: ModeId) {
        *self
            .mode
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
    }

    /// [`Self::set_phase`] without the repaint, for bulk restores.
    pub(crate) fn set_phase_silent(&self, phase: Phase) {
        self.phase.store(phase as u8, Ordering::SeqCst);
    }

    pub(crate) fn phase(&self) -> Phase {
        Phase::from_u8(self.phase.load(Ordering::SeqCst))
    }

    /// Set the advisory phase and repaint the footer when it changed.
    pub(crate) fn set_phase(&self, phase: Phase) {
        if self.phase.swap(phase as u8, Ordering::SeqCst) != phase as u8 {
            self.refresh_status();
        }
    }

    pub(crate) fn settings(&self) -> ModeSettings {
        *self
            .settings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn set_settings(&self, settings: ModeSettings) {
        *self
            .settings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = settings;
    }

    pub(crate) fn approvals(&self) -> Vec<ApprovalRecord> {
        self.approvals
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn pending_approvals(&self) -> Vec<ApprovalRecord> {
        self.approvals()
            .into_iter()
            .filter(ApprovalRecord::is_pending)
            .collect()
    }

    pub(crate) fn clear_approvals(&self) {
        self.approvals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        *self
            .allow_next_worker_ids
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = HashSet::new();
        self.refresh_approval_status();
    }

    /// Mark every pending PLAN as cancelled in its sidecar.
    ///
    /// Called only when the user LEAVES a plan-bearing mode: the approval
    /// queue is about to be dropped, and `/plan status` must not keep reading
    /// as pending. Restore/shutdown paths call [`Self::clear_approvals`]
    /// instead — cancelling a plan there would overwrite a decision that is
    /// about to be replayed from the journal.
    pub(crate) fn cancel_pending_plans(&self) {
        let plan_ids: Vec<String> = self
            .approvals
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|record| record.is_pending() && record.kind == ApprovalKind::Plan)
            .map(|record| record.id.clone())
            .collect();
        for id in plan_ids {
            self.write_plan_decision(&id, "cancelled");
        }
    }

    /// Write the plan sidecar's decision, but only for the sidecar's CURRENT
    /// approval id. A superseded record must not overwrite the newer plan.
    pub(crate) fn write_plan_decision(&self, id: &str, decision: &str) {
        let Some(session_path) = self
            .session_path
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let path = pir_builtin_mode::plan_path(&session_path);
        let Ok(Some(mut plan)) = pir_builtin_mode::PlanFile::read(&path) else {
            return;
        };
        if plan.approval.as_deref() != Some(id) {
            return;
        }
        plan.set_decision(decision);
        let _ = plan.write(&path);
    }

    /// Whether `id` is still the plan of record. A missing sidecar is not a
    /// veto: journal-only hosts (tests, protocol shells) have no file.
    pub(crate) fn plan_id_is_current(&self, id: &str) -> bool {
        let Some(session_path) = self
            .session_path
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return true;
        };
        match pir_builtin_mode::PlanFile::read(&pir_builtin_mode::plan_path(&session_path)) {
            Ok(Some(plan)) => plan.approval.as_deref() == Some(id),
            _ => true,
        }
    }

    /// Add a requested approval, deduplicating by the stable approval id.
    ///
    /// The pending cap is enforced HERE, under the same write lock that
    /// inserts/reopens, so concurrent callers cannot race past it.
    pub(crate) fn request_approval(&self, call: &str, input: &Value) -> ApprovalRequestOutcome {
        let id = approval_id(input);
        let mut approvals = self
            .approvals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let summary = approval_summary(input);
        let pending = approvals
            .iter()
            .filter(|record| record.is_pending())
            .count();
        if let Some(existing) = approvals.iter_mut().find(|record| record.id == id) {
            if existing.is_pending() {
                return ApprovalRequestOutcome::Accepted {
                    id: existing.id.clone(),
                    created: false,
                };
            }
            // A terminal (denied/approved/expired) request with the same stable
            // id is REOPENED, not deduped: otherwise a denied worker could never
            // be re-requested and the delegation was permanently blocked.
            // Reopening adds a pending record, so the cap applies.
            if pending >= MAX_PENDING_APPROVALS {
                return ApprovalRequestOutcome::QueueFull;
            }
            existing.state = ApprovalState::Requested;
            existing.created_at_ms = now_ms();
            existing.call = call.to_owned();
            existing.summary = summary.clone();
            existing.plan = None;
            existing.kind = ApprovalKind::Worker;
            drop(approvals);
            // Reopening is a fresh authority: the allowance for THIS id must
            // not carry over (other still-valid approvals are untouched).
            self.allow_next_worker_ids
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            self.journal_append(
                JournalEvent::Approval {
                    id: id.clone(),
                    call: call.to_owned(),
                    state: ApprovalState::Requested.label().to_owned(),
                    summary,
                    kind: ApprovalKind::Worker,
                    plan: None,
                    verification: None,
                    tasks: Vec::new(),
                    created_at_ms: now_ms(),
                },
                true,
            );
            self.journal_snapshot(true);
            self.refresh_approval_status();
            return ApprovalRequestOutcome::Accepted { id, created: true };
        }
        if pending >= MAX_PENDING_APPROVALS {
            return ApprovalRequestOutcome::QueueFull;
        }
        approvals.push(ApprovalRecord::requested(
            id.clone(),
            call.to_owned(),
            summary.clone(),
        ));
        trim_approval_history(&mut approvals);
        drop(approvals);
        self.journal_append(
            JournalEvent::Approval {
                id: id.clone(),
                call: call.to_owned(),
                state: ApprovalState::Requested.label().to_owned(),
                summary,
                kind: ApprovalKind::Worker,
                plan: None,
                verification: None,
                tasks: Vec::new(),
                created_at_ms: now_ms(),
            },
            true,
        );
        self.refresh_approval_status();
        ApprovalRequestOutcome::Accepted { id, created: true }
    }

    pub(crate) fn decide_approval(&self, id: &str, approved: bool) -> Option<ApprovalRecord> {
        // A stale pending request is not decidable. Expire first so TUI and
        // CLI decisions share the same authority check.
        self.expire_stale_approvals();
        let mut approvals = self
            .approvals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let record = approvals
            .iter_mut()
            .find(|record| record.id == id && record.is_pending())?;
        // A superseded plan is not decidable even though its journal record
        // is still pending: the sidecar names the plan of record.
        if record.kind == ApprovalKind::Plan && !self.plan_id_is_current(&record.id) {
            return None;
        }
        let state = if approved {
            ApprovalState::Approved
        } else {
            ApprovalState::Denied
        };
        record.state = state;
        let record = record.clone();
        drop(approvals);
        if record.kind == ApprovalKind::Plan {
            self.write_plan_decision(&record.id, if approved { "approved" } else { "denied" });
        }
        // A decision is the latest authority for THIS id: approve admits that
        // worker once, deny revokes any earlier allowance for it. Other ids
        // already approved stay valid (approve-all can grant several). Plan
        // approvals never touch the worker allowance.
        if record.kind == ApprovalKind::Worker {
            let mut allowance = self
                .allow_next_worker_ids
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            allowance.remove(&record.id);
            if approved {
                allowance.insert(record.id.clone());
            }
        }
        self.journal_append(
            JournalEvent::Approval {
                id: record.id.clone(),
                call: record.call.clone(),
                state: state.label().to_owned(),
                summary: record.summary.clone(),
                kind: record.kind,
                plan: record.plan.clone(),
                verification: record.verification.clone(),
                tasks: record.tasks.clone(),
                created_at_ms: record.created_at_ms,
            },
            true,
        );
        self.journal_snapshot(true);
        self.refresh_approval_status();
        Some(record)
    }

    /// Submit a plan for approval in plan mode. Returns the stable request id
    /// and whether this is a new request (a re-submission of the same text is
    /// deduped). The full plan is journaled so it survives resume.
    pub(crate) fn submit_plan(
        &self,
        call: &str,
        plan: &str,
        verification: Option<Verification>,
        tasks: Vec<pir_builtin_mode::PlanTask>,
        details: pir_builtin_mode::PlanDetails,
    ) -> ApprovalRequestOutcome {
        let id = plan_approval_id(plan, verification.as_ref());
        let summary = plan_summary(plan);
        let mut approvals = self
            .approvals
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pending = approvals
            .iter()
            .filter(|record| record.is_pending())
            .count();
        // How the accepted submission is journaled afterwards.
        let mut new_submission = false;
        let mut reopened = false;
        let mut snapshot_after = false;
        // One record per plan id. A terminal (denied/approved/expired) record
        // is REOPENED in place instead of pushing a second record with the
        // same id: decisions, `/approvals` and the plan panel all address a
        // record by id, and a duplicate made the displayed history disagree
        // with the journal replay (which already merges by id).
        if let Some(existing) = approvals.iter_mut().find(|record| record.id == id) {
            if existing.is_pending() {
                // A pending resubmission that only changes the task list must
                // update the record too, or an approval installs the OLD
                // checklist while `plan_step` validates against the NEW one.
                // Unchanged content stays a pure dedupe (and leaves the
                // sidecar untouched).
                let unchanged = existing.tasks == tasks
                    && existing.plan.as_deref() == Some(plan)
                    && existing.verification == verification
                    && details.approach.is_none()
                    && details.files.is_empty()
                    && details.diff.is_none();
                if unchanged {
                    return ApprovalRequestOutcome::Accepted { id, created: false };
                }
                existing.summary = summary.clone();
                existing.plan = Some(plan.to_owned());
                existing.verification = verification.clone();
                existing.tasks = tasks.clone();
                existing.created_at_ms = now_ms();
                snapshot_after = true;
            } else {
                // Reopening a terminal record adds a pending request, so the
                // cap applies inside this same lock acquisition.
                if pending >= MAX_PENDING_APPROVALS {
                    return ApprovalRequestOutcome::QueueFull;
                }
                existing.state = ApprovalState::Requested;
                existing.call = call.to_owned();
                existing.summary = summary.clone();
                existing.plan = Some(plan.to_owned());
                existing.verification = verification.clone();
                existing.tasks = tasks.clone();
                existing.created_at_ms = now_ms();
                reopened = true;
            }
        } else {
            if pending >= MAX_PENDING_APPROVALS {
                return ApprovalRequestOutcome::QueueFull;
            }
            approvals.push(
                ApprovalRecord::plan_with_verification(
                    id.clone(),
                    call.to_owned(),
                    summary.clone(),
                    plan.to_owned(),
                    verification.clone(),
                )
                .with_tasks(tasks.clone()),
            );
            trim_approval_history(&mut approvals);
            new_submission = true;
        }
        let created = new_submission || reopened;
        // The plan of record is a file, not just a journal line: it is the one
        // artefact that survives compaction, resume and a plugin reload. Write
        // it only for an ACCEPTED submission (a full queue must not overwrite
        // the plan of record), while the approvals lock still holds the record
        // the sidecar must agree with.
        *self
            .submitted_plan
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(plan.to_owned());
        self.write_plan_file(plan, verification.as_ref(), &tasks, Some(&id), &details);
        drop(approvals);
        if new_submission {
            self.journal_append(
                JournalEvent::PlanSubmitted {
                    id: id.clone(),
                    plan: plan.to_owned(),
                    verification: verification.clone(),
                },
                true,
            );
        }
        self.journal_append(
            JournalEvent::Approval {
                id: id.clone(),
                call: call.to_owned(),
                state: ApprovalState::Requested.label().to_owned(),
                summary,
                kind: ApprovalKind::Plan,
                plan: Some(plan.to_owned()),
                verification: verification.clone(),
                tasks: tasks.clone(),
                created_at_ms: now_ms(),
            },
            true,
        );
        if snapshot_after {
            self.journal_snapshot(true);
        }
        // Do NOT snapshot for a fresh submission: the append-only
        // PlanSubmitted/Approval events are the durable record of the
        // submission; a snapshot would fold them away and make "submitted"
        // unobservable to readers/inspection.
        self.refresh_approval_status();
        ApprovalRequestOutcome::Accepted { id, created }
    }

    /// A plan was revised: clear the submitted copy so it is no longer shown
    /// as the pending plan on resume.
    pub(crate) fn revise_plan(&self) {
        *self
            .submitted_plan
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .active_contract
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .verification_passed_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .verified_call
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.journal_append(JournalEvent::PlanRevision, true);
        self.invalidate_plan_cache();
    }

    /// Install the approved plan as the active execution contract in memory.
    /// Callers persist it via the next journal snapshot (`apply_mode` to Normal
    /// snapshots after this, and detached approval snapshots at decision end).
    pub(crate) fn set_active_contract(&self, contract: ExecutionContract) {
        *self
            .verification_passed_id
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .verified_call
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .active_contract
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(contract);
    }

    pub(crate) fn active_contract(&self) -> Option<ExecutionContract> {
        self.active_contract
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}
