use crate::automation::{
    action_type_label, assess_action_risk, describe_action, execute_action, full_action_payload,
    has_accessibility_permission, is_kill_switch_pressed, is_password_manager_app,
    refresh_cached_keyboard_layout, ActionRiskContext, AgentAction, AutomationError,
    MouseButtonKind,
};
use crate::capture::{
    annotate_rgb_and_encode_jpeg_base64, capture_active_thumbnail_in_ram, capture_raw_frame_in_ram,
    compute_gray_thumbnail, compute_thumbnail_diff_ratio, downscale_rgba_to_rgb,
    has_screen_recording_permission, is_thumbnail_uniform, read_active_window_metadata,
    ActiveWindowMetadata, GrayThumbnail, ScreenMetrics, DIFF_THUMBNAIL_WIDTH,
    MAX_DOWNSCALED_WIDTH,
};
use crate::checks::{evaluate_check, CheckObservation, CheckOutcome, StepCheck};
use crate::classifier::{
    AgentError, ClassifyTaskContext, CreatePlanContext, FinalResponseContext, NextActionContext,
    OllamaAgentClient, PlannedActionDecision, RecoveryContext, StepVerification,
    TaskClassification, VerifyStepContext,
};
use crate::config::{
    append_history_record, is_cloud_endpoint, AppConfig, JudgeBackend, ModelRoutingConfig,
    TaskHistoryRecord, TaskStepRecord, CONFIRM_RISKY_ACTIONS, MAX_STEPS, STEP_DELAY_MS,
};
use crate::decision::{
    build_classify_request, build_verify_request, classification_from_answers,
    observation_fallback, verdict_from_answers,
};
use crate::ocr::{
    extract_ax_elements, extract_ocr_targets, focused_element_info, merge_targets,
    try_ax_press_at_position, ScreenTargetMap,
};
use crate::overlay::{
    clear_pointer_cue, companion_window_is_key, emit_pointer_cue, emit_pointer_thinking,
    end_pointer_session, enter_task_mode, exit_task_mode,
    hide_tray_popover, set_hud_ignores_mouse_events,
    show_tray_popover, sync_overlay_to_metrics,
    update_tray_status_title, PointerCuePayload,
};
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::sync::{oneshot, watch};
use uuid::Uuid;

const MAX_RECOVERY_PLANS: u32 = 3;
const MAX_TRACE_ENTRIES: usize = 120;
const CONFIRMATION_TIMEOUT_SECS: i64 = 60;
const MAX_PLAN_STEPS: usize = 10;
const FINAL_RESPONSE_TIMEOUT: Duration = Duration::from_secs(12);
const WAIT_FOR_MIN_MS: u64 = 500;
const WAIT_FOR_MAX_MS: u64 = 15_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskPhase {
    Idle,
    Classifying,
    Planning,
    Running,
    Verifying,
    Recovering,
    AwaitingConfirmation,
    Paused,
    Completed,
    Failed,
    Stopped,
}

impl TaskPhase {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Classifying
                | Self::Planning
                | Self::Running
                | Self::Verifying
                | Self::Recovering
                | Self::AwaitingConfirmation
                | Self::Paused
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OrchestrationTraceEntry {
    pub id: String,
    pub timestamp: DateTime<Utc>,
    pub stage: String,
    pub role: String,
    pub model: String,
    pub title: String,
    pub content: String,
    pub step_number: Option<u32>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PendingConfirmation {
    pub id: String,
    pub step_number: u32,
    pub action_type: String,
    pub description: String,
    pub narration: String,
    pub reason: String,
    #[serde(default)]
    pub full_payload: Option<String>,
    #[serde(default)]
    pub target_app: Option<String>,
    #[serde(default)]
    pub target_url: Option<String>,
    #[serde(default)]
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineSnapshot {
    pub phase: TaskPhase,
    pub task_id: Option<String>,
    pub goal: String,
    pub started_at: Option<DateTime<Utc>>,
    pub classification: Option<TaskClassification>,
    pub active_role: String,
    pub active_model: String,
    pub current_thought: String,
    pub plan_steps: Vec<String>,
    pub active_plan_index: u32,
    pub current_step: u32,
    pub max_steps: u32,
    pub recovery_count: u32,
    pub last_diagnosis: Option<String>,
    pub active_app: String,
    pub last_narration: String,
    pub last_summary: Option<String>,
    pub last_error: Option<String>,
    pub pending_confirmation: Option<PendingConfirmation>,
    pub screen_permission_granted: bool,
    pub accessibility_permission_granted: bool,
    pub steps: Vec<TaskStepRecord>,
    pub traces: Vec<OrchestrationTraceEntry>,
}

struct TaskRuntimeState {
    phase: TaskPhase,
    task_id: Option<String>,
    goal: String,
    started_at: Option<DateTime<Utc>>,
    classification: Option<TaskClassification>,
    active_role: String,
    active_model: String,
    current_thought: String,
    plan_steps: Vec<String>,
    active_plan_index: u32,
    current_step: u32,
    max_steps: u32,
    recovery_count: u32,
    last_diagnosis: Option<String>,
    active_app: String,
    last_narration: String,
    last_summary: Option<String>,
    last_error: Option<String>,
    pending_confirmation: Option<PendingConfirmation>,
    steps: Vec<TaskStepRecord>,
    traces: Vec<OrchestrationTraceEntry>,
    history_saved: bool,
}

impl TaskRuntimeState {
    fn idle(max_steps: u32) -> Self {
        Self {
            phase: TaskPhase::Idle,
            task_id: None,
            goal: String::new(),
            started_at: None,
            classification: None,
            active_role: String::new(),
            active_model: String::new(),
            current_thought: String::new(),
            plan_steps: Vec::new(),
            active_plan_index: 0,
            current_step: 0,
            max_steps,
            recovery_count: 0,
            last_diagnosis: None,
            active_app: String::new(),
            last_narration: String::new(),
            last_summary: None,
            last_error: None,
            pending_confirmation: None,
            steps: Vec::new(),
            traces: Vec::new(),
            history_saved: false,
        }
    }
}

struct GroundedCapture {
    thumbnail: GrayThumbnail,
    annotated_jpeg: String,
    active_window: ActiveWindowMetadata,
    screen_metrics: ScreenMetrics,
    target_map: ScreenTargetMap,
    focused_value: Option<String>,
    is_secure_focused: bool,
    degraded_perception: bool,
}

struct ResolvedActionInfo {
    action: AgentAction,
    overlay_pos: (f64, f64),
    dims: Option<(f64, f64)>,
    target_text: Option<String>,
    target_is_interactive: bool,
    focus_click_point: Option<(f64, f64)>,
}

pub struct TaskEngine {
    config: Mutex<AppConfig>,
    state: Mutex<TaskRuntimeState>,
    stop_tx: Mutex<Option<watch::Sender<bool>>>,
    stop_flag: Mutex<Arc<AtomicBool>>,
    pause_tx: Mutex<Option<watch::Sender<bool>>>,
    confirm_tx: Mutex<Option<(String, oneshot::Sender<bool>)>>,
    client: OllamaAgentClient,
}

impl TaskEngine {
    pub fn new(initial_config: AppConfig) -> Result<Arc<Self>, AgentError> {
        Ok(Arc::new(Self {
            config: Mutex::new(initial_config),
            state: Mutex::new(TaskRuntimeState::idle(MAX_STEPS)),
            stop_tx: Mutex::new(None),
            stop_flag: Mutex::new(Arc::new(AtomicBool::new(false))),
            pause_tx: Mutex::new(None),
            confirm_tx: Mutex::new(None),
            client: OllamaAgentClient::new()?,
        }))
    }

    pub fn config(&self) -> AppConfig {
        self.config.lock().clone()
    }

    pub fn update_config(&self, next: AppConfig) {
        *self.config.lock() = next;
    }

    pub fn client(&self) -> &OllamaAgentClient {
        &self.client
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        let st = self.state.lock();
        EngineSnapshot {
            phase: st.phase,
            task_id: st.task_id.clone(),
            goal: st.goal.clone(),
            started_at: st.started_at,
            classification: st.classification.clone(),
            active_role: st.active_role.clone(),
            active_model: st.active_model.clone(),
            current_thought: st.current_thought.clone(),
            plan_steps: st.plan_steps.clone(),
            active_plan_index: st.active_plan_index,
            current_step: st.current_step,
            max_steps: st.max_steps,
            recovery_count: st.recovery_count,
            last_diagnosis: st.last_diagnosis.clone(),
            active_app: st.active_app.clone(),
            last_narration: st.last_narration.clone(),
            last_summary: st.last_summary.clone(),
            last_error: st.last_error.clone(),
            pending_confirmation: st.pending_confirmation.clone(),
            screen_permission_granted: has_screen_recording_permission(),
            accessibility_permission_granted: has_accessibility_permission(),
            steps: st.steps.clone(),
            traces: st.traces.clone(),
        }
    }

    pub fn start_task(self: &Arc<Self>, app_handle: AppHandle, goal: String) -> EngineSnapshot {
        self.stop_task(&app_handle, Some("Replaced by new task".to_string()));

        let _ = app_handle.run_on_main_thread(refresh_cached_keyboard_layout);

        let task_id = Uuid::new_v4().to_string();
        let cfg = self.config();

        let (stop_tx, stop_rx) = watch::channel(false);
        let (pause_tx, pause_rx) = watch::channel(false);
        let new_stop_flag = Arc::new(AtomicBool::new(false));

        {
            let mut st = self.state.lock();
            // Install stop signals under the state lock so finalize_task, which also takes the
            // state lock before signalling, can never stop a task other than its own.
            *self.stop_tx.lock() = Some(stop_tx);
            *self.stop_flag.lock() = Arc::clone(&new_stop_flag);
            st.phase = TaskPhase::Classifying;
            st.task_id = Some(task_id.clone());
            st.goal = goal.clone();
            st.started_at = Some(Utc::now());
            st.classification = None;
            st.active_role = "judge".to_string();
            st.active_model = cfg.models.judge_model.clone();
            st.current_thought = "Analyzing goal and screen context...".to_string();
            st.plan_steps = Vec::new();
            st.active_plan_index = 0;
            st.current_step = 0;
            st.max_steps = MAX_STEPS;
            st.recovery_count = 0;
            st.last_diagnosis = None;
            st.active_app = String::new();
            st.last_narration = "Judge model classifying task and selecting specialist...".to_string();
            st.last_summary = None;
            st.last_error = None;
            st.pending_confirmation = None;
            st.steps.clear();
            st.traces.clear();
            st.history_saved = false;
        }

        *self.pause_tx.lock() = Some(pause_tx);
        *self.confirm_tx.lock() = None;

        // While a task runs, only the live orchestrator HUD is on screen.
        enter_task_mode(&app_handle);

        let snap = self.snapshot();
        update_tray_status_title(&app_handle, Some(&snap));
        let _ = app_handle.emit("engine-snapshot", &snap);

        let engine_clone = Arc::clone(self);
        let handle_clone = app_handle.clone();
        tauri::async_runtime::spawn(async move {
            engine_clone
                .run_task_loop(handle_clone, task_id, goal, stop_rx, pause_rx, new_stop_flag)
                .await;
        });

        snap
    }

    pub fn pause_task(&self, app_handle: &AppHandle) -> EngineSnapshot {
        {
            let mut st = self.state.lock();
            if st.phase == TaskPhase::Running {
                st.phase = TaskPhase::Paused;
                st.last_narration = "Paused task execution.".to_string();
            }
        }
        if let Some(tx) = self.pause_tx.lock().as_ref() {
            let _ = tx.send(true);
        }
        let snap = self.snapshot();
        update_tray_status_title(app_handle, Some(&snap));
        let _ = app_handle.emit("engine-snapshot", &snap);
        snap
    }

    pub fn resume_task(&self, app_handle: &AppHandle) -> EngineSnapshot {
        {
            let mut st = self.state.lock();
            if st.phase == TaskPhase::Paused {
                st.phase = TaskPhase::Running;
                st.last_narration = "Resuming task execution...".to_string();
            }
        }
        if let Some(tx) = self.pause_tx.lock().as_ref() {
            let _ = tx.send(false);
        }
        let snap = self.snapshot();
        update_tray_status_title(app_handle, Some(&snap));
        let _ = app_handle.emit("engine-snapshot", &snap);
        snap
    }

    pub fn stop_task(&self, app_handle: &AppHandle, reason: Option<String>) -> EngineSnapshot {
        self.stop_flag.lock().store(true, Ordering::SeqCst);
        if let Some(tx) = self.stop_tx.lock().take() {
            let _ = tx.send(true);
        }
        if let Some((_, confirm)) = self.confirm_tx.lock().take() {
            let _ = confirm.send(false);
        }
        set_hud_ignores_mouse_events(app_handle, false);
        clear_pointer_cue(app_handle);
        end_pointer_session(app_handle);

        let record_to_save = {
            let mut st = self.state.lock();
            if st.phase.is_active() {
                let msg = reason.unwrap_or_else(|| "Task stopped by user".to_string());
                st.phase = TaskPhase::Stopped;
                st.pending_confirmation = None;
                st.last_summary = Some(msg.clone());
                st.last_narration = msg;
                take_history_record_locked(&mut st, "stopped")
            } else {
                None
            }
        };

        if let Some(record) = record_to_save {
            tauri::async_runtime::spawn_blocking(move || {
                let _ = append_history_record(record);
            });
        }

        let snap = self.snapshot();
        update_tray_status_title(app_handle, Some(&snap));
        let _ = app_handle.emit("engine-snapshot", &snap);
        snap
    }

    pub fn resolve_confirmation(
        &self,
        app_handle: &AppHandle,
        confirmation_id: &str,
        approved: bool,
    ) -> Result<EngineSnapshot, String> {
        let sender = {
            let mut confirm_guard = self.confirm_tx.lock();
            match confirm_guard.take() {
                Some((id, tx)) if id == confirmation_id => tx,
                Some(existing) => {
                    *confirm_guard = Some(existing);
                    return Err("confirmation id does not match active prompt".to_string());
                }
                None => return Err("no confirmation is currently pending".to_string()),
            }
        };

        {
            let mut st = self.state.lock();
            st.pending_confirmation = None;
            if st.phase == TaskPhase::AwaitingConfirmation {
                st.phase = TaskPhase::Running;
                st.last_narration = if approved {
                    "Action approved—executing now.".to_string()
                } else {
                    "Action skipped—replanning next step.".to_string()
                };
            }
        }

        let _ = sender.send(approved);
        let snap = self.snapshot();
        update_tray_status_title(app_handle, Some(&snap));
        let _ = app_handle.emit("engine-snapshot", &snap);
        Ok(snap)
    }

    fn is_current_task(&self, task_id: &str) -> bool {
        self.state
            .lock()
            .task_id
            .as_deref()
            .is_some_and(|id| id == task_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_role_trace(
        &self,
        app_handle: &AppHandle,
        task_id: &str,
        stage: &str,
        role: &str,
        model: &str,
        title: String,
        content: String,
        step_number: Option<u32>,
        status: &str,
    ) {
        self.push_trace(
            app_handle,
            task_id,
            OrchestrationTraceEntry {
                id: Uuid::new_v4().to_string(),
                timestamp: Utc::now(),
                stage: stage.to_string(),
                role: role.to_string(),
                model: model.to_string(),
                title,
                content,
                step_number,
                status: status.to_string(),
            },
        );
    }

    /// Records a failed judge attempt. Permanent Clef errors (auth, plan, unknown model,
    /// bad request) disable Clef for the rest of the task so later checks skip straight
    /// to the chat judge.
    fn note_judge_failure(
        &self,
        app_handle: &AppHandle,
        task_id: &str,
        attempt: &JudgeAttempt,
        err: &AgentError,
        clef_available: &mut bool,
        step_number: Option<u32>,
    ) {
        let (model, permanent) = match attempt {
            JudgeAttempt::Clef(m) => (
                m.as_str(),
                matches!(err, AgentError::UpstreamStatus { status, .. }
                    if (400..500).contains(status) && !matches!(status, 408 | 413 | 429)),
            ),
            JudgeAttempt::Chat(m) => (m.as_str(), false),
        };
        if permanent {
            *clef_available = false;
        }
        let suffix = if permanent {
            "; using the chat judge for the rest of this task"
        } else {
            "; trying the next judge"
        };
        self.push_role_trace(
            app_handle,
            task_id,
            "fallback",
            "judge",
            model,
            "Judge fallback".to_string(),
            format!("Judge {model} unavailable ({err}){suffix}."),
            step_number,
            "warning",
        );
    }

    /// Classifies the task with each judge backend in order. `Err` only when all fail.
    #[allow(clippy::too_many_arguments)]
    async fn judge_classify(
        &self,
        app_handle: &AppHandle,
        task_id: &str,
        base_url: &str,
        api_key: &str,
        routing: &ModelRoutingConfig,
        ctx: ClassifyTaskContext,
        clef_available: &mut bool,
    ) -> Result<(TaskClassification, String), AgentError> {
        let mut last_err = AgentError::Http("no judge model configured".to_string());
        for attempt in judge_attempt_order(routing) {
            let res = match &attempt {
                JudgeAttempt::Clef(_) if !*clef_available => continue,
                JudgeAttempt::Clef(model) => self
                    .client
                    .post_systemone(base_url, api_key, &build_classify_request(model, &ctx))
                    .await
                    .and_then(|resp| classification_from_answers(&resp)),
                JudgeAttempt::Chat(model) => {
                    self.client
                        .classify_task(base_url, api_key, model, ctx.clone())
                        .await
                }
            };
            match res {
                Ok(cls) => {
                    let (JudgeAttempt::Clef(model) | JudgeAttempt::Chat(model)) = attempt;
                    return Ok((cls, model));
                }
                Err(err) => {
                    self.note_judge_failure(app_handle, task_id, &attempt, &err, clef_available, None);
                    last_err = err;
                }
            }
        }
        Err(last_err)
    }

    /// Verifies a step with each judge backend in order. With Clef, the generator writes
    /// the observation and recovery hint only when they are needed: a step that did not
    /// succeed, or (`explain_unmet_goal`) a completion claim Clef does not accept.
    #[allow(clippy::too_many_arguments)]
    async fn judge_verify(
        &self,
        app_handle: &AppHandle,
        task_id: &str,
        base_url: &str,
        api_key: &str,
        routing: &ModelRoutingConfig,
        ctx: VerifyStepContext,
        explain_unmet_goal: bool,
        clef_available: &mut bool,
    ) -> Result<(StepVerification, String), AgentError> {
        let mut last_err = AgentError::Http("no judge model configured".to_string());
        for attempt in judge_attempt_order(routing) {
            match &attempt {
                JudgeAttempt::Clef(_) if !*clef_available => continue,
                JudgeAttempt::Clef(model) => {
                    let verdict = self
                        .client
                        .post_systemone(base_url, api_key, &build_verify_request(model, &ctx))
                        .await
                        .and_then(|resp| verdict_from_answers(&resp, routing.goal_threshold_pct));
                    let verdict = match verdict {
                        Ok(v) => v,
                        Err(err) => {
                            self.note_judge_failure(
                                app_handle,
                                task_id,
                                &attempt,
                                &err,
                                clef_available,
                                Some(ctx.step_number),
                            );
                            last_err = err;
                            continue;
                        }
                    };
                    let summary = observation_fallback(&verdict);
                    let mut ver = StepVerification {
                        thinking: summary.clone(),
                        status: verdict.status.clone(),
                        observation: summary,
                        goal_achieved: verdict.goal_achieved,
                        recovery_hint: None,
                    };
                    let needs_text = !verdict.goal_achieved
                        && (verdict.status != "succeeded" || explain_unmet_goal);
                    if needs_text {
                        match self
                            .client
                            .describe_step_outcome(
                                base_url,
                                api_key,
                                &routing.generator_model,
                                ctx.clone(),
                                &verdict.status,
                            )
                            .await
                        {
                            Ok(narrative) => {
                                ver.observation = narrative.observation;
                                ver.recovery_hint = narrative.recovery_hint;
                            }
                            Err(err) => self.push_role_trace(
                                app_handle,
                                task_id,
                                "verify",
                                "generator",
                                &routing.generator_model,
                                "Generator unavailable".to_string(),
                                format!("Could not explain the step ({err}); using the judge summary."),
                                Some(ctx.step_number),
                                "warning",
                            ),
                        }
                    }
                    return Ok((ver, model.clone()));
                }
                JudgeAttempt::Chat(model) => {
                    match self
                        .client
                        .verify_step_outcome(base_url, api_key, model, ctx.clone())
                        .await
                    {
                        Ok(ver) => return Ok((ver, model.clone())),
                        Err(err) => {
                            self.note_judge_failure(
                                app_handle,
                                task_id,
                                &attempt,
                                &err,
                                clef_available,
                                Some(ctx.step_number),
                            );
                            last_err = err;
                        }
                    }
                }
            }
        }
        Err(last_err)
    }

    /// Generator: the reply the user sees when a task ends. Falls back to the actor's
    /// own summary if the generator fails or is slow.
    #[allow(clippy::too_many_arguments)]
    async fn final_user_response(
        &self,
        app_handle: &AppHandle,
        task_id: &str,
        base_url: &str,
        api_key: &str,
        routing: &ModelRoutingConfig,
        goal: &str,
        outcome: &str,
        actor_summary: String,
        recent_steps: &[String],
    ) -> String {
        let ctx = FinalResponseContext {
            goal: goal.to_string(),
            outcome: outcome.to_string(),
            actor_summary: actor_summary.clone(),
            recent_steps: recent_steps.to_vec(),
        };
        let res = tokio::time::timeout(
            FINAL_RESPONSE_TIMEOUT,
            self.client
                .compose_final_response(base_url, api_key, &routing.generator_model, ctx),
        )
        .await
        .unwrap_or_else(|_| Err(AgentError::Http("generator timed out".to_string())));
        if let Err(err) = &res {
            self.push_role_trace(
                app_handle,
                task_id,
                "finalize",
                "generator",
                &routing.generator_model,
                "Generator reply unavailable".to_string(),
                format!("Using the agent's summary ({err})."),
                None,
                "warning",
            );
        }
        choose_final_text(res, actor_summary)
    }

    async fn run_task_loop(
        self: Arc<Self>,
        app_handle: AppHandle,
        task_id: String,
        goal: String,
        mut stop_rx: watch::Receiver<bool>,
        mut pause_rx: watch::Receiver<bool>,
        stop_flag: Arc<AtomicBool>,
    ) {
        let kill_engine = Arc::clone(&self);
        let kill_handle = app_handle.clone();
        let kill_task_id = task_id.clone();
        let mut kill_stop_rx = stop_rx.clone();
        let kill_flag = Arc::clone(&stop_flag);
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::select! {
                    _ = kill_stop_rx.changed() => {
                        if *kill_stop_rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(80)) => {
                        if *kill_stop_rx.borrow() || !kill_engine.is_current_task(&kill_task_id) {
                            break;
                        }
                        if is_kill_switch_pressed() {
                            kill_flag.store(true, Ordering::SeqCst);
                            kill_engine.stop_task(
                                &kill_handle,
                                Some("Stopped by emergency shortcut (⌃⌥S)".to_string()),
                            );
                            exit_task_mode(&kill_handle);
                            break;
                        }
                    }
                }
            }
        });

        let initial_cfg = self.config();
        let initial_base_url = initial_cfg.resolved_base_url();
        if is_cloud_endpoint(&initial_base_url) && !initial_cfg.cloud_consent_accepted {
            let msg = "Ollama Cloud consent is required before sending screenshots. Accept cloud privacy disclosure in Task Companion or switch to Local Ollama in Settings.".to_string();
            self.finalize_task(
                &app_handle,
                &task_id,
                TaskPhase::Failed,
                "failed",
                msg.clone(),
                Some(msg),
            );
            show_tray_popover(&app_handle, false);
            return;
        }

        hide_tray_popover(&app_handle);
        if sleep_interruptible(Duration::from_millis(60), &mut stop_rx).await {
            return;
        }

        let routing = initial_cfg.models.clone();
        let max_steps = MAX_STEPS;
        let mut plan_steps: Vec<String>;
        // Postcondition per plan step, and which steps a check has already confirmed.
        let mut plan_checks: Vec<StepCheck> = Vec::new();
        let mut plan_verified: Vec<bool> = Vec::new();
        let mut done_check_rejected = false;
        let mut recent_steps: Vec<String> = Vec::new();
        let mut stalled_action_signatures: Vec<String> = Vec::new();
        let mut all_action_signatures: Vec<String> = Vec::new();
        let mut last_pointer_pos: Option<(f64, f64)> = None;
        let mut consecutive_agent_errors: u32 = 0;
        let mut total_model_retries: u32 = 0;
        let mut consecutive_skips: u32 = 0;
        let mut consecutive_stalls: u32 = 0;
        let mut consecutive_ok_turns: u32 = 0;
        let mut consecutive_waits: u32 = 0;
        let mut recovery_count: u32 = 0;
        let mut done_rejections: u32 = 0;
        let mut done_verify_errors: u32 = 0;
        let mut last_opened_url: Option<String> = None;
        let mut last_action_was_open_url = false;
        let mut cached_capture: Option<GroundedCapture>;
        let mut step_num: u32 = 0;
        let mut had_recent_cue = false;

        clear_pointer_cue(&app_handle);
        let initial_cap = match tokio::task::spawn_blocking(capture_and_ground_screen).await {
            Ok(Ok(cap)) => {
                emit_pointer_thinking(&app_handle, "Looking at your screen");
                cap
            }
            Ok(Err(err)) => {
                self.finalize_task(
                    &app_handle,
                    &task_id,
                    TaskPhase::Failed,
                    "failed",
                    err.to_string(),
                    Some(err.to_string()),
                );
                show_tray_popover(&app_handle, false);
                return;
            }
            Err(err) => {
                self.finalize_task(
                    &app_handle,
                    &task_id,
                    TaskPhase::Failed,
                    "failed",
                    err.to_string(),
                    Some(err.to_string()),
                );
                show_tray_popover(&app_handle, false);
                return;
            }
        };

        if initial_cap.active_window.is_system_locked {
            self.finalize_task(
                &app_handle,
                &task_id,
                TaskPhase::Stopped,
                "stopped",
                "Stopped because macOS screen locked".to_string(),
                None,
            );
            return;
        }

        if let Some(reason) = check_sensitive_capture_block(&initial_cap, &initial_base_url) {
            self.finalize_task(
                &app_handle,
                &task_id,
                TaskPhase::Stopped,
                "stopped",
                reason,
                None,
            );
            show_tray_popover(&app_handle, false);
            return;
        }

        if *stop_rx.borrow() || !self.is_current_task(&task_id) {
            return;
        }

        let initial_api_key = initial_cfg.resolved_api_key();
        self.set_active_stage(
            &app_handle,
            &task_id,
            TaskPhase::Classifying,
            "judge",
            judge_stage_model(&routing),
            Some("Judge model analyzing goal and screen...".to_string()),
        );

        let classify_ctx = ClassifyTaskContext {
            goal: goal.clone(),
            active_app: initial_cap.active_window.app_name.clone(),
            window_title: initial_cap.active_window.window_title.clone(),
            ocr_lines: initial_cap.target_map.formatted_lines.clone(),
            base64_jpeg: initial_cap.annotated_jpeg.clone(),
        };

        let mut clef_available = true;
        let (classification, judge_model_used) = match self
            .judge_classify(
                &app_handle,
                &task_id,
                &initial_base_url,
                &initial_api_key,
                &routing,
                classify_ctx,
                &mut clef_available,
            )
            .await
        {
            Ok(found) => found,
            Err(err) => {
                self.push_role_trace(
                    &app_handle,
                    &task_id,
                    "classify",
                    "judge",
                    &routing.judge_model,
                    "Heuristic classification fallback".to_string(),
                    format!("Model judge unavailable ({err}); using local classification."),
                    None,
                    "warning",
                );
                (fallback_classification(&goal), "local-heuristic".to_string())
            }
        };

        if *stop_rx.borrow() || !self.is_current_task(&task_id) {
            return;
        }

        let (actor_role, actor_model) = select_actor_for_classification(&classification, &routing);
        {
            let mut st = self.state.lock();
            if st.task_id.as_deref() == Some(&task_id) && st.phase.is_active() {
                st.classification = Some(classification.clone());
                st.active_app = initial_cap.active_window.app_name.clone();
            }
        }

        self.push_trace(
            &app_handle,
            &task_id,
            OrchestrationTraceEntry {
                id: Uuid::new_v4().to_string(),
                timestamp: Utc::now(),
                stage: "classify".to_string(),
                role: "judge".to_string(),
                model: judge_model_used.clone(),
                title: format!(
                    "Classified: {} ({}) -> {}",
                    classification.category, classification.complexity, actor_model
                ),
                content: classification.reasoning.clone(),
                step_number: None,
                status: "success".to_string(),
            },
        );

        let fast_plan = plan_without_planner(&classification, &goal);
        if fast_plan.is_none() {
            self.set_active_stage(
                &app_handle,
                &task_id,
                TaskPhase::Planning,
                "planner",
                &routing.planner_model,
                Some("Planner model building execution steps...".to_string()),
            );

            let plan_ctx = CreatePlanContext {
                goal: goal.clone(),
                category: classification.category.clone(),
                complexity: classification.complexity.clone(),
                judge_reasoning: classification.reasoning.clone(),
                active_app: initial_cap.active_window.app_name.clone(),
                window_title: initial_cap.active_window.window_title.clone(),
                ocr_lines: initial_cap.target_map.formatted_lines.clone(),
                base64_jpeg: initial_cap.annotated_jpeg.clone(),
            };

            let mut planner_model_used = routing.planner_model.clone();
            let plan_res = match self
                .client
                .create_task_plan(
                    &initial_base_url,
                    &initial_api_key,
                    &routing.planner_model,
                    plan_ctx.clone(),
                )
                .await
            {
                Ok(p) => Ok(p),
                Err(err) => {
                    if routing.planner_model != routing.vision_actor_model {
                        self.push_trace(
                            &app_handle,
                            &task_id,
                            OrchestrationTraceEntry {
                                id: Uuid::new_v4().to_string(),
                                timestamp: Utc::now(),
                                stage: "fallback".to_string(),
                                role: "planner".to_string(),
                                model: routing.planner_model.clone(),
                                title: "Planner model fallback".to_string(),
                                content: format!(
                                    "Planner {} failed ({}); retrying with {}.",
                                    routing.planner_model, err, routing.vision_actor_model
                                ),
                                step_number: None,
                                status: "warning".to_string(),
                            },
                        );
                        planner_model_used = routing.vision_actor_model.clone();
                        self.client
                            .create_task_plan(
                                &initial_base_url,
                                &initial_api_key,
                                &routing.vision_actor_model,
                                plan_ctx,
                            )
                            .await
                    } else {
                        Err(err)
                    }
                }
            };

            match plan_res {
                Ok(plan) => {
                    plan_steps = plan.steps.clone();
                    plan_checks = align_checks(plan.checks.clone(), plan_steps.len());
                    {
                        let mut st = self.state.lock();
                        if st.task_id.as_deref() == Some(&task_id) && st.phase.is_active() {
                            st.plan_steps = plan_steps.clone();
                        }
                    }
                    let summary = if plan.thinking.is_empty() {
                        plan_steps
                            .iter()
                            .enumerate()
                            .map(|(i, s)| format!("{}. {s}", i + 1))
                            .collect::<Vec<_>>()
                            .join(" | ")
                    } else {
                        format!(
                            "{} — {}",
                            plan.thinking,
                            plan_steps
                                .iter()
                                .enumerate()
                                .map(|(i, s)| format!("{}. {s}", i + 1))
                                .collect::<Vec<_>>()
                                .join(" | ")
                        )
                    };
                    self.push_trace(
                        &app_handle,
                        &task_id,
                        OrchestrationTraceEntry {
                            id: Uuid::new_v4().to_string(),
                            timestamp: Utc::now(),
                            stage: "plan".to_string(),
                            role: "planner".to_string(),
                            model: planner_model_used,
                            title: format!("Plan ready ({} steps)", plan_steps.len()),
                            content: summary,
                            step_number: None,
                            status: "success".to_string(),
                        },
                    );
                }
                Err(err) => {
                    plan_steps = planner_failure_plan(&classification, &goal);
                    {
                        let mut st = self.state.lock();
                        if st.task_id.as_deref() == Some(&task_id) && st.phase.is_active() {
                            st.plan_steps = plan_steps.clone();
                        }
                    }
                    self.push_trace(
                        &app_handle,
                        &task_id,
                        OrchestrationTraceEntry {
                            id: Uuid::new_v4().to_string(),
                            timestamp: Utc::now(),
                            stage: "plan".to_string(),
                            role: "planner".to_string(),
                            model: planner_model_used,
                            title: "Planner unavailable".to_string(),
                            content: format!("Planner failed ({err}); continuing with: {}.", plan_steps.join(" | ")),
                            step_number: None,
                            status: "warning".to_string(),
                        },
                    );
                }
            }
        } else {
            plan_steps = fast_plan.unwrap_or_default();
            {
                let mut st = self.state.lock();
                if st.task_id.as_deref() == Some(&task_id) && st.phase.is_active() {
                    st.plan_steps = plan_steps.clone();
                }
            }
            self.push_trace(
                &app_handle,
                &task_id,
                OrchestrationTraceEntry {
                    id: Uuid::new_v4().to_string(),
                    timestamp: Utc::now(),
                    stage: "plan".to_string(),
                    role: "judge".to_string(),
                    model: judge_model_used,
                    title: format!("Fast-path plan ({} steps)", plan_steps.len()),
                    content: plan_steps
                        .iter()
                        .enumerate()
                        .map(|(i, s)| format!("{}. {s}", i + 1))
                        .collect::<Vec<_>>()
                        .join(" | "),
                    step_number: None,
                    status: "success".to_string(),
                },
            );
        }

        if *stop_rx.borrow() || !self.is_current_task(&task_id) {
            return;
        }

        cached_capture = Some(initial_cap);
        self.set_active_stage(
            &app_handle,
            &task_id,
            TaskPhase::Running,
            actor_role,
            &actor_model,
            Some(format!("Running with {actor_model}...")),
        );

        while step_num < max_steps {
            if *stop_rx.borrow() || !self.is_current_task(&task_id) {
                return;
            }

            while *pause_rx.borrow() {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            return;
                        }
                    }
                    _ = pause_rx.changed() => {}
                }
            }

            if !self.is_current_task(&task_id) {
                return;
            }

            let cycle_cfg = self.config();
            let cycle_base_url = cycle_cfg.resolved_base_url();
            let cycle_api_key = cycle_cfg.resolved_api_key();

            let step_t0 = std::time::Instant::now();
            let before_cap_cached = cached_capture.is_some();
            let before_cap = match cached_capture.take() {
                Some(cap) => cap,
                None => {
                    if had_recent_cue {
                        clear_pointer_cue(&app_handle);
                        had_recent_cue = false;
                        if sleep_interruptible(Duration::from_millis(35), &mut stop_rx).await {
                            return;
                        }
                    }
                    let capture_res = tokio::task::spawn_blocking(capture_and_ground_screen).await;
                    match capture_res {
                        Ok(Ok(cap)) => {
                            emit_pointer_thinking(&app_handle, "Thinking");
                            cap
                        }
                        Ok(Err(err)) => {
                            self.finalize_task(
                                &app_handle,
                                &task_id,
                                TaskPhase::Failed,
                                "failed",
                                err.to_string(),
                                Some(err.to_string()),
                            );
                            show_tray_popover(&app_handle, false);
                            return;
                        }
                        Err(err) => {
                            self.finalize_task(
                                &app_handle,
                                &task_id,
                                TaskPhase::Failed,
                                "failed",
                                err.to_string(),
                                Some(err.to_string()),
                            );
                            show_tray_popover(&app_handle, false);
                            return;
                        }
                    }
                }
            };

            let t_captured = std::time::Instant::now();

            if before_cap.active_window.is_system_locked {
                self.finalize_task(
                    &app_handle,
                    &task_id,
                    TaskPhase::Stopped,
                    "stopped",
                    "Stopped because macOS screen locked".to_string(),
                    None,
                );
                return;
            }

            if let Some(reason) = check_sensitive_capture_block(&before_cap, &cycle_base_url) {
                self.finalize_task(
                    &app_handle,
                    &task_id,
                    TaskPhase::Stopped,
                    "stopped",
                    reason,
                    None,
                );
                show_tray_popover(&app_handle, false);
                return;
            }

            if *stop_rx.borrow() || !self.is_current_task(&task_id) {
                return;
            }

            self.set_active_stage(
                &app_handle,
                &task_id,
                TaskPhase::Running,
                actor_role,
                &actor_model,
                None,
            );

            let perception_warning = if before_cap.degraded_perception {
                Some(
                    "Accessibility or Screen Recording perception is degraded; rely carefully on coordinates and verify permissions."
                        .to_string(),
                )
            } else {
                None
            };

            let next_ctx = NextActionContext {
                goal: goal.clone(),
                task_category: classification.category.clone(),
                actor_role: actor_role.to_string(),
                plan_steps: actor_plan_lines(&plan_steps, &plan_checks, &plan_verified),
                step_number: step_num + 1,
                max_steps,
                active_app: before_cap.active_window.app_name.clone(),
                window_title: before_cap.active_window.window_title.clone(),
                screen_width: before_cap.screen_metrics.logical_width.round() as u32,
                screen_height: before_cap.screen_metrics.logical_height.round() as u32,
                ocr_lines: before_cap.target_map.formatted_lines.clone(),
                recent_steps: recent_steps.clone(),
                perception_warning,
                base64_jpeg: before_cap.annotated_jpeg.clone(),
            };

            let mut used_actor_model = actor_model.clone();
            let decision_res = match self
                .client
                .decide_next_action(
                    &cycle_base_url,
                    &cycle_api_key,
                    &actor_model,
                    next_ctx.clone(),
                )
                .await
            {
                Ok(d) => Ok(d),
                Err(err) if actor_model != routing.vision_actor_model => {
                    self.push_trace(
                        &app_handle,
                        &task_id,
                        OrchestrationTraceEntry {
                            id: Uuid::new_v4().to_string(),
                            timestamp: Utc::now(),
                            stage: "fallback".to_string(),
                            role: actor_role.to_string(),
                            model: actor_model.clone(),
                            title: format!("Actor fallback at step {}", step_num + 1),
                            content: format!(
                                "Model {} errored ({}); retrying with {}.",
                                actor_model, err, routing.vision_actor_model
                            ),
                            step_number: Some(step_num + 1),
                            status: "warning".to_string(),
                        },
                    );
                    used_actor_model = routing.vision_actor_model.clone();
                    self.client
                        .decide_next_action(
                            &cycle_base_url,
                            &cycle_api_key,
                            &routing.vision_actor_model,
                            next_ctx,
                        )
                        .await
                }
                Err(err) => Err(err),
            };

            let t_decided = std::time::Instant::now();
            let decision = match decision_res {
                Ok(d) => {
                    consecutive_agent_errors = 0;
                    d
                }
                Err(err) => {
                    consecutive_agent_errors += 1;
                    total_model_retries += 1;
                    let msg = err.to_string();
                    if consecutive_agent_errors < 3 && total_model_retries <= 8 {
                        let retry_rec = TaskStepRecord {
                            step_number: step_num,
                            timestamp: Utc::now(),
                            action_type: "agent_retry".to_string(),
                            description: "Retrying model response".to_string(),
                            narration: "Re-checking the screen...".to_string(),
                            status: "retrying".to_string(),
                            target_ocr_id: None,
                            target_x: None,
                            target_y: None,
                            verification_note: None,
                            model: Some(used_actor_model.clone()),
                            thought: Some(msg.clone()),
                        };
                        self.record_step(
                            &app_handle,
                            &task_id,
                            step_num,
                            0,
                            &before_cap.active_window.app_name,
                            retry_rec,
                        );
                        push_recent_step(
                            &mut recent_steps,
                            format!("Model error (retrying): {msg}"),
                        );
                        cached_capture = Some(before_cap);
                        if sleep_interruptible(Duration::from_millis(300), &mut stop_rx).await {
                            return;
                        }
                        continue;
                    }
                    self.finalize_task(
                        &app_handle,
                        &task_id,
                        TaskPhase::Failed,
                        "failed",
                        msg.clone(),
                        Some(msg),
                    );
                    show_tray_popover(&app_handle, false);
                    return;
                }
            };

            if *stop_rx.borrow() || !self.is_current_task(&task_id) {
                return;
            }

            let decision_thought = if decision.thought.is_empty() {
                decision.narration.clone()
            } else {
                decision.thought.clone()
            };
            self.push_trace(
                &app_handle,
                &task_id,
                OrchestrationTraceEntry {
                    id: Uuid::new_v4().to_string(),
                    timestamp: Utc::now(),
                    stage: "think".to_string(),
                    role: actor_role.to_string(),
                    model: used_actor_model.clone(),
                    title: format!("Step {} · {}", step_num + 1, decision.action_type),
                    content: decision_thought,
                    step_number: Some(step_num + 1),
                    status: "info".to_string(),
                },
            );

            if plan_steps.is_empty() && !decision.plan_steps.is_empty() {
                plan_steps = decision.plan_steps.clone();
                plan_checks.clear();
                plan_verified.clear();
                {
                    let mut st = self.state.lock();
                    if st.task_id.as_deref() == Some(&task_id) && st.phase.is_active() {
                        st.plan_steps = plan_steps.clone();
                        st.active_app = before_cap.active_window.app_name.clone();
                        st.phase = TaskPhase::Running;
                    }
                }
                let plan_snap = self.snapshot();
                update_tray_status_title(&app_handle, Some(&plan_snap));
                let _ = app_handle.emit("engine-snapshot", &plan_snap);
            } else {
                let mut st = self.state.lock();
                if st.task_id.as_deref() == Some(&task_id) && st.phase == TaskPhase::Planning {
                    st.phase = TaskPhase::Running;
                }
            }

            let metrics = before_cap.screen_metrics;
            let action_queue = build_turn_action_queue(decision);
            let queue_len = action_queue.len();

            let mut executed_count: u32 = 0;
            let mut last_executed_action: Option<AgentAction> = None;
            let mut last_action_desc = String::new();
            let mut last_action_output_note: Option<String> = None;
            let mut last_err_text: Option<String> = None;
            let mut last_cue_pos: (f64, f64) = (metrics.logical_width * 0.5, 56.0);
            let mut last_plan_idx: u32 = 0;
            let mut batch_repetition_warned = false;
            let mut turn_signatures: Vec<String> = Vec::new();
            let mut prev_action_changed_ui = false;
            let mut turn_needs_recapture = false;

            for (batch_idx, item_decision) in action_queue.into_iter().enumerate() {
                if step_num >= max_steps || *stop_rx.borrow() || !self.is_current_task(&task_id) {
                    break;
                }

                if batch_idx > 0 && prev_action_changed_ui {
                    let uses_screen_target = item_decision.target_ocr_id.is_some()
                        || item_decision.x_norm.is_some()
                        || item_decision.y_norm.is_some()
                        || item_decision.from_x_norm.is_some()
                        || matches!(
                            item_decision.action_type.as_str(),
                            "click" | "double_click" | "right_click" | "drag"
                        );
                    if uses_screen_target {
                        turn_needs_recapture = true;
                        break;
                    }
                }

                while *pause_rx.borrow() {
                    tokio::select! {
                        _ = stop_rx.changed() => {
                            if *stop_rx.borrow() {
                                return;
                            }
                        }
                        _ = pause_rx.changed() => {}
                    }
                }

                if !self.is_current_task(&task_id) {
                    return;
                }

                let resolved = match resolve_action_info_from_decision(
                    &item_decision,
                    &before_cap.target_map,
                    metrics,
                ) {
                    Ok(v) => v,
                    Err(reason) => {
                        consecutive_skips += 1;
                        let step_rec = TaskStepRecord {
                            step_number: step_num,
                            timestamp: Utc::now(),
                            action_type: item_decision.action_type.clone(),
                            description: format!("Invalid target: {reason}"),
                            narration: item_decision.narration.clone(),
                            status: "skipped".to_string(),
                            target_ocr_id: item_decision.target_ocr_id,
                            target_x: None,
                            target_y: None,
                            verification_note: Some(reason.clone()),
                            model: Some(used_actor_model.clone()),
                            thought: (!item_decision.thought.is_empty())
                                .then(|| item_decision.thought.clone()),
                        };
                        self.record_step(
                            &app_handle,
                            &task_id,
                            step_num,
                            item_decision.plan_step_index,
                            &before_cap.active_window.app_name,
                            step_rec,
                        );
                        push_recent_step(
                            &mut recent_steps,
                            format!(
                                "Action skipped: {reason}. Pick an exact [N] ID from Visible targets or valid x_norm/y_norm."
                            ),
                        );
                        if consecutive_skips >= 4 {
                            let msg = "Stopped after consecutive invalid or blocked actions.".to_string();
                            self.finalize_task(
                                &app_handle,
                                &task_id,
                                TaskPhase::Failed,
                                "failed",
                                msg.clone(),
                                Some(msg),
                            );
                            show_tray_popover(&app_handle, false);
                            return;
                        }
                        break;
                    }
                };

                let action = resolved.action;
                let (overlay_x, overlay_y) = resolved.overlay_pos;
                let target_dims = resolved.dims;
                let target_text = resolved.target_text;
                let target_is_interactive = resolved.target_is_interactive;
                let focus_click_point = resolved.focus_click_point;

                let action_label = action_type_label(&action).to_string();
                let action_desc = describe_action(&action);
                let is_terminal =
                    matches!(action, AgentAction::Done { .. } | AgentAction::Fail { .. });

                if !is_terminal
                    && is_duplicate_url_action(
                        &action,
                        last_opened_url.as_deref(),
                        last_action_was_open_url,
                    )
                {
                    consecutive_skips += 1;
                    let step_rec = TaskStepRecord {
                        step_number: step_num,
                        timestamp: Utc::now(),
                        action_type: action_label,
                        description: action_desc,
                        narration: "Already opened this URL—advancing instead of duplicating."
                            .to_string(),
                        status: "skipped".to_string(),
                        target_ocr_id: item_decision.target_ocr_id,
                        target_x: None,
                        target_y: None,
                        verification_note: Some("Duplicate URL entry blocked".to_string()),
                        model: Some(used_actor_model.clone()),
                        thought: (!item_decision.thought.is_empty())
                            .then(|| item_decision.thought.clone()),
                    };
                    self.record_step(
                        &app_handle,
                        &task_id,
                        step_num,
                        item_decision.plan_step_index,
                        &before_cap.active_window.app_name,
                        step_rec,
                    );
                    last_action_was_open_url = false;
                    push_recent_step(
                        &mut recent_steps,
                        "DUPLICATE URL BLOCKED: Already opened/entered this URL—wait or proceed to the next step (e.g. scroll or done)."
                            .to_string(),
                    );
                    if consecutive_skips >= 4 {
                        let msg = "Stopped after consecutive duplicate URL actions.".to_string();
                        self.finalize_task(
                            &app_handle,
                            &task_id,
                            TaskPhase::Failed,
                            "failed",
                            msg.clone(),
                            Some(msg),
                        );
                        show_tray_popover(&app_handle, false);
                        return;
                    }
                    break;
                }

                consecutive_skips = 0;

                let target_sig_part = target_text
                    .as_deref()
                    .map(|t| t.trim().to_ascii_lowercase())
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| {
                        let bx = ((overlay_x / metrics.logical_width.max(1.0)) * 20.0).round() as i32;
                        let by = ((overlay_y / metrics.logical_height.max(1.0)) * 20.0).round() as i32;
                        format!("{bx},{by}")
                    });
                let action_sig = format!("{action_label}|{target_sig_part}|{action_desc}");
                let mut repetition_warned = false;

                if !is_terminal {
                    let rep_level = if matches!(action, AgentAction::Wait { .. } | AgentAction::WaitFor { .. }) {
                        if consecutive_waits >= 6 {
                            RepetitionLevel::Abort
                        } else if consecutive_waits >= 4 {
                            RepetitionLevel::Warn
                        } else {
                            RepetitionLevel::None
                        }
                    } else {
                        let stalled_level =
                            detect_repetition_level(&stalled_action_signatures, &action_sig);
                        if stalled_level == RepetitionLevel::None
                            && !is_naturally_repeatable_action(&action)
                            && detect_progressing_cycle_abort(&all_action_signatures, &action_sig)
                        {
                            RepetitionLevel::Abort
                        } else {
                            stalled_level
                        }
                    };

                    match rep_level {
                        RepetitionLevel::Abort => {
                            step_num += 1;
                            let msg = if matches!(action, AgentAction::Wait { .. } | AgentAction::WaitFor { .. }) {
                                "Stopped: waited repeatedly without the page or app changing."
                                    .to_string()
                            } else {
                                "Stopped: repeated the same action without making progress."
                                    .to_string()
                            };
                            let cue = PointerCuePayload {
                                id: Uuid::new_v4().to_string(),
                                message: msg.clone(),
                                action_badge: "Loop Stopped".to_string(),
                                target_x: metrics.logical_width * 0.5,
                                target_y: 56.0,
                                target_width: None,
                                target_height: None,
                                target_ocr_id: None,
                                step_number: step_num,
                                is_acting: false,
                                show_pointer: false,
                                dismiss_after_ms: 4200,
                            };
                            let _ = emit_pointer_cue(&app_handle, cue);
                            let step_rec = TaskStepRecord {
                                step_number: step_num,
                                timestamp: Utc::now(),
                                action_type: action_label,
                                description: action_desc,
                                narration: msg.clone(),
                                status: "failed".to_string(),
                                target_ocr_id: item_decision.target_ocr_id,
                                target_x: None,
                                target_y: None,
                                verification_note: Some("Loop abort".to_string()),
                                model: Some(used_actor_model.clone()),
                                thought: (!item_decision.thought.is_empty())
                                    .then(|| item_decision.thought.clone()),
                            };
                            self.record_step(
                                &app_handle,
                                &task_id,
                                step_num,
                                item_decision.plan_step_index,
                                &before_cap.active_window.app_name,
                                step_rec,
                            );
                            self.finalize_task(
                                &app_handle,
                                &task_id,
                                TaskPhase::Failed,
                                "failed",
                                msg.clone(),
                                Some(msg),
                            );
                            show_tray_popover(&app_handle, false);
                            return;
                        }
                        RepetitionLevel::Warn => {
                            repetition_warned = true;
                            batch_repetition_warned = true;
                            push_recent_step(
                                &mut recent_steps,
                                "LOOP WARNING: You repeated this action without changing the UI. Use open_url with app_name, paste_text with replace=true, or press_key cmd+l."
                                    .to_string(),
                            );
                        }
                        RepetitionLevel::None => {}
                    }
                }

                step_num += 1;
                last_plan_idx = item_decision.plan_step_index;

                let has_explicit_target = item_decision.target_ocr_id.is_some()
                    || (item_decision.x_norm.is_some() && item_decision.y_norm.is_some())
                    || (item_decision.from_x_norm.is_some() && item_decision.from_y_norm.is_some());
                let show_pointer =
                    matches!(action, AgentAction::Click { .. } | AgentAction::Drag { .. })
                        || (matches!(action, AgentAction::Scroll { .. }) && has_explicit_target);

                let (cue_x, cue_y) = if show_pointer {
                    last_pointer_pos = Some((overlay_x, overlay_y));
                    (overlay_x, overlay_y)
                } else {
                    match last_pointer_pos {
                        Some((lx, ly)) => (
                            lx.clamp(180.0, (metrics.logical_width - 180.0).max(180.0)),
                            ly.clamp(44.0, (metrics.logical_height - 120.0).max(44.0)),
                        ),
                        None => (metrics.logical_width * 0.5, 56.0),
                    }
                };
                last_cue_pos = (cue_x, cue_y);

                let (target_width, target_height) = if show_pointer {
                    match target_dims {
                        Some((w, h)) => (Some(w), Some(h)),
                        None => (None, None),
                    }
                } else {
                    (None, None)
                };

                match &action {
                    AgentAction::Done { summary } => {
                        let final_check = plan_checks
                            .get(plan_steps.len().saturating_sub(1))
                            .cloned()
                            .unwrap_or_default();
                        let done_gate = if routing.enable_judge_verification {
                            let outcome = evaluate_check(
                                &final_check,
                                &CheckObservation {
                                    app_name: &before_cap.active_window.app_name,
                                    window_title: &before_cap.active_window.window_title,
                                    screen_lines: &before_cap.target_map.formatted_lines,
                                },
                            );
                            done_check_gate(&final_check, outcome, done_check_rejected)
                        } else {
                            DoneGate::Accept
                        };

                        if done_gate == DoneGate::Reject {
                            done_check_rejected = true;
                            let note = format!(
                                "Plan check not met yet: {}.",
                                final_check.describe()
                            );
                            self.push_role_trace(
                                &app_handle,
                                &task_id,
                                "verify",
                                "check",
                                "local",
                                "Completion check failed".to_string(),
                                note.clone(),
                                Some(step_num),
                                "warning",
                            );
                            push_recent_step(
                                &mut recent_steps,
                                format!("DONE REJECTED: {note} Finish that, or verify it on screen before returning done."),
                            );
                            let step_rec = TaskStepRecord {
                                step_number: step_num,
                                timestamp: Utc::now(),
                                action_type: action_label,
                                description: action_desc,
                                narration: item_decision.narration.clone(),
                                status: "retrying".to_string(),
                                target_ocr_id: item_decision.target_ocr_id,
                                target_x: Some(cue_x),
                                target_y: Some(cue_y),
                                verification_note: Some(note),
                                model: Some(used_actor_model.clone()),
                                thought: (!item_decision.thought.is_empty())
                                    .then(|| item_decision.thought.clone()),
                            };
                            self.record_step(
                                &app_handle,
                                &task_id,
                                step_num,
                                item_decision.plan_step_index,
                                &before_cap.active_window.app_name,
                                step_rec,
                            );
                            break;
                        }
                        if routing.enable_judge_verification && done_gate == DoneGate::Accept {
                            self.push_role_trace(
                                &app_handle,
                                &task_id,
                                "verify",
                                "check",
                                "local",
                                "Completion verified by plan check".to_string(),
                                final_check.describe(),
                                Some(step_num),
                                "success",
                            );
                        }

                        if done_gate == DoneGate::AskJudge {
                            self.set_active_stage(
                                &app_handle,
                                &task_id,
                                TaskPhase::Verifying,
                                "judge",
                                judge_stage_model(&routing),
                                Some("Judge verifying task completion...".to_string()),
                            );
                            let verify_ctx = VerifyStepContext {
                                goal: goal.clone(),
                                step_number: step_num,
                                action_description: action_desc.clone(),
                                expected_narration: summary.clone(),
                                before_app: before_cap.active_window.app_name.clone(),
                                after_app: before_cap.active_window.app_name.clone(),
                                before_title: before_cap.active_window.window_title.clone(),
                                after_title: before_cap.active_window.window_title.clone(),
                                visual_diff_pct: 0.0,
                                action_output: Some(summary.clone()),
                                visible_targets: before_cap.target_map.formatted_lines.clone(),
                                after_base64_jpeg: before_cap.annotated_jpeg.clone(),
                            };
                            let judge_res = self
                                .judge_verify(
                                    &app_handle,
                                    &task_id,
                                    &cycle_base_url,
                                    &cycle_api_key,
                                    &routing,
                                    verify_ctx,
                                    true,
                                    &mut clef_available,
                                )
                                .await;

                            match judge_res {
                                Ok((ver, judge_ver_model)) => {
                                    done_verify_errors = 0;
                                    if !ver.goal_achieved {
                                        done_rejections += 1;
                                        let hint = ver
                                            .recovery_hint
                                            .clone()
                                            .unwrap_or_else(|| {
                                                "Continue working on the remaining goal.".to_string()
                                            });
                                        self.push_trace(
                                            &app_handle,
                                            &task_id,
                                            OrchestrationTraceEntry {
                                                id: Uuid::new_v4().to_string(),
                                                timestamp: Utc::now(),
                                                stage: "verify".to_string(),
                                                role: "judge".to_string(),
                                                model: judge_ver_model,
                                                title: format!(
                                                    "Judge rejected completion (check #{done_rejections})"
                                                ),
                                                content: format!("{} Hint: {}", ver.observation, hint),
                                                step_number: Some(step_num),
                                                status: "warning".to_string(),
                                            },
                                        );
                                        if done_rejections >= 3 {
                                            let fail_msg = format!(
                                                "Completion rejected by Judge: {}",
                                                ver.observation
                                            );
                                            self.finalize_task(
                                                &app_handle,
                                                &task_id,
                                                TaskPhase::Failed,
                                                "unverified",
                                                fail_msg.clone(),
                                                Some(fail_msg),
                                            );
                                            show_tray_popover(&app_handle, false);
                                            return;
                                        }
                                        push_recent_step(
                                            &mut recent_steps,
                                            format!(
                                                "JUDGE VERIFICATION REJECTED DONE: {}. Hint: {}. Continue until goal is actually complete.",
                                                ver.observation, hint
                                            ),
                                        );
                                        let step_rec = TaskStepRecord {
                                            step_number: step_num,
                                            timestamp: Utc::now(),
                                            action_type: action_label,
                                            description: action_desc,
                                            narration: item_decision.narration.clone(),
                                            status: "retrying".to_string(),
                                            target_ocr_id: item_decision.target_ocr_id,
                                            target_x: Some(cue_x),
                                            target_y: Some(cue_y),
                                            verification_note: Some(format!(
                                                "Judge rejected Done: {}",
                                                ver.observation
                                            )),
                                            model: Some(used_actor_model.clone()),
                                            thought: (!item_decision.thought.is_empty())
                                                .then(|| item_decision.thought.clone()),
                                        };
                                        self.record_step(
                                            &app_handle,
                                            &task_id,
                                            step_num,
                                            item_decision.plan_step_index,
                                            &before_cap.active_window.app_name,
                                            step_rec,
                                        );
                                        self.set_active_stage(
                                            &app_handle,
                                            &task_id,
                                            TaskPhase::Running,
                                            actor_role,
                                            &actor_model,
                                            None,
                                        );
                                        break;
                                    }
                                    self.push_trace(
                                        &app_handle,
                                        &task_id,
                                        OrchestrationTraceEntry {
                                            id: Uuid::new_v4().to_string(),
                                            timestamp: Utc::now(),
                                            stage: "verify".to_string(),
                                            role: "judge".to_string(),
                                            model: judge_ver_model,
                                            title: "Judge confirmed goal completion".to_string(),
                                            content: ver.observation,
                                            step_number: Some(step_num),
                                            status: "success".to_string(),
                                        },
                                    );
                                }
                                Err(err) => {
                                    done_verify_errors += 1;
                                    self.push_trace(
                                        &app_handle,
                                        &task_id,
                                        OrchestrationTraceEntry {
                                            id: Uuid::new_v4().to_string(),
                                            timestamp: Utc::now(),
                                            stage: "verify".to_string(),
                                            role: "judge".to_string(),
                                            model: judge_stage_model(&routing).to_string(),
                                            title: "Judge completion check failed".to_string(),
                                            content: err.to_string(),
                                            step_number: Some(step_num),
                                            status: "error".to_string(),
                                        },
                                    );
                                    if done_verify_errors >= 2 {
                                        let fail_msg = format!(
                                            "Could not verify task completion: {err}"
                                        );
                                        self.finalize_task(
                                            &app_handle,
                                            &task_id,
                                            TaskPhase::Failed,
                                            "unverified",
                                            fail_msg.clone(),
                                            Some(fail_msg),
                                        );
                                        show_tray_popover(&app_handle, false);
                                        return;
                                    }
                                    push_recent_step(
                                        &mut recent_steps,
                                        format!("Judge verification error ({err}); verify screen before finishing."),
                                    );
                                    self.set_active_stage(
                                        &app_handle,
                                        &task_id,
                                        TaskPhase::Running,
                                        actor_role,
                                        &actor_model,
                                        None,
                                    );
                                    break;
                                }
                            }
                        }

                        let reply = self
                            .final_user_response(
                                &app_handle,
                                &task_id,
                                &cycle_base_url,
                                &cycle_api_key,
                                &routing,
                                &goal,
                                "completed",
                                summary.clone(),
                                &recent_steps,
                            )
                            .await;
                        if *stop_rx.borrow() || !self.is_current_task(&task_id) {
                            return;
                        }

                        let cue = PointerCuePayload {
                            id: Uuid::new_v4().to_string(),
                            message: reply.clone(),
                            action_badge: "Done".to_string(),
                            target_x: cue_x,
                            target_y: cue_y,
                            target_width: None,
                            target_height: None,
                            target_ocr_id: None,
                            step_number: step_num,
                            is_acting: false,
                            show_pointer: false,
                            dismiss_after_ms: 4200,
                        };
                        let _ = emit_pointer_cue(&app_handle, cue);

                        let step_rec = TaskStepRecord {
                            step_number: step_num,
                            timestamp: Utc::now(),
                            action_type: action_label,
                            description: action_desc,
                            narration: item_decision.narration.clone(),
                            status: "done".to_string(),
                            target_ocr_id: item_decision.target_ocr_id,
                            target_x: Some(cue_x),
                            target_y: Some(cue_y),
                            verification_note: Some("Task marked complete".to_string()),
                            model: Some(used_actor_model.clone()),
                            thought: (!item_decision.thought.is_empty())
                                .then(|| item_decision.thought.clone()),
                        };
                        self.record_step(
                            &app_handle,
                            &task_id,
                            step_num,
                            item_decision.plan_step_index,
                            &before_cap.active_window.app_name,
                            step_rec,
                        );
                        self.finalize_task(
                            &app_handle,
                            &task_id,
                            TaskPhase::Completed,
                            "completed",
                            reply,
                            None,
                        );
                        show_tray_popover(&app_handle, false);
                        return;
                    }
                    AgentAction::Fail { reason } => {
                        let reply = self
                            .final_user_response(
                                &app_handle,
                                &task_id,
                                &cycle_base_url,
                                &cycle_api_key,
                                &routing,
                                &goal,
                                "failed",
                                reason.clone(),
                                &recent_steps,
                            )
                            .await;
                        if *stop_rx.borrow() || !self.is_current_task(&task_id) {
                            return;
                        }
                        let cue = PointerCuePayload {
                            id: Uuid::new_v4().to_string(),
                            message: reply.clone(),
                            action_badge: "Blocked".to_string(),
                            target_x: cue_x,
                            target_y: cue_y,
                            target_width: None,
                            target_height: None,
                            target_ocr_id: None,
                            step_number: step_num,
                            is_acting: false,
                            show_pointer: false,
                            dismiss_after_ms: 4200,
                        };
                        let _ = emit_pointer_cue(&app_handle, cue);

                        let step_rec = TaskStepRecord {
                            step_number: step_num,
                            timestamp: Utc::now(),
                            action_type: action_label,
                            description: action_desc,
                            narration: item_decision.narration.clone(),
                            status: "failed".to_string(),
                            target_ocr_id: item_decision.target_ocr_id,
                            target_x: Some(cue_x),
                            target_y: Some(cue_y),
                            verification_note: Some(reason.clone()),
                            model: Some(used_actor_model.clone()),
                            thought: (!item_decision.thought.is_empty())
                                .then(|| item_decision.thought.clone()),
                        };
                        self.record_step(
                            &app_handle,
                            &task_id,
                            step_num,
                            item_decision.plan_step_index,
                            &before_cap.active_window.app_name,
                            step_rec,
                        );
                        self.finalize_task(
                            &app_handle,
                            &task_id,
                            TaskPhase::Failed,
                            "failed",
                            reply,
                            Some(reason.clone()),
                        );
                        show_tray_popover(&app_handle, false);
                        return;
                    }
                    _ => {}
                }

                if show_pointer {
                    sync_overlay_to_metrics(&app_handle, metrics);
                }
                let cue = PointerCuePayload {
                    id: Uuid::new_v4().to_string(),
                    message: item_decision.narration.clone(),
                    action_badge: action_badge_text(&action).to_string(),
                    target_x: cue_x,
                    target_y: cue_y,
                    target_width,
                    target_height,
                    target_ocr_id: if show_pointer {
                        item_decision.target_ocr_id
                    } else {
                        None
                    },
                    step_number: step_num,
                    is_acting: show_pointer,
                    show_pointer,
                    dismiss_after_ms: 2800,
                };
                let _ = emit_pointer_cue(&app_handle, cue);
                had_recent_cue = true;

                {
                    let mut st = self.state.lock();
                    if st.task_id.as_deref() == Some(&task_id) && st.phase.is_active() {
                        st.phase = TaskPhase::Running;
                        st.current_step = step_num;
                        st.active_plan_index = item_decision.plan_step_index;
                        st.active_app = before_cap.active_window.app_name.clone();
                        st.last_narration = item_decision.narration.clone();
                    }
                }
                let snap = self.snapshot();
                update_tray_status_title(&app_handle, Some(&snap));
                let _ = app_handle.emit("engine-snapshot", &snap);

                let current_active_app = if batch_idx == 0 {
                    before_cap.active_window.app_name.clone()
                } else {
                    tokio::task::spawn_blocking(read_active_window_metadata)
                        .await
                        .map(|w| w.app_name)
                        .unwrap_or_else(|_| before_cap.active_window.app_name.clone())
                };

                let mut confirmed_after_prompt = false;
                if CONFIRM_RISKY_ACTIONS {
                    let risk_ctx = ActionRiskContext {
                        narration: &item_decision.narration,
                        target_text: target_text.as_deref(),
                        active_app: &current_active_app,
                        goal: &goal,
                        model_flagged: item_decision.requires_confirmation,
                    };
                    if let Some(risk_reason) = assess_action_risk(&action, risk_ctx) {
                        let conf_id = Uuid::new_v4().to_string();
                        let (tx, rx) = oneshot::channel();
                        *self.confirm_tx.lock() = Some((conf_id.clone(), tx));
                        let (target_app, target_url) = match &action {
                            AgentAction::OpenApp { app_name } | AgentAction::FocusApp { app_name } => {
                                (Some(app_name.clone()), None)
                            }
                            AgentAction::OpenUrl { url, app_name } => {
                                (app_name.clone(), Some(url.clone()))
                            }
                            AgentAction::TypeText { .. }
                            | AgentAction::PasteText { .. }
                            | AgentAction::PressKey { .. }
                            | AgentAction::Click { .. } => {
                                ((!current_active_app.is_empty()).then(|| current_active_app.clone()), None)
                            }
                            _ => (None, None),
                        };

                        {
                            let mut st = self.state.lock();
                            if st.task_id.as_deref() != Some(&task_id) || !st.phase.is_active() {
                                return;
                            }
                            st.phase = TaskPhase::AwaitingConfirmation;
                            st.pending_confirmation = Some(PendingConfirmation {
                                id: conf_id.clone(),
                                step_number: step_num,
                                action_type: action_label.clone(),
                                description: action_desc.clone(),
                                narration: item_decision.narration.clone(),
                                reason: risk_reason,
                                full_payload: full_action_payload(&action),
                                target_app,
                                target_url,
                                expires_at: Some(
                                    Utc::now() + chrono::Duration::seconds(CONFIRMATION_TIMEOUT_SECS),
                                ),
                            });
                        }
                        let snap = self.snapshot();
                        update_tray_status_title(&app_handle, Some(&snap));
                        let _ = app_handle.emit("engine-snapshot", &snap);
                        show_tray_popover(&app_handle, false);

                        let approved = tokio::select! {
                            _ = stop_rx.changed() => {
                                if *stop_rx.borrow() {
                                    return;
                                }
                                false
                            }
                            _ = tokio::time::sleep(Duration::from_secs(CONFIRMATION_TIMEOUT_SECS as u64)) => {
                                let mut cg = self.confirm_tx.lock();
                                if cg.as_ref().is_some_and(|(id, _)| id == &conf_id) {
                                    let _ = cg.take();
                                }
                                false
                            }
                            res = rx => res.unwrap_or(false)
                        };

                        if *stop_rx.borrow() || !self.is_current_task(&task_id) {
                            return;
                        }

                        if !approved {
                            {
                                let mut st = self.state.lock();
                                st.pending_confirmation = None;
                                if st.phase == TaskPhase::AwaitingConfirmation {
                                    st.phase = TaskPhase::Running;
                                }
                            }
                            let step_rec = TaskStepRecord {
                                step_number: step_num,
                                timestamp: Utc::now(),
                                action_type: action_label,
                                description: action_desc.clone(),
                                narration: item_decision.narration.clone(),
                                status: "denied".to_string(),
                                target_ocr_id: item_decision.target_ocr_id,
                                target_x: Some(cue_x),
                                target_y: Some(cue_y),
                                verification_note: Some("Denied by user or timed out".to_string()),
                                model: Some(used_actor_model.clone()),
                                thought: (!item_decision.thought.is_empty())
                                    .then(|| item_decision.thought.clone()),
                            };
                            self.record_step(
                                &app_handle,
                                &task_id,
                                step_num,
                                item_decision.plan_step_index,
                                &before_cap.active_window.app_name,
                                step_rec,
                            );
                            push_recent_step(
                                &mut recent_steps,
                                format!("Step {step_num} ({action_desc}) was denied by user"),
                            );
                            hide_tray_popover(&app_handle);
                            break;
                        }

                        confirmed_after_prompt = true;
                        hide_tray_popover(&app_handle);
                        if sleep_interruptible(Duration::from_millis(150), &mut stop_rx).await {
                            return;
                        }
                    }
                }

                let is_keyboard_action = matches!(
                    action,
                    AgentAction::TypeText { .. }
                        | AgentAction::PasteText { .. }
                        | AgentAction::PressKey { .. }
                );
                // Our tray is a non-activating panel: it can hold keyboard focus while the
                // target app is still frontmost, so the app-name check alone can't detect it.
                let companion_has_focus =
                    is_keyboard_action && companion_window_is_key(&app_handle);
                if companion_has_focus {
                    hide_tray_popover(&app_handle);
                }
                if (confirmed_after_prompt || companion_has_focus)
                    && is_keyboard_action
                    && !current_active_app.is_empty()
                    && current_active_app != "Unknown"
                {
                    let now_win = tokio::task::spawn_blocking(read_active_window_metadata)
                        .await
                        .ok();
                    if companion_has_focus
                        || now_win
                            .as_ref()
                            .is_some_and(|w| !w.app_name.eq_ignore_ascii_case(&current_active_app))
                    {
                        let refocus = AgentAction::FocusApp {
                            app_name: current_active_app.clone(),
                        };
                        let stop_c = Arc::clone(&stop_flag);
                        let _ = tokio::task::spawn_blocking(move || {
                            execute_action(&refocus, metrics, &stop_c)
                        })
                        .await;
                        if sleep_interruptible(Duration::from_millis(120), &mut stop_rx).await {
                            return;
                        }
                    }
                }

                if show_pointer
                    && sleep_interruptible(Duration::from_millis(50), &mut stop_rx).await
                {
                    return;
                }
                if !self.is_current_task(&task_id) {
                    return;
                }

                let is_mouse_action = matches!(
                    action,
                    AgentAction::Click { .. } | AgentAction::Drag { .. } | AgentAction::Scroll { .. }
                ) || focus_click_point.is_some();
                if is_mouse_action {
                    set_hud_ignores_mouse_events(&app_handle, true);
                }

                if let Some((fx, fy)) = focus_click_point {
                    let focus_click = AgentAction::Click {
                        x: fx,
                        y: fy,
                        button: MouseButtonKind::Left,
                        double: false,
                    };
                    let stop_c = Arc::clone(&stop_flag);
                    let _ = tokio::task::spawn_blocking(move || {
                        execute_action(&focus_click, metrics, &stop_c)
                    })
                    .await;
                    if sleep_interruptible(Duration::from_millis(60), &mut stop_rx).await {
                        set_hud_ignores_mouse_events(&app_handle, false);
                        return;
                    }
                }

                let action_for_exec = action.clone();
                let stop_for_exec = Arc::clone(&stop_flag);
                let active_pid = before_cap.active_window.process_id;
                let expected_label_for_ax = target_text.clone();
                let exec_res = if let AgentAction::WaitFor { check, timeout_ms } = &action {
                    Ok(wait_for_check(check, *timeout_ms, &mut stop_rx).await)
                } else {
                    tokio::task::spawn_blocking(move || {
                    if let AgentAction::Click {
                        x,
                        y,
                        button: MouseButtonKind::Left,
                        double: false,
                    } = &action_for_exec
                    {
                        if target_is_interactive
                            && try_ax_press_at_position(
                                active_pid,
                                *x,
                                *y,
                                expected_label_for_ax.as_deref(),
                            )
                        {
                            return Ok(crate::automation::ActionExecutionOutput {
                                note: Some("Activated via Accessibility AXPress".to_string()),
                            });
                        }
                    }
                    execute_action(&action_for_exec, metrics, &stop_for_exec)
                    })
                    .await
                };

                if is_mouse_action {
                    set_hud_ignores_mouse_events(&app_handle, false);
                }

                let (step_status, action_output_note, err_text) = match exec_res {
                    Ok(Ok(out)) => ("executed".to_string(), out.note, None),
                    Ok(Err(AutomationError::Cancelled)) => return,
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        if matches!(err, AutomationError::AccessibilityPermissionDenied) {
                            let step_rec = TaskStepRecord {
                                step_number: step_num,
                                timestamp: Utc::now(),
                                action_type: action_label,
                                description: action_desc,
                                narration: item_decision.narration.clone(),
                                status: "failed".to_string(),
                                target_ocr_id: item_decision.target_ocr_id,
                                target_x: Some(cue_x),
                                target_y: Some(cue_y),
                                verification_note: Some(msg.clone()),
                                model: Some(used_actor_model.clone()),
                                thought: (!item_decision.thought.is_empty())
                                    .then(|| item_decision.thought.clone()),
                            };
                            self.record_step(
                                &app_handle,
                                &task_id,
                                step_num,
                                item_decision.plan_step_index,
                                &before_cap.active_window.app_name,
                                step_rec,
                            );
                            self.finalize_task(
                                &app_handle,
                                &task_id,
                                TaskPhase::Failed,
                                "failed",
                                msg.clone(),
                                Some(msg),
                            );
                            show_tray_popover(&app_handle, false);
                            return;
                        }
                        ("failed".to_string(), None, Some(msg))
                    }
                    Err(err) => ("failed".to_string(), None, Some(err.to_string())),
                };

                if err_text.is_none() {
                    if let AgentAction::OpenUrl { url, .. } = &action {
                        last_opened_url = Some(normalize_url_for_dedup(url));
                        last_action_was_open_url = true;
                    } else {
                        last_action_was_open_url = false;
                    }
                } else {
                    last_action_was_open_url = false;
                }

                let persisted_note = if matches!(action, AgentAction::ReadClipboard) && err_text.is_none() {
                    Some("Clipboard read (content redacted from history)".to_string())
                } else {
                    err_text.clone().or_else(|| action_output_note.clone())
                };

                let step_rec = TaskStepRecord {
                    step_number: step_num,
                    timestamp: Utc::now(),
                    action_type: action_label,
                    description: action_desc.clone(),
                    narration: item_decision.narration.clone(),
                    status: step_status.clone(),
                    target_ocr_id: item_decision.target_ocr_id,
                    target_x: Some(cue_x),
                    target_y: Some(cue_y),
                    verification_note: persisted_note,
                    model: Some(used_actor_model.clone()),
                    thought: (!item_decision.thought.is_empty())
                        .then(|| item_decision.thought.clone()),
                };
                self.record_step(
                    &app_handle,
                    &task_id,
                    step_num,
                    item_decision.plan_step_index,
                    &before_cap.active_window.app_name,
                    step_rec,
                );
                all_action_signatures.push(action_sig.clone());
                turn_signatures.push(action_sig);
                if matches!(action, AgentAction::Wait { .. } | AgentAction::WaitFor { .. }) {
                    consecutive_waits += 1;
                } else {
                    consecutive_waits = 0;
                }

                prev_action_changed_ui = matches!(
                    action,
                    AgentAction::OpenApp { .. }
                        | AgentAction::FocusApp { .. }
                        | AgentAction::OpenUrl { .. }
                        | AgentAction::OpenPath { .. }
                        | AgentAction::Click { .. }
                        | AgentAction::Drag { .. }
                );

                executed_count += 1;
                last_executed_action = Some(action.clone());
                last_action_desc = action_desc.clone();
                last_action_output_note = action_output_note.clone();
                last_err_text = err_text.clone();

                if err_text.is_some()
                    || matches!(
                        action,
                        AgentAction::Wait { .. }
                            | AgentAction::WaitFor { .. }
                            | AgentAction::ReadClipboard
                    )
                {
                    break;
                }

                if batch_idx + 1 < queue_len && step_num < max_steps {
                    if adaptive_inter_batch_settle(
                        &action,
                        &before_cap.active_window,
                        &mut stop_rx,
                    )
                    .await
                    {
                        return;
                    }
                    if repetition_warned {
                        break;
                    }
                }
            }

            if executed_count == 0 {
                cached_capture = if turn_needs_recapture {
                    None
                } else {
                    Some(before_cap)
                };
                continue;
            }

            let Some(last_action) = last_executed_action else {
                cached_capture = Some(before_cap);
                continue;
            };

            if executed_count == 1
                && matches!(last_action, AgentAction::ReadClipboard)
                && last_err_text.is_none()
            {
                let note = last_action_output_note
                    .clone()
                    .unwrap_or_else(|| "Clipboard read".to_string());
                self.update_last_step_verification(
                    &app_handle,
                    &task_id,
                    step_num,
                    "verified",
                    "Clipboard read (content redacted from history)".to_string(),
                );
                push_recent_step(
                    &mut recent_steps,
                    format!("Step {step_num} ({last_action_desc}) -> ok: {note}"),
                );
                consecutive_stalls = 0;
                cached_capture = Some(before_cap);
                continue;
            }

            if matches!(last_action, AgentAction::Wait { .. }) {
                cached_capture = None;
                push_recent_step(
                    &mut recent_steps,
                    format!(
                        "Step {step_num} ({last_action_desc}) in \"{}\"",
                        before_cap.active_window.window_title
                    ),
                );
                continue;
            }

            let t_executed = std::time::Instant::now();
            if wait_until_screen_stable(
                &before_cap.thumbnail,
                &last_action,
                &before_cap.active_window,
                STEP_DELAY_MS,
                &mut stop_rx,
            )
            .await
            {
                return;
            }
            if !self.is_current_task(&task_id) {
                return;
            }

            if had_recent_cue {
                clear_pointer_cue(&app_handle);
                had_recent_cue = false;
                if sleep_interruptible(Duration::from_millis(35), &mut stop_rx).await {
                    return;
                }
            }

            let t_settled = std::time::Instant::now();
            let after_cap = match tokio::task::spawn_blocking(capture_and_ground_screen).await {
                Ok(Ok(cap)) => {
                    emit_pointer_thinking(&app_handle, "Checking result");
                    cap
                }
                Ok(Err(_)) | Err(_) => {
                    push_recent_step(
                        &mut recent_steps,
                        format!(
                            "Step {step_num} ({last_action_desc}) in \"{}\"",
                            before_cap.active_window.window_title
                        ),
                    );
                    continue;
                }
            };

            {
                let t_after = std::time::Instant::now();
                let timing = StepTiming {
                    capture_ms: ms_between(step_t0, t_captured),
                    capture_cached: before_cap_cached,
                    decide_ms: ms_between(t_captured, t_decided),
                    execute_ms: ms_between(t_decided, t_executed),
                    settle_ms: ms_between(t_executed, t_settled),
                    after_capture_ms: ms_between(t_settled, t_after),
                    total_ms: ms_between(step_t0, t_after),
                };
                let summary = timing.summary();
                eprintln!("[roso timing] step {step_num}: {summary}");
                self.push_role_trace(
                    &app_handle,
                    &task_id,
                    "timing",
                    "harness",
                    &used_actor_model,
                    format!("Step {step_num} took {}", format_ms(timing.total_ms)),
                    summary,
                    Some(step_num),
                    "info",
                );
            }

            let visual_diff_pct =
                compute_thumbnail_diff_ratio(&before_cap.thumbnail, &after_cap.thumbnail) * 100.0;
            let focused_value_changed = before_cap.focused_value != after_cap.focused_value;
            let action_output_changed = matches!(
                last_action,
                AgentAction::ReadClipboard | AgentAction::WaitFor { .. }
            ) && last_action_output_note.is_some();

            let local_ver = evaluate_local_verification(
                &before_cap.active_window,
                &after_cap.active_window,
                visual_diff_pct,
                focused_value_changed,
                if action_output_changed {
                    last_action_output_note.as_deref()
                } else {
                    None
                },
                last_err_text.as_deref(),
            );

            self.update_last_step_verification(
                &app_handle,
                &task_id,
                step_num,
                local_ver.step_status,
                local_ver.note.clone(),
            );

            let mut effective_stalled = local_ver.step_stalled;
            let mut judge_needs_recovery = false;
            let mut judge_recovery_hint: Option<String> = None;
            let mut verification_summary = local_ver.note.clone();

            // Cheapest check first: the current plan step's postcondition, evaluated locally.
            let step_idx = last_plan_idx as usize;
            let step_check = plan_checks.get(step_idx).cloned().unwrap_or_default();
            let already_verified = plan_verified.get(step_idx).copied().unwrap_or(false);
            let check_passed = !step_check.is_none()
                && !already_verified
                && evaluate_check(
                    &step_check,
                    &CheckObservation {
                        app_name: &after_cap.active_window.app_name,
                        window_title: &after_cap.active_window.window_title,
                        screen_lines: &after_cap.target_map.formatted_lines,
                    },
                ) == CheckOutcome::Passed;
            if check_passed {
                plan_verified.resize(plan_steps.len().max(step_idx + 1), false);
                plan_verified[step_idx] = true;
                effective_stalled = false;
                verification_summary = format!("Check passed: {}", step_check.describe());
                self.update_last_step_verification(
                    &app_handle,
                    &task_id,
                    step_num,
                    "verified",
                    verification_summary.clone(),
                );
                self.push_role_trace(
                    &app_handle,
                    &task_id,
                    "verify",
                    "check",
                    "local",
                    format!("Plan step {} verified", step_idx + 1),
                    step_check.describe(),
                    Some(step_num),
                    "success",
                );
            }

            if routing.enable_judge_verification
                && !check_passed
                && (local_ver.step_stalled || batch_repetition_warned)
            {
                if let Some(reason) = check_sensitive_capture_block(&after_cap, &cycle_base_url) {
                    self.finalize_task(
                        &app_handle,
                        &task_id,
                        TaskPhase::Stopped,
                        "stopped",
                        reason,
                        None,
                    );
                    show_tray_popover(&app_handle, false);
                    return;
                }
                self.set_active_stage(
                    &app_handle,
                    &task_id,
                    TaskPhase::Verifying,
                    "judge",
                    judge_stage_model(&routing),
                    Some("Judge inspecting screen change...".to_string()),
                );
                let verify_ctx = VerifyStepContext {
                    goal: goal.clone(),
                    step_number: step_num,
                    action_description: last_action_desc.clone(),
                    expected_narration: verification_summary.clone(),
                    before_app: before_cap.active_window.app_name.clone(),
                    after_app: after_cap.active_window.app_name.clone(),
                    before_title: before_cap.active_window.window_title.clone(),
                    after_title: after_cap.active_window.window_title.clone(),
                    visual_diff_pct,
                    action_output: last_action_output_note.clone(),
                    visible_targets: after_cap.target_map.formatted_lines.clone(),
                    after_base64_jpeg: after_cap.annotated_jpeg.clone(),
                };
                let judge_res = self
                    .judge_verify(
                        &app_handle,
                        &task_id,
                        &cycle_base_url,
                        &cycle_api_key,
                        &routing,
                        verify_ctx,
                        false,
                        &mut clef_available,
                    )
                    .await;

                if let Ok((ver, judge_ver_model)) = judge_res {
                    let trace_status = if ver.status == "succeeded" || ver.goal_achieved {
                        "success"
                    } else {
                        "warning"
                    };
                    let trace_content = if ver.thinking.is_empty() || ver.thinking == ver.observation {
                        ver.observation.clone()
                    } else {
                        format!("{} — {}", ver.thinking, ver.observation)
                    };
                    self.push_trace(
                        &app_handle,
                        &task_id,
                        OrchestrationTraceEntry {
                            id: Uuid::new_v4().to_string(),
                            timestamp: Utc::now(),
                            stage: "verify".to_string(),
                            role: "judge".to_string(),
                            model: judge_ver_model,
                            title: format!("Judge check ({})", ver.status),
                            content: trace_content,
                            step_number: Some(step_num),
                            status: trace_status.to_string(),
                        },
                    );
                    verification_summary = ver.observation.clone();
                    if ver.goal_achieved {
                        effective_stalled = false;
                        self.update_last_step_verification(
                            &app_handle,
                            &task_id,
                            step_num,
                            "verified",
                            ver.observation.clone(),
                        );
                        push_recent_step(
                            &mut recent_steps,
                            format!(
                                "JUDGE NOTE: Screen appears to satisfy the goal ({}). Verify and return action_type=\"done\" if complete.",
                                ver.observation
                            ),
                        );
                    } else if ver.status == "succeeded" {
                        effective_stalled = false;
                        self.update_last_step_verification(
                            &app_handle,
                            &task_id,
                            step_num,
                            "verified",
                            ver.observation,
                        );
                    } else if ver.status == "needs_recovery" || ver.status == "failed" {
                        effective_stalled = true;
                        judge_needs_recovery = ver.status == "needs_recovery";
                        judge_recovery_hint = ver.recovery_hint;
                        self.update_last_step_verification(
                            &app_handle,
                            &task_id,
                            step_num,
                            "unverified_failed",
                            ver.observation,
                        );
                    }
                }
                self.set_active_stage(
                    &app_handle,
                    &task_id,
                    TaskPhase::Running,
                    actor_role,
                    &actor_model,
                    None,
                );
            }

            let out_suffix = match &last_action_output_note {
                Some(note) => format!(" | {note}"),
                None => String::new(),
            };
            push_recent_step(
                &mut recent_steps,
                format!(
                    "Step {step_num} ({last_action_desc}) [{} -> {}] in \"{}\" -> {} ({}){out_suffix}",
                    before_cap.active_window.app_name,
                    after_cap.active_window.app_name,
                    after_cap.active_window.window_title,
                    if effective_stalled { "stalled" } else { "ok" },
                    verification_summary
                ),
            );

            if effective_stalled {
                consecutive_ok_turns = 0;
                stalled_action_signatures.extend(turn_signatures);
            } else {
                consecutive_ok_turns += 1;
                if consecutive_ok_turns >= 2 {
                    stalled_action_signatures.clear();
                }
            }

            consecutive_stalls = if effective_stalled || batch_repetition_warned {
                consecutive_stalls + 1
            } else {
                0
            };

            if consecutive_stalls >= 2 || batch_repetition_warned || judge_needs_recovery {
                if recovery_count >= MAX_RECOVERY_PLANS {
                    let msg = "Stopped: exhausted recovery plans without resolving the stall.".to_string();
                    self.finalize_task(
                        &app_handle,
                        &task_id,
                        TaskPhase::Failed,
                        "recovery_exhausted",
                        msg.clone(),
                        Some(msg),
                    );
                    show_tray_popover(&app_handle, false);
                    return;
                }

                if matches!(last_action, AgentAction::OpenUrl { .. }) {
                    last_opened_url = None;
                }

                if let Some(reason) = check_sensitive_capture_block(&after_cap, &cycle_base_url) {
                    self.finalize_task(
                        &app_handle,
                        &task_id,
                        TaskPhase::Stopped,
                        "stopped",
                        reason,
                        None,
                    );
                    show_tray_popover(&app_handle, false);
                    return;
                }

                self.set_active_stage(
                    &app_handle,
                    &task_id,
                    TaskPhase::Recovering,
                    "recovery",
                    &routing.recovery_model,
                    Some("Step stalled—building a quick recovery plan...".to_string()),
                );

                let rec_cue = PointerCuePayload {
                    id: Uuid::new_v4().to_string(),
                    message: "Adapting with a recovery plan...".to_string(),
                    action_badge: "Recovering".to_string(),
                    target_x: last_cue_pos.0,
                    target_y: last_cue_pos.1,
                    target_width: None,
                    target_height: None,
                    target_ocr_id: None,
                    step_number: step_num,
                    is_acting: false,
                    show_pointer: false,
                    dismiss_after_ms: 2400,
                };
                let _ = emit_pointer_cue(&app_handle, rec_cue);
                had_recent_cue = true;

                let rec_ctx = RecoveryContext {
                    goal: goal.clone(),
                    failed_action: last_action_desc.clone(),
                    observation: verification_summary.clone(),
                    recovery_hint: judge_recovery_hint.clone(),
                    active_app: after_cap.active_window.app_name.clone(),
                    window_title: after_cap.active_window.window_title.clone(),
                    recent_steps: recent_steps.clone(),
                    visible_targets: after_cap.target_map.formatted_lines.clone(),
                    base64_jpeg: after_cap.annotated_jpeg.clone(),
                };
                let mut used_recovery_model = routing.recovery_model.clone();
                let rec_res = match self
                    .client
                    .create_recovery_plan(
                        &cycle_base_url,
                        &cycle_api_key,
                        &routing.recovery_model,
                        rec_ctx.clone(),
                    )
                    .await
                {
                    Ok(r) => Ok(r),
                    Err(_) if routing.recovery_model != routing.vision_actor_model => {
                        used_recovery_model = routing.vision_actor_model.clone();
                        self.client
                            .create_recovery_plan(
                                &cycle_base_url,
                                &cycle_api_key,
                                &routing.vision_actor_model,
                                rec_ctx,
                            )
                            .await
                    }
                    Err(e) => Err(e),
                };

                if let Ok(rec_plan) = rec_res {
                    recovery_count += 1;
                    consecutive_stalls = 0;
                    let splice_idx = (last_plan_idx as usize).min(plan_steps.len());
                    (plan_steps, plan_checks) = splice_recovery(
                        &plan_steps,
                        &plan_checks,
                        splice_idx,
                        &rec_plan.recovery_steps,
                    );
                    plan_verified.truncate(splice_idx);
                    {
                        let mut st = self.state.lock();
                        if st.task_id.as_deref() == Some(&task_id) && st.phase.is_active() {
                            st.recovery_count = recovery_count;
                            st.last_diagnosis = Some(rec_plan.diagnosis.clone());
                            st.plan_steps = plan_steps.clone();
                            st.active_plan_index = splice_idx as u32;
                            st.phase = TaskPhase::Running;
                            st.active_role = actor_role.to_string();
                            st.active_model = actor_model.clone();
                            st.last_narration = format!("Recovery plan: {}", rec_plan.diagnosis);
                        }
                    }
                    let rec_content = if rec_plan.thinking.is_empty() {
                        format!(
                            "{} -> {}",
                            rec_plan.diagnosis,
                            rec_plan.recovery_steps.join(" | ")
                        )
                    } else {
                        format!(
                            "{} — {} -> {}",
                            rec_plan.thinking,
                            rec_plan.diagnosis,
                            rec_plan.recovery_steps.join(" | ")
                        )
                    };
                    self.push_trace(
                        &app_handle,
                        &task_id,
                        OrchestrationTraceEntry {
                            id: Uuid::new_v4().to_string(),
                            timestamp: Utc::now(),
                            stage: "recover".to_string(),
                            role: "recovery".to_string(),
                            model: used_recovery_model.clone(),
                            title: format!("Recovery #{recovery_count}"),
                            content: rec_content,
                            step_number: Some(step_num),
                            status: "warning".to_string(),
                        },
                    );
                    let rec_record = TaskStepRecord {
                        step_number: step_num,
                        timestamp: Utc::now(),
                        action_type: "recovery_plan".to_string(),
                        description: format!("Recovery #{recovery_count}"),
                        narration: rec_plan.diagnosis.clone(),
                        status: "recovery".to_string(),
                        target_ocr_id: None,
                        target_x: None,
                        target_y: None,
                        verification_note: Some(rec_plan.recovery_steps.join(" -> ")),
                        model: Some(used_recovery_model),
                        thought: (!rec_plan.thinking.is_empty()).then(|| rec_plan.thinking),
                    };
                    self.record_step(
                        &app_handle,
                        &task_id,
                        step_num,
                        splice_idx as u32,
                        &after_cap.active_window.app_name,
                        rec_record,
                    );
                    push_recent_step(
                        &mut recent_steps,
                        format!(
                            "RECOVERY PLAN #{recovery_count}: {}. Follow the updated plan using a different tool/approach.",
                            rec_plan.diagnosis
                        ),
                    );
                } else {
                    self.set_active_stage(
                        &app_handle,
                        &task_id,
                        TaskPhase::Running,
                        actor_role,
                        &actor_model,
                        None,
                    );
                }
            }

            cached_capture = Some(after_cap);
        }

        let max_msg = format!("Reached maximum limit of {max_steps} steps without completing the goal.");
        self.finalize_task(
            &app_handle,
            &task_id,
            TaskPhase::Failed,
            "max_steps",
            max_msg.clone(),
            Some(max_msg),
        );
        show_tray_popover(&app_handle, false);
    }

    fn set_active_stage(
        &self,
        app_handle: &AppHandle,
        task_id: &str,
        phase: TaskPhase,
        role: &str,
        model: &str,
        narration: Option<String>,
    ) {
        {
            let mut st = self.state.lock();
            if st.task_id.as_deref() != Some(task_id) || !st.phase.is_active() {
                return;
            }
            st.phase = phase;
            st.active_role = role.to_string();
            st.active_model = model.to_string();
            if let Some(msg) = narration {
                st.last_narration = msg;
            }
        }
        let snap = self.snapshot();
        update_tray_status_title(app_handle, Some(&snap));
        let _ = app_handle.emit("engine-snapshot", &snap);
    }

    fn push_trace(
        &self,
        app_handle: &AppHandle,
        task_id: &str,
        entry: OrchestrationTraceEntry,
    ) {
        {
            let mut st = self.state.lock();
            if st.task_id.as_deref() != Some(task_id) {
                return;
            }
            if !entry.content.is_empty() {
                st.current_thought = entry.content.clone();
            }
            st.traces.push(entry);
            if st.traces.len() > MAX_TRACE_ENTRIES {
                let overflow = st.traces.len() - MAX_TRACE_ENTRIES;
                st.traces.drain(0..overflow);
            }
        }
        let snap = self.snapshot();
        let _ = app_handle.emit("engine-snapshot", &snap);
    }

    fn record_step(
        &self,
        app_handle: &AppHandle,
        task_id: &str,
        step_number: u32,
        plan_index: u32,
        active_app: &str,
        record: TaskStepRecord,
    ) {
        {
            let mut st = self.state.lock();
            if st.task_id.as_deref() != Some(task_id) {
                return;
            }
            st.current_step = step_number;
            st.active_plan_index = plan_index;
            st.active_app = active_app.to_string();
            st.steps.push(record);
        }
        let snap = self.snapshot();
        update_tray_status_title(app_handle, Some(&snap));
        let _ = app_handle.emit("engine-snapshot", &snap);
    }

    fn update_last_step_verification(
        &self,
        app_handle: &AppHandle,
        task_id: &str,
        step_number: u32,
        status: &str,
        note: String,
    ) {
        {
            let mut st = self.state.lock();
            if st.task_id.as_deref() != Some(task_id) {
                return;
            }
            if let Some(last) = st
                .steps
                .iter_mut()
                .rev()
                .find(|s| {
                    s.step_number == step_number
                        && s.action_type != "recovery_plan"
                        && s.status != "skipped"
                })
            {
                last.status = status.to_string();
                last.verification_note = Some(note);
            }
        }
        let snap = self.snapshot();
        update_tray_status_title(app_handle, Some(&snap));
        let _ = app_handle.emit("engine-snapshot", &snap);
    }

    fn finalize_task(
        &self,
        app_handle: &AppHandle,
        task_id: &str,
        final_phase: TaskPhase,
        outcome: &str,
        summary: String,
        error: Option<String>,
    ) {
        let record_to_save = {
            let mut st = self.state.lock();
            if st.task_id.as_deref() != Some(task_id) {
                // A replaced task finishing late must not touch the current task's stop signals.
                return;
            }
            self.stop_flag.lock().store(true, Ordering::SeqCst);
            if let Some(tx) = self.stop_tx.lock().take() {
                let _ = tx.send(true);
            }
            set_hud_ignores_mouse_events(app_handle, false);
            end_pointer_session(app_handle);
            if !st.phase.is_active() {
                None
            } else {
                st.phase = final_phase;
                st.pending_confirmation = None;
                st.last_summary = Some(summary.clone());
                st.last_narration = summary.clone();
                st.last_error = error;
                let trace_status = match final_phase {
                    TaskPhase::Completed => "success",
                    TaskPhase::Failed => "error",
                    _ => "warning",
                };
                let active_model = st.active_model.clone();
                let current_step = st.current_step;
                st.traces.push(OrchestrationTraceEntry {
                    id: Uuid::new_v4().to_string(),
                    timestamp: Utc::now(),
                    stage: "complete".to_string(),
                    role: "system".to_string(),
                    model: active_model,
                    title: format!("Task {outcome}"),
                    content: summary,
                    step_number: Some(current_step),
                    status: trace_status.to_string(),
                });
                if st.traces.len() > MAX_TRACE_ENTRIES {
                    let overflow = st.traces.len() - MAX_TRACE_ENTRIES;
                    st.traces.drain(0..overflow);
                }
                take_history_record_locked(&mut st, outcome)
            }
        };

        if let Some(record) = record_to_save {
            tauri::async_runtime::spawn_blocking(move || {
                let _ = append_history_record(record);
            });
        }

        let snap = self.snapshot();
        update_tray_status_title(app_handle, Some(&snap));
        let _ = app_handle.emit("engine-snapshot", &snap);
        exit_task_mode(app_handle);
    }
}

fn check_sensitive_capture_block(cap: &GroundedCapture, base_url: &str) -> Option<String> {
    if !is_cloud_endpoint(base_url) {
        return None;
    }
    if is_password_manager_app(&cap.active_window.app_name) {
        return Some(format!(
            "Stopped: \"{}\" is frontmost. Screenshots are not sent to cloud models while a password manager is active.",
            cap.active_window.app_name
        ));
    }
    if cap.is_secure_focused {
        return Some(
            "Stopped: a secure password field is focused. Screenshots are not sent to cloud models while entering secrets."
                .to_string(),
        );
    }
    None
}

fn capture_and_ground_screen() -> Result<GroundedCapture, crate::capture::CaptureError> {
    let frame = capture_raw_frame_in_ram()?;
    let (mut rgb_image, thumbnail, ax_targets, ocr_targets, focused_info) = std::thread::scope(|scope| {
        let rgb_handle =
            scope.spawn(|| downscale_rgba_to_rgb(&frame.full_res_rgba, MAX_DOWNSCALED_WIDTH));
        let thumb_handle =
            scope.spawn(|| compute_gray_thumbnail(&frame.full_res_rgba, DIFF_THUMBNAIL_WIDTH));
        let ax_handle =
            scope.spawn(|| extract_ax_elements(frame.active_window.process_id, frame.screen_metrics));
        let focus_handle = scope.spawn(focused_element_info);
        let ocr_targets = extract_ocr_targets(&frame.full_res_rgba, frame.screen_metrics);
        let rgb_image = rgb_handle
            .join()
            .unwrap_or_else(|_| downscale_rgba_to_rgb(&frame.full_res_rgba, MAX_DOWNSCALED_WIDTH));
        let thumbnail = thumb_handle
            .join()
            .unwrap_or_else(|_| compute_gray_thumbnail(&frame.full_res_rgba, DIFF_THUMBNAIL_WIDTH));
        let ax_targets = ax_handle.join().unwrap_or_default();
        let focused_info = focus_handle.join().unwrap_or_default();
        (rgb_image, thumbnail, ax_targets, ocr_targets, focused_info)
    });

    let target_map = merge_targets(ax_targets, ocr_targets, frame.screen_metrics);
    let annotated_jpeg =
        annotate_rgb_and_encode_jpeg_base64(&mut rgb_image, &target_map.annotation_boxes)?;
    let degraded_perception = !has_accessibility_permission()
        || (is_thumbnail_uniform(&thumbnail) && target_map.targets_by_id.is_empty());

    Ok(GroundedCapture {
        thumbnail,
        annotated_jpeg,
        active_window: frame.active_window,
        screen_metrics: frame.screen_metrics,
        target_map,
        focused_value: focused_info.value_preview,
        is_secure_focused: focused_info.is_secure,
        degraded_perception,
    })
}

pub struct LocalVerificationResult {
    pub step_status: &'static str,
    pub step_stalled: bool,
    pub note: String,
}

pub fn evaluate_local_verification(
    before: &ActiveWindowMetadata,
    after: &ActiveWindowMetadata,
    visual_diff_pct: f64,
    focused_value_changed: bool,
    action_output: Option<&str>,
    err_text: Option<&str>,
) -> LocalVerificationResult {
    if let Some(err) = err_text {
        return LocalVerificationResult {
            step_status: "failed",
            step_stalled: true,
            note: err.to_string(),
        };
    }

    let app_changed = before.app_name != after.app_name;
    let title_changed = before.window_title != after.window_title;
    let ui_changed = app_changed
        || title_changed
        || focused_value_changed
        || visual_diff_pct >= 0.25
        || action_output.is_some();

    let note = if let Some(out) = action_output {
        out.to_string()
    } else if app_changed {
        format!("App -> {} (diff {visual_diff_pct:.1}%)", after.app_name)
    } else if title_changed {
        format!("Window updated (diff {visual_diff_pct:.1}%)")
    } else if focused_value_changed {
        format!("Field value updated (diff {visual_diff_pct:.1}%)")
    } else if ui_changed {
        format!("UI updated (diff {visual_diff_pct:.1}%)")
    } else {
        format!("No visible UI change ({visual_diff_pct:.1}%)")
    };

    LocalVerificationResult {
        step_status: if ui_changed {
            "verified"
        } else {
            "unverified_failed"
        },
        step_stalled: !ui_changed,
        note,
    }
}

pub fn build_turn_action_queue(mut decision: PlannedActionDecision) -> Vec<PlannedActionDecision> {
    let plan_idx = decision.plan_step_index;
    let follow_ups = std::mem::take(&mut decision.follow_up_actions);
    let mut queue = Vec::with_capacity(1 + follow_ups.len());
    queue.push(decision);
    for follow_up in follow_ups {
        queue.push(follow_up.into_planned_decision(plan_idx));
    }
    queue
}

fn push_recent_step(recent_steps: &mut Vec<String>, entry: String) {
    recent_steps.push(entry);
    if recent_steps.len() > 10 {
        recent_steps.remove(0);
    }
}

pub fn normalize_url_for_dedup(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

pub fn is_duplicate_url_action(
    action: &AgentAction,
    last_opened_url: Option<&str>,
    last_action_was_open_url: bool,
) -> bool {
    let Some(prev_norm) = last_opened_url else {
        return false;
    };
    match action {
        AgentAction::OpenUrl { url, .. } => normalize_url_for_dedup(url) == prev_norm,
        AgentAction::TypeText { text, .. } | AgentAction::PasteText { text, .. }
            if last_action_was_open_url =>
        {
            let typed_norm = normalize_url_for_dedup(text);
            let bare_prev = prev_norm
                .trim_start_matches("https://")
                .trim_start_matches("http://");
            !typed_norm.is_empty()
                && (typed_norm == prev_norm || typed_norm == bare_prev || typed_norm.contains(bare_prev))
        }
        _ => false,
    }
}

/// Wall-clock cost of each phase of one agent step, for finding slow spots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StepTiming {
    pub capture_ms: u64,
    pub capture_cached: bool,
    pub decide_ms: u64,
    pub execute_ms: u64,
    pub settle_ms: u64,
    pub after_capture_ms: u64,
    pub total_ms: u64,
}

impl StepTiming {
    pub fn summary(&self) -> String {
        let capture = if self.capture_cached {
            "reused".to_string()
        } else {
            format_ms(self.capture_ms)
        };
        format!(
            "capture {capture} · model {} · act {} · settle {} · re-capture {}",
            format_ms(self.decide_ms),
            format_ms(self.execute_ms),
            format_ms(self.settle_ms),
            format_ms(self.after_capture_ms),
        )
    }
}

fn ms_between(start: std::time::Instant, end: std::time::Instant) -> u64 {
    end.saturating_duration_since(start).as_millis() as u64
}

fn format_ms(ms: u64) -> String {
    if ms >= 1000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

async fn wait_for_window_change_or_timeout(
    before: &ActiveWindowMetadata,
    target_app: Option<&str>,
    max_wait_ms: u64,
    paint_settle_ms: u64,
    stop_rx: &mut watch::Receiver<bool>,
) -> bool {
    let initial_wait = 100.min(max_wait_ms);
    if sleep_interruptible(Duration::from_millis(initial_wait), stop_rx).await {
        return true;
    }

    let deadline = tokio::time::Instant::now()
        + Duration::from_millis(max_wait_ms.saturating_sub(initial_wait));

    loop {
        let current = tokio::task::spawn_blocking(read_active_window_metadata).await;
        if let Ok(win) = current {
            let app_matched = target_app.is_some_and(|t| {
                !t.trim().is_empty() && win.app_name.eq_ignore_ascii_case(t.trim())
            });
            let changed = win.app_name != before.app_name
                || win.window_title != before.window_title
                || app_matched;
            if changed {
                return sleep_interruptible(Duration::from_millis(paint_settle_ms), stop_rx).await;
            }
        }

        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        if sleep_interruptible(Duration::from_millis(50), stop_rx).await {
            return true;
        }
    }
}

async fn wait_until_screen_stable(
    before_thumb: &GrayThumbnail,
    action: &AgentAction,
    before_win: &ActiveWindowMetadata,
    base_delay_ms: u64,
    stop_rx: &mut watch::Receiver<bool>,
) -> bool {
    match action {
        AgentAction::OpenApp { app_name } | AgentAction::FocusApp { app_name } => {
            if wait_for_window_change_or_timeout(
                before_win,
                Some(app_name),
                base_delay_ms.max(1200),
                120,
                stop_rx,
            )
            .await
            {
                return true;
            }
        }
        AgentAction::OpenUrl { app_name, .. } => {
            if wait_for_window_change_or_timeout(
                before_win,
                app_name.as_deref(),
                base_delay_ms.max(1200),
                120,
                stop_rx,
            )
            .await
            {
                return true;
            }
        }
        AgentAction::OpenPath { .. } => {
            if wait_for_window_change_or_timeout(
                before_win,
                None,
                base_delay_ms.max(1200),
                120,
                stop_rx,
            )
            .await
            {
                return true;
            }
        }
        _ => {
            if sleep_interruptible(Duration::from_millis(60), stop_rx).await {
                return true;
            }
        }
    }

    let mut prev_thumb = match tokio::task::spawn_blocking(capture_active_thumbnail_in_ram).await {
        Ok(Ok(t)) => t,
        _ => before_thumb.clone(),
    };
    let mut stable_streak = 0u8;
    let max_polls = 18u8;
    for _ in 0..max_polls {
        if sleep_interruptible(Duration::from_millis(70), stop_rx).await {
            return true;
        }
        let Ok(Ok(curr)) = tokio::task::spawn_blocking(capture_active_thumbnail_in_ram).await else {
            break;
        };
        let delta = compute_thumbnail_diff_ratio(&prev_thumb, &curr);
        if delta < 0.002 {
            stable_streak += 1;
            if stable_streak >= 2 {
                break;
            }
        } else {
            stable_streak = 0;
        }
        prev_thumb = curr;
    }
    false
}

async fn adaptive_inter_batch_settle(
    action: &AgentAction,
    before_win: &ActiveWindowMetadata,
    stop_rx: &mut watch::Receiver<bool>,
) -> bool {
    match action {
        AgentAction::OpenApp { app_name } | AgentAction::FocusApp { app_name } => {
            wait_for_window_change_or_timeout(before_win, Some(app_name), 700, 100, stop_rx).await
        }
        AgentAction::OpenUrl { app_name, .. } => {
            wait_for_window_change_or_timeout(before_win, app_name.as_deref(), 700, 100, stop_rx)
                .await
        }
        AgentAction::OpenPath { .. } => {
            wait_for_window_change_or_timeout(before_win, None, 700, 100, stop_rx).await
        }
        _ => sleep_interruptible(Duration::from_millis(50), stop_rx).await,
    }
}

/// One judge backend attempt, in the order they are tried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JudgeAttempt {
    Clef(String),
    Chat(String),
}

fn judge_stage_model(routing: &ModelRoutingConfig) -> &str {
    match routing.judge_backend {
        JudgeBackend::Clef => &routing.decision_model,
        JudgeBackend::Chat => &routing.judge_model,
    }
}

/// What to do with a `done` claim given the final plan step's check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DoneGate {
    /// A strong check proves the outcome: finish without a model call.
    Accept,
    /// The check fails: send the actor back once, without a model call.
    Reject,
    /// No usable check (or it already rejected once): ask the judge.
    AskJudge,
}

pub(crate) fn done_check_gate(check: &StepCheck, outcome: CheckOutcome, already_rejected: bool) -> DoneGate {
    match outcome {
        CheckOutcome::Passed if check.is_strong() => DoneGate::Accept,
        CheckOutcome::Failed if !already_rejected => DoneGate::Reject,
        _ => DoneGate::AskJudge,
    }
}

pub(crate) fn judge_attempt_order(routing: &ModelRoutingConfig) -> Vec<JudgeAttempt> {
    let mut order = Vec::with_capacity(3);
    if routing.judge_backend == JudgeBackend::Clef {
        order.push(JudgeAttempt::Clef(routing.decision_model.clone()));
    }
    order.push(JudgeAttempt::Chat(routing.judge_model.clone()));
    if routing.vision_actor_model != routing.judge_model {
        order.push(JudgeAttempt::Chat(routing.vision_actor_model.clone()));
    }
    order
}

/// Plan to use without calling the planner, or `None` when the planner should run.
pub(crate) fn plan_without_planner(cls: &TaskClassification, goal: &str) -> Option<Vec<String>> {
    if cls.needs_dedicated_planner {
        return None;
    }
    if !cls.initial_plan_steps.is_empty() {
        return Some(cls.initial_plan_steps.clone());
    }
    (cls.complexity == "simple").then(|| vec![goal.to_string()])
}

pub(crate) fn planner_failure_plan(cls: &TaskClassification, goal: &str) -> Vec<String> {
    if cls.initial_plan_steps.is_empty() {
        vec![goal.to_string()]
    } else {
        cls.initial_plan_steps.clone()
    }
}

pub(crate) fn align_checks(mut checks: Vec<StepCheck>, len: usize) -> Vec<StepCheck> {
    checks.resize(len, StepCheck::None);
    checks
}

/// Replaces the plan step at `idx` with the recovery steps (appends when `idx` is past the end).
pub(crate) fn splice_recovery(
    steps: &[String],
    checks: &[StepCheck],
    idx: usize,
    recovery_steps: &[String],
) -> (Vec<String>, Vec<StepCheck>) {
    let idx = idx.min(steps.len());
    let checks = align_checks(checks.to_vec(), steps.len());
    let tail = (idx + 1).min(steps.len());
    let mut out_steps: Vec<String> = steps[..idx].to_vec();
    let mut out_checks: Vec<StepCheck> = checks[..idx].to_vec();
    out_steps.extend(recovery_steps.iter().cloned());
    out_checks.extend(recovery_steps.iter().map(|_| StepCheck::None));
    out_steps.extend(steps[tail..].iter().cloned());
    out_checks.extend(checks[tail..].iter().cloned());
    out_steps.truncate(MAX_PLAN_STEPS);
    out_checks.truncate(MAX_PLAN_STEPS);
    (out_steps, out_checks)
}

/// Plan lines shown to the actor: each step with its check and whether it is verified.
pub(crate) fn actor_plan_lines(steps: &[String], checks: &[StepCheck], verified: &[bool]) -> Vec<String> {
    steps
        .iter()
        .enumerate()
        .map(|(i, step)| {
            let check = checks.get(i).unwrap_or(&StepCheck::None);
            if check.is_none() {
                step.clone()
            } else if verified.get(i).copied().unwrap_or(false) {
                format!("{step} (VERIFIED: {})", check.describe())
            } else {
                format!("{step} (done when: {})", check.describe())
            }
        })
        .collect()
}

pub(crate) fn choose_final_text(generated: Result<String, AgentError>, actor_summary: String) -> String {
    generated.unwrap_or(actor_summary)
}

/// Observes what a check needs (window, file system, or a local screen capture) and evaluates it.
fn observe_and_evaluate_check(check: &StepCheck) -> CheckOutcome {
    if matches!(check, StepCheck::FileExists(_)) {
        return evaluate_check(
            check,
            &CheckObservation {
                app_name: "",
                window_title: "",
                screen_lines: &[],
            },
        );
    }
    if check.needs_screen_capture() {
        return match capture_and_ground_screen() {
            Ok(cap) => evaluate_check(
                check,
                &CheckObservation {
                    app_name: &cap.active_window.app_name,
                    window_title: &cap.active_window.window_title,
                    screen_lines: &cap.target_map.formatted_lines,
                },
            ),
            Err(_) => CheckOutcome::NotChecked,
        };
    }
    let win = read_active_window_metadata();
    evaluate_check(
        check,
        &CheckObservation {
            app_name: &win.app_name,
            window_title: &win.window_title,
            screen_lines: &[],
        },
    )
}

/// Executes `wait_for`: polls the check until it passes, times out, or the task stops.
async fn wait_for_check(
    check: &StepCheck,
    timeout_ms: u64,
    stop_rx: &mut watch::Receiver<bool>,
) -> Result<crate::automation::ActionExecutionOutput, AutomationError> {
    let poll = Duration::from_millis(if check.needs_screen_capture() { 700 } else { 150 });
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_millis(timeout_ms);
    loop {
        let probe = check.clone();
        let outcome = tokio::task::spawn_blocking(move || observe_and_evaluate_check(&probe))
            .await
            .unwrap_or(CheckOutcome::NotChecked);
        let elapsed = started.elapsed().as_millis();
        if outcome == CheckOutcome::Passed {
            return Ok(crate::automation::ActionExecutionOutput {
                note: Some(format!("Condition met after {elapsed}ms: {}", check.describe())),
            });
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(AutomationError::CommandFailed(format!(
                "timed out after {timeout_ms}ms waiting until {}",
                check.describe()
            )));
        }
        if sleep_interruptible(poll, stop_rx).await {
            return Err(AutomationError::Cancelled);
        }
    }
}

pub fn select_actor_for_classification(
    classification: &TaskClassification,
    routing: &ModelRoutingConfig,
) -> (&'static str, String) {
    if classification.category == "coding" || classification.recommended_role == "coding_actor" {
        ("coding_actor", routing.coding_actor_model.clone())
    } else if classification.category == "writing"
        || classification.recommended_role == "writing_actor"
    {
        ("writing_actor", routing.writing_actor_model.clone())
    } else {
        ("vision_actor", routing.vision_actor_model.clone())
    }
}

pub fn fallback_classification(goal: &str) -> TaskClassification {
    let lower = goal.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let has_any = |keywords: &[&str]| tokens.iter().any(|tok| keywords.contains(tok));
    if has_any(&["code", "terminal", "vscode", "xcode", "git", "rust", "typescript", "debug", "ide"]) {
        TaskClassification {
            category: "coding".to_string(),
            complexity: "moderate".to_string(),
            recommended_role: "coding_actor".to_string(),
            reasoning: "Local heuristic routed coding/terminal task to coding actor.".to_string(),
            needs_dedicated_planner: true,
            initial_plan_steps: Vec::new(),
        }
    } else if has_any(&["note", "notes", "email", "write", "draft", "document", "checklist", "mail"]) {
        TaskClassification {
            category: "writing".to_string(),
            complexity: "moderate".to_string(),
            recommended_role: "writing_actor".to_string(),
            reasoning: "Local heuristic routed writing/notes task to writing actor.".to_string(),
            needs_dedicated_planner: true,
            initial_plan_steps: Vec::new(),
        }
    } else if has_any(&["safari", "chrome", "http", "https", "github", "search", "browser", "web"]) {
        TaskClassification {
            category: "browser_research".to_string(),
            complexity: "moderate".to_string(),
            recommended_role: "vision_actor".to_string(),
            reasoning: "Local heuristic routed browser research task to vision actor.".to_string(),
            needs_dedicated_planner: true,
            initial_plan_steps: Vec::new(),
        }
    } else {
        TaskClassification {
            category: "general_ui".to_string(),
            complexity: "simple".to_string(),
            recommended_role: "vision_actor".to_string(),
            reasoning: "Local heuristic routed UI task to vision actor.".to_string(),
            needs_dedicated_planner: false,
            initial_plan_steps: Vec::new(),
        }
    }
}

fn take_history_record_locked(
    st: &mut TaskRuntimeState,
    outcome: &str,
) -> Option<TaskHistoryRecord> {
    if st.history_saved {
        return None;
    }
    let task_id = st.task_id.clone()?;
    let started_at = st.started_at?;
    st.history_saved = true;
    Some(TaskHistoryRecord {
        task_id,
        goal: st.goal.clone(),
        started_at,
        ended_at: Utc::now(),
        outcome: outcome.to_string(),
        summary: st.last_summary.clone().unwrap_or_default(),
        step_count: st.steps.len() as u32,
        steps: st.steps.clone(),
        category: st.classification.as_ref().map(|c| c.category.clone()),
        selected_model: (!st.active_model.is_empty()).then(|| st.active_model.clone()),
    })
}

async fn sleep_interruptible(duration: Duration, stop_rx: &mut watch::Receiver<bool>) -> bool {
    if *stop_rx.borrow() {
        return true;
    }
    tokio::select! {
        _ = stop_rx.changed() => *stop_rx.borrow(),
        _ = tokio::time::sleep(duration) => *stop_rx.borrow(),
    }
}

type ResolvedTarget = ((f64, f64), (f64, f64), Option<(f64, f64)>, Option<String>, bool);

fn resolve_target_strict(
    decision: &PlannedActionDecision,
    target_map: &ScreenTargetMap,
    metrics: ScreenMetrics,
) -> Result<ResolvedTarget, String> {
    if let Some(id) = decision.target_ocr_id {
        if let Some(target) = target_map.targets_by_id.get(&id) {
            return Ok((
                (target.center_x, target.center_y),
                (
                    metrics.origin_x + target.center_x,
                    metrics.origin_y + target.center_y,
                ),
                Some((target.width, target.height)),
                Some(target.label.clone()),
                target.is_interactive,
            ));
        }
        if let (Some(xn), Some(yn)) = (decision.x_norm, decision.y_norm) {
            let ox = xn.clamp(0.0, 1.0) * metrics.logical_width;
            let oy = yn.clamp(0.0, 1.0) * metrics.logical_height;
            return Ok((
                (ox, oy),
                (metrics.origin_x + ox, metrics.origin_y + oy),
                None,
                None,
                false,
            ));
        }
        return Err(format!("target_ocr_id #{id} not found in visible targets"));
    }

    if let (Some(xn), Some(yn)) = (decision.x_norm, decision.y_norm) {
        let ox = xn.clamp(0.0, 1.0) * metrics.logical_width;
        let oy = yn.clamp(0.0, 1.0) * metrics.logical_height;
        return Ok((
            (ox, oy),
            (metrics.origin_x + ox, metrics.origin_y + oy),
            None,
            None,
            false,
        ));
    }

    Err("click action missing valid target_ocr_id or x_norm/y_norm".to_string())
}

fn resolve_target_optional(
    decision: &PlannedActionDecision,
    target_map: &ScreenTargetMap,
    metrics: ScreenMetrics,
) -> (ResolvedTarget, bool) {
    if let Ok(found) = resolve_target_strict(decision, target_map, metrics) {
        return (found, true);
    }
    let cx = metrics.logical_width * 0.5;
    let cy = metrics.logical_height * 0.45;
    (
        (
            (cx, cy),
            (metrics.origin_x + cx, metrics.origin_y + cy),
            None,
            None,
            false,
        ),
        false,
    )
}

fn resolve_action_info_from_decision(
    decision: &PlannedActionDecision,
    target_map: &ScreenTargetMap,
    metrics: ScreenMetrics,
) -> Result<ResolvedActionInfo, String> {
    match decision.action_type.as_str() {
        "click" => {
            let (overlay_pos, (ax, ay), dims, target_text, target_is_interactive) =
                resolve_target_strict(decision, target_map, metrics)?;
            Ok(ResolvedActionInfo {
                action: AgentAction::Click {
                    x: ax,
                    y: ay,
                    button: MouseButtonKind::Left,
                    double: false,
                },
                overlay_pos,
                dims,
                target_text,
                target_is_interactive,
                focus_click_point: None,
            })
        }
        "double_click" => {
            let (overlay_pos, (ax, ay), dims, target_text, target_is_interactive) =
                resolve_target_strict(decision, target_map, metrics)?;
            Ok(ResolvedActionInfo {
                action: AgentAction::Click {
                    x: ax,
                    y: ay,
                    button: MouseButtonKind::Left,
                    double: true,
                },
                overlay_pos,
                dims,
                target_text,
                target_is_interactive,
                focus_click_point: None,
            })
        }
        "right_click" => {
            let (overlay_pos, (ax, ay), dims, target_text, target_is_interactive) =
                resolve_target_strict(decision, target_map, metrics)?;
            Ok(ResolvedActionInfo {
                action: AgentAction::Click {
                    x: ax,
                    y: ay,
                    button: MouseButtonKind::Right,
                    double: false,
                },
                overlay_pos,
                dims,
                target_text,
                target_is_interactive,
                focus_click_point: None,
            })
        }
        "drag" => {
            let (fxn, fyn, txn, tyn) = match (
                decision.from_x_norm,
                decision.from_y_norm,
                decision.to_x_norm,
                decision.to_y_norm,
            ) {
                (Some(fx), Some(fy), Some(tx), Some(ty)) => (
                    fx.clamp(0.0, 1.0),
                    fy.clamp(0.0, 1.0),
                    tx.clamp(0.0, 1.0),
                    ty.clamp(0.0, 1.0),
                ),
                _ => return Err("drag missing from/to normalized coordinates".to_string()),
            };
            let from_ox = fxn * metrics.logical_width;
            let from_oy = fyn * metrics.logical_height;
            let to_ox = txn * metrics.logical_width;
            let to_oy = tyn * metrics.logical_height;
            Ok(ResolvedActionInfo {
                action: AgentAction::Drag {
                    from_x: metrics.origin_x + from_ox,
                    from_y: metrics.origin_y + from_oy,
                    to_x: metrics.origin_x + to_ox,
                    to_y: metrics.origin_y + to_oy,
                },
                overlay_pos: (from_ox, from_oy),
                dims: None,
                target_text: None,
                target_is_interactive: false,
                focus_click_point: None,
            })
        }
        "scroll" => {
            let ((overlay_pos, (ax, ay), dims, target_text, target_is_interactive), _) =
                resolve_target_optional(decision, target_map, metrics);
            Ok(ResolvedActionInfo {
                action: AgentAction::Scroll {
                    x: ax,
                    y: ay,
                    delta_y: decision.scroll_delta_y.unwrap_or(-5),
                    delta_x: decision.scroll_delta_x.unwrap_or(0),
                },
                overlay_pos,
                dims,
                target_text,
                target_is_interactive,
                focus_click_point: None,
            })
        }
        "type_text" => {
            let text = decision
                .text
                .clone()
                .filter(|t| !t.is_empty())
                .ok_or_else(|| "type_text missing text".to_string())?;
            let ((overlay_pos, (ax, ay), dims, target_text, target_is_interactive), has_target) =
                resolve_target_optional(decision, target_map, metrics);
            Ok(ResolvedActionInfo {
                action: AgentAction::TypeText {
                    text,
                    replace: decision.replace,
                    submit: decision.submit,
                },
                overlay_pos,
                dims,
                target_text,
                target_is_interactive,
                focus_click_point: has_target.then_some((ax, ay)),
            })
        }
        "paste_text" => {
            let text = decision
                .text
                .clone()
                .filter(|t| !t.is_empty())
                .ok_or_else(|| "paste_text missing text".to_string())?;
            let ((overlay_pos, (ax, ay), dims, target_text, target_is_interactive), has_target) =
                resolve_target_optional(decision, target_map, metrics);
            Ok(ResolvedActionInfo {
                action: AgentAction::PasteText {
                    text,
                    replace: decision.replace,
                    submit: decision.submit,
                },
                overlay_pos,
                dims,
                target_text,
                target_is_interactive,
                focus_click_point: has_target.then_some((ax, ay)),
            })
        }
        "read_clipboard" => {
            let ((overlay_pos, _, dims, target_text, _), _) =
                resolve_target_optional(decision, target_map, metrics);
            Ok(ResolvedActionInfo {
                action: AgentAction::ReadClipboard,
                overlay_pos,
                dims,
                target_text,
                target_is_interactive: false,
                focus_click_point: None,
            })
        }
        "press_key" => {
            let key = decision
                .key
                .clone()
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty())
                .ok_or_else(|| "press_key missing key".to_string())?;
            let ((overlay_pos, _, dims, target_text, _), _) =
                resolve_target_optional(decision, target_map, metrics);
            Ok(ResolvedActionInfo {
                action: AgentAction::PressKey {
                    key,
                    modifiers: decision.modifiers.clone(),
                },
                overlay_pos,
                dims,
                target_text,
                target_is_interactive: false,
                focus_click_point: None,
            })
        }
        "open_app" => {
            let app_name = decision
                .app_name
                .clone()
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty())
                .ok_or_else(|| "open_app missing app_name".to_string())?;
            let ((overlay_pos, _, dims, target_text, _), _) =
                resolve_target_optional(decision, target_map, metrics);
            Ok(ResolvedActionInfo {
                action: AgentAction::OpenApp { app_name },
                overlay_pos,
                dims,
                target_text,
                target_is_interactive: false,
                focus_click_point: None,
            })
        }
        "focus_app" => {
            let app_name = decision
                .app_name
                .clone()
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty())
                .ok_or_else(|| "focus_app missing app_name".to_string())?;
            let ((overlay_pos, _, dims, target_text, _), _) =
                resolve_target_optional(decision, target_map, metrics);
            Ok(ResolvedActionInfo {
                action: AgentAction::FocusApp { app_name },
                overlay_pos,
                dims,
                target_text,
                target_is_interactive: false,
                focus_click_point: None,
            })
        }
        "open_url" => {
            let url = decision
                .url
                .clone()
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty())
                .ok_or_else(|| "open_url missing url".to_string())?;
            let app_name = decision
                .app_name
                .clone()
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty());
            let ((overlay_pos, _, dims, target_text, _), _) =
                resolve_target_optional(decision, target_map, metrics);
            Ok(ResolvedActionInfo {
                action: AgentAction::OpenUrl { url, app_name },
                overlay_pos,
                dims,
                target_text,
                target_is_interactive: false,
                focus_click_point: None,
            })
        }
        "open_path" => {
            let path = decision
                .path
                .clone()
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .ok_or_else(|| "open_path missing path".to_string())?;
            let ((overlay_pos, _, dims, target_text, _), _) =
                resolve_target_optional(decision, target_map, metrics);
            Ok(ResolvedActionInfo {
                action: AgentAction::OpenPath { path },
                overlay_pos,
                dims,
                target_text,
                target_is_interactive: false,
                focus_click_point: None,
            })
        }
        "wait_for" => {
            let check = StepCheck::from_parts(
                decision.check_type.as_deref().unwrap_or_default(),
                decision.check_value.as_deref().unwrap_or_default(),
            );
            if check.is_none() {
                return Err(
                    "wait_for needs check_type and check_value (e.g. screen_text_contains + text)"
                        .to_string(),
                );
            }
            let ((overlay_pos, _, dims, target_text, _), _) =
                resolve_target_optional(decision, target_map, metrics);
            Ok(ResolvedActionInfo {
                action: AgentAction::WaitFor {
                    check,
                    timeout_ms: decision
                        .wait_ms
                        .unwrap_or(5000)
                        .clamp(WAIT_FOR_MIN_MS, WAIT_FOR_MAX_MS),
                },
                overlay_pos,
                dims,
                target_text,
                target_is_interactive: false,
                focus_click_point: None,
            })
        }
        "wait" => {
            let ((overlay_pos, _, dims, target_text, _), _) =
                resolve_target_optional(decision, target_map, metrics);
            Ok(ResolvedActionInfo {
                action: AgentAction::Wait {
                    ms: decision.wait_ms.unwrap_or(1000).clamp(100, 5000),
                },
                overlay_pos,
                dims,
                target_text,
                target_is_interactive: false,
                focus_click_point: None,
            })
        }
        "done" => {
            let ((overlay_pos, _, dims, target_text, _), _) =
                resolve_target_optional(decision, target_map, metrics);
            Ok(ResolvedActionInfo {
                action: AgentAction::Done {
                    summary: decision
                        .summary
                        .clone()
                        .unwrap_or_else(|| decision.narration.clone()),
                },
                overlay_pos,
                dims,
                target_text,
                target_is_interactive: false,
                focus_click_point: None,
            })
        }
        "fail" => {
            let ((overlay_pos, _, dims, target_text, _), _) =
                resolve_target_optional(decision, target_map, metrics);
            Ok(ResolvedActionInfo {
                action: AgentAction::Fail {
                    reason: decision
                        .summary
                        .clone()
                        .unwrap_or_else(|| decision.narration.clone()),
                },
                overlay_pos,
                dims,
                target_text,
                target_is_interactive: false,
                focus_click_point: None,
            })
        }
        other => Err(format!("unsupported action_type \"{other}\"")),
    }
}

pub fn resolve_action_from_decision(
    decision: &PlannedActionDecision,
    target_map: &ScreenTargetMap,
    metrics: ScreenMetrics,
) -> Result<(AgentAction, (f64, f64), Option<(f64, f64)>, Option<String>), String> {
    let info = resolve_action_info_from_decision(decision, target_map, metrics)?;
    Ok((info.action, info.overlay_pos, info.dims, info.target_text))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepetitionLevel {
    None,
    Warn,
    Abort,
}

pub fn detect_repetition_level(history: &[String], next_sig: &str) -> RepetitionLevel {
    let trailing_same = history.iter().rev().take_while(|s| s.as_str() == next_sig).count();
    if trailing_same >= 3 {
        return RepetitionLevel::Abort;
    }
    if trailing_same >= 1 {
        return RepetitionLevel::Warn;
    }

    let n = history.len();
    if n >= 5 {
        let a = &history[n - 5];
        let b = &history[n - 4];
        if a != b && history[n - 3] == *a && history[n - 2] == *b && history[n - 1] == *a && next_sig == b {
            return RepetitionLevel::Abort;
        }
    }
    if n >= 3 {
        let a = &history[n - 3];
        let b = &history[n - 2];
        if a != b && history[n - 1] == *a && next_sig == b {
            return RepetitionLevel::Warn;
        }
    }

    RepetitionLevel::None
}

pub fn is_naturally_repeatable_action(action: &AgentAction) -> bool {
    match action {
        AgentAction::Scroll { .. }
        | AgentAction::Wait { .. }
        | AgentAction::WaitFor { .. }
        | AgentAction::Drag { .. } => true,
        AgentAction::PressKey { key, modifiers } if modifiers.is_empty() => matches!(
            key.trim().to_ascii_lowercase().as_str(),
            "up" | "down"
                | "left"
                | "right"
                | "arrowup"
                | "arrowdown"
                | "arrowleft"
                | "arrowright"
                | "arrow_up"
                | "arrow_down"
                | "arrow_left"
                | "arrow_right"
                | "pageup"
                | "page_up"
                | "pgup"
                | "pagedown"
                | "page_down"
                | "pgdn"
                | "space"
                | "spacebar"
                | "tab"
                | "backspace"
                | "delete"
                | "forward_delete"
                | "del"
        ),
        _ => false,
    }
}

pub fn detect_progressing_cycle_abort(history: &[String], next_sig: &str) -> bool {
    let trailing_same = history.iter().rev().take_while(|s| s.as_str() == next_sig).count();
    if trailing_same >= 6 {
        return true;
    }

    let n = history.len();
    if n >= 7 {
        let a = &history[n - 7];
        let b = &history[n - 6];
        if a != b
            && history[n - 5] == *a
            && history[n - 4] == *b
            && history[n - 3] == *a
            && history[n - 2] == *b
            && history[n - 1] == *a
            && next_sig == b
        {
            return true;
        }
    }

    false
}

fn action_badge_text(action: &AgentAction) -> &'static str {
    match action {
        AgentAction::Click { double: true, .. } => "Double-Click",
        AgentAction::Click {
            button: MouseButtonKind::Right,
            ..
        } => "Right-Click",
        AgentAction::Click { .. } => "Click",
        AgentAction::Drag { .. } => "Drag",
        AgentAction::TypeText { .. } => "Type",
        AgentAction::PasteText { .. } => "Paste",
        AgentAction::ReadClipboard => "Clipboard",
        AgentAction::PressKey { .. } => "Shortcut",
        AgentAction::Scroll { .. } => "Scroll",
        AgentAction::OpenApp { .. } => "Open App",
        AgentAction::FocusApp { .. } => "Focus App",
        AgentAction::OpenUrl { .. } => "Open URL",
        AgentAction::OpenPath { .. } => "Open Path",
        AgentAction::Wait { .. } | AgentAction::WaitFor { .. } => "Wait",
        AgentAction::Done { .. } => "Done",
        AgentAction::Fail { .. } => "Blocked",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr::{merge_targets, RawTarget};

    fn sample_metrics() -> ScreenMetrics {
        ScreenMetrics {
            origin_x: 100.0,
            origin_y: 50.0,
            logical_width: 1000.0,
            logical_height: 800.0,
            pixel_width: 2000,
            pixel_height: 1600,
            scale_factor: 2.0,
        }
    }

    fn base_decision(action_type: &str) -> PlannedActionDecision {
        PlannedActionDecision {
            thought: String::new(),
            narration: "Working on it".to_string(),
            plan_step_index: 0,
            action_type: action_type.to_string(),
            target_ocr_id: None,
            x_norm: None,
            y_norm: None,
            from_x_norm: None,
            from_y_norm: None,
            to_x_norm: None,
            to_y_norm: None,
            text: None,
            replace: false,
            submit: false,
            key: None,
            modifiers: Vec::new(),
            scroll_delta_y: None,
            scroll_delta_x: None,
            app_name: None,
            url: None,
            path: None,
            wait_ms: None,
            check_type: None,
            check_value: None,
            requires_confirmation: false,
            summary: None,
            plan_steps: Vec::new(),
            follow_up_actions: Vec::new(),
        }
    }

    #[test]
    fn resolves_click_from_target_id_with_dimensions_and_explicit_norm() {
        let metrics = sample_metrics();
        let target_map = merge_targets(
            vec![RawTarget {
                role: "Button".to_string(),
                label: "Compose".to_string(),
                is_interactive: true,
                x: 200.0,
                y: 340.0,
                width: 100.0,
                height: 40.0,
                center_x: 250.0,
                center_y: 360.0,
                enabled: Some(true),
                focused: Some(false),
                selected: None,
                value_preview: None,
            }],
            Vec::new(),
            metrics,
        );

        let mut d_ocr = base_decision("click");
        d_ocr.target_ocr_id = Some(1);
        let (action, (ox, oy), dims, text) =
            resolve_action_from_decision(&d_ocr, &target_map, metrics).expect("target resolve");
        assert!((ox - 250.0).abs() < 1e-6);
        assert!((oy - 360.0).abs() < 1e-6);
        assert_eq!(dims, Some((100.0, 40.0)));
        assert_eq!(text.as_deref(), Some("Compose"));
        assert_eq!(
            action,
            AgentAction::Click {
                x: 350.0,
                y: 410.0,
                button: MouseButtonKind::Left,
                double: false,
            }
        );

        let mut d_norm = base_decision("right_click");
        d_norm.x_norm = Some(0.4);
        d_norm.y_norm = Some(0.25);
        let (action2, (ox2, oy2), dims2, text2) =
            resolve_action_from_decision(&d_norm, &target_map, metrics).expect("norm resolve");
        assert!((ox2 - 400.0).abs() < 1e-6);
        assert!((oy2 - 200.0).abs() < 1e-6);
        assert!(dims2.is_none());
        assert!(text2.is_none());
        assert_eq!(
            action2,
            AgentAction::Click {
                x: 500.0,
                y: 250.0,
                button: MouseButtonKind::Right,
                double: false,
            }
        );
    }

    #[test]
    fn rejects_click_with_missing_or_invalid_target_instead_of_clicking_center() {
        let metrics = sample_metrics();
        let empty_map = ScreenTargetMap::default();

        let d_missing = base_decision("click");
        assert!(resolve_action_from_decision(&d_missing, &empty_map, metrics).is_err());

        let mut d_bad_id = base_decision("click");
        d_bad_id.target_ocr_id = Some(99);
        assert!(resolve_action_from_decision(&d_bad_id, &empty_map, metrics).is_err());
    }

    #[test]
    fn resolves_expanded_tools_and_detects_duplicate_urls() {
        let target_map = ScreenTargetMap::default();
        let metrics = sample_metrics();

        let mut d_url = base_decision("open_url");
        d_url.url = Some("https://github.com/trending/".to_string());
        d_url.app_name = Some("Safari".to_string());
        let (act_url, _, _, _) =
            resolve_action_from_decision(&d_url, &target_map, metrics).unwrap();
        assert_eq!(
            act_url,
            AgentAction::OpenUrl {
                url: "https://github.com/trending/".to_string(),
                app_name: Some("Safari".to_string()),
            }
        );

        let norm = normalize_url_for_dedup("https://github.com/trending/");
        assert!(is_duplicate_url_action(&act_url, Some(&norm), true));

        let dup_type = AgentAction::TypeText {
            text: "github.com/trending".to_string(),
            replace: true,
            submit: true,
        };
        assert!(is_duplicate_url_action(&dup_type, Some(&norm), true));
        assert!(!is_duplicate_url_action(&dup_type, Some(&norm), false));

        let mut d_drag = base_decision("drag");
        d_drag.from_x_norm = Some(0.2);
        d_drag.from_y_norm = Some(0.5);
        d_drag.to_x_norm = Some(0.6);
        d_drag.to_y_norm = Some(0.5);
        let (act_drag, (ox, oy), _, _) =
            resolve_action_from_decision(&d_drag, &target_map, metrics).unwrap();
        assert!((ox - 200.0).abs() < 1e-6);
        assert!((oy - 400.0).abs() < 1e-6);
        assert_eq!(
            act_drag,
            AgentAction::Drag {
                from_x: 300.0,
                from_y: 450.0,
                to_x: 700.0,
                to_y: 450.0,
            }
        );

        let mut d_paste = base_decision("paste_text");
        d_paste.text = Some("Hello\nWorld".to_string());
        d_paste.replace = true;
        d_paste.submit = true;
        let (act_paste, _, _, _) =
            resolve_action_from_decision(&d_paste, &target_map, metrics).unwrap();
        assert_eq!(
            act_paste,
            AgentAction::PasteText {
                text: "Hello\nWorld".to_string(),
                replace: true,
                submit: true,
            }
        );

        let d_clip = base_decision("read_clipboard");
        let (act_clip, _, _, _) =
            resolve_action_from_decision(&d_clip, &target_map, metrics).unwrap();
        assert_eq!(act_clip, AgentAction::ReadClipboard);

        let mut d_path = base_decision("open_path");
        d_path.path = Some("~/Desktop".to_string());
        let (act_path, _, _, _) =
            resolve_action_from_decision(&d_path, &target_map, metrics).unwrap();
        assert_eq!(
            act_path,
            AgentAction::OpenPath {
                path: "~/Desktop".to_string()
            }
        );
    }

    #[test]
    fn detects_direct_repeats_and_two_step_cycles() {
        let h1 = vec!["a".to_string()];
        assert_eq!(detect_repetition_level(&h1, "b"), RepetitionLevel::None);
        assert_eq!(detect_repetition_level(&h1, "a"), RepetitionLevel::Warn);

        let h3 = vec!["a".to_string(), "a".to_string(), "a".to_string()];
        assert_eq!(detect_repetition_level(&h3, "a"), RepetitionLevel::Abort);

        let cycle2 = vec!["click|23".to_string(), "type|0".to_string(), "click|23".to_string()];
        assert_eq!(detect_repetition_level(&cycle2, "type|0"), RepetitionLevel::Warn);

        let cycle3 = vec![
            "click|23".to_string(),
            "type|0".to_string(),
            "click|23".to_string(),
            "type|0".to_string(),
            "click|23".to_string(),
        ];
        assert_eq!(detect_repetition_level(&cycle3, "type|0"), RepetitionLevel::Abort);
    }

    #[test]
    fn builds_batched_action_queue_and_evaluates_local_verification() {
        let mut primary = base_decision("open_app");
        primary.app_name = Some("Notes".to_string());
        primary.plan_step_index = 2;
        primary.follow_up_actions = vec![
            crate::classifier::FollowUpAction {
                narration: "New note".to_string(),
                action_type: "press_key".to_string(),
                target_ocr_id: None,
                x_norm: None,
                y_norm: None,
                from_x_norm: None,
                from_y_norm: None,
                to_x_norm: None,
                to_y_norm: None,
                text: None,
                replace: false,
                submit: false,
                key: Some("n".to_string()),
                modifiers: vec!["cmd".to_string()],
                scroll_delta_y: None,
                scroll_delta_x: None,
                app_name: None,
                url: None,
                path: None,
                wait_ms: None,
                check_type: None,
                check_value: None,
                requires_confirmation: false,
            },
            crate::classifier::FollowUpAction {
                narration: "Paste list".to_string(),
                action_type: "paste_text".to_string(),
                target_ocr_id: None,
                x_norm: None,
                y_norm: None,
                from_x_norm: None,
                from_y_norm: None,
                to_x_norm: None,
                to_y_norm: None,
                text: Some("- Item 1".to_string()),
                replace: false,
                submit: false,
                key: None,
                modifiers: Vec::new(),
                scroll_delta_y: None,
                scroll_delta_x: None,
                app_name: None,
                url: None,
                path: None,
                wait_ms: None,
                check_type: None,
                check_value: None,
                requires_confirmation: false,
            },
        ];

        let queue = build_turn_action_queue(primary);
        assert_eq!(queue.len(), 3);
        assert_eq!(queue[0].action_type, "open_app");
        assert_eq!(queue[1].action_type, "press_key");
        assert_eq!(queue[1].plan_step_index, 2);
        assert_eq!(queue[2].action_type, "paste_text");

        let before = ActiveWindowMetadata {
            app_name: "Finder".to_string(),
            window_title: "Desktop".to_string(),
            process_id: 1,
            is_system_locked: false,
            window_x: 0.0,
            window_y: 0.0,
            window_width: 800.0,
            window_height: 600.0,
        };
        let same_after = before.clone();
        let diff_app = ActiveWindowMetadata {
            app_name: "Notes".to_string(),
            window_title: "Notes".to_string(),
            process_id: 2,
            is_system_locked: false,
            window_x: 0.0,
            window_y: 0.0,
            window_width: 800.0,
            window_height: 600.0,
        };

        let stalled = evaluate_local_verification(&before, &same_after, 0.1, false, None, None);
        assert!(stalled.step_stalled);
        assert_eq!(stalled.step_status, "unverified_failed");

        let field_edited = evaluate_local_verification(&before, &same_after, 0.05, true, None, None);
        assert!(!field_edited.step_stalled);
        assert_eq!(field_edited.step_status, "verified");

        let app_switched = evaluate_local_verification(&before, &diff_app, 0.1, false, None, None);
        assert!(!app_switched.step_stalled);
        assert_eq!(app_switched.step_status, "verified");

        let visual_changed = evaluate_local_verification(&before, &same_after, 2.5, false, None, None);
        assert!(!visual_changed.step_stalled);
        assert_eq!(visual_changed.step_status, "verified");

        let errored = evaluate_local_verification(&before, &diff_app, 5.0, false, None, Some("boom"));
        assert!(errored.step_stalled);
        assert_eq!(errored.step_status, "failed");
    }

    #[test]
    fn allows_progressing_repeatable_actions_and_aborts_excessive_toggles() {
        assert!(is_naturally_repeatable_action(&AgentAction::Scroll {
            x: 100.0,
            y: 200.0,
            delta_y: -5,
            delta_x: 0,
        }));
        assert!(is_naturally_repeatable_action(&AgentAction::Wait { ms: 500 }));
        assert!(is_naturally_repeatable_action(&AgentAction::PressKey {
            key: "pagedown".to_string(),
            modifiers: Vec::new(),
        }));
        assert!(is_naturally_repeatable_action(&AgentAction::PressKey {
            key: "space".to_string(),
            modifiers: Vec::new(),
        }));
        assert!(!is_naturally_repeatable_action(&AgentAction::PressKey {
            key: "l".to_string(),
            modifiers: vec!["cmd".to_string()],
        }));
        assert!(!is_naturally_repeatable_action(&AgentAction::Click {
            x: 100.0,
            y: 200.0,
            button: MouseButtonKind::Left,
            double: false,
        }));
        assert!(!is_naturally_repeatable_action(&AgentAction::OpenUrl {
            url: "https://example.com".to_string(),
            app_name: Some("Safari".to_string()),
        }));

        let five_repeats = vec![
            "click|1".to_string(),
            "click|1".to_string(),
            "click|1".to_string(),
            "click|1".to_string(),
            "click|1".to_string(),
        ];
        assert!(!detect_progressing_cycle_abort(&five_repeats, "click|1"));

        let mut six_repeats = five_repeats;
        six_repeats.push("click|1".to_string());
        assert!(detect_progressing_cycle_abort(&six_repeats, "click|1"));

        let three_toggles = vec![
            "a".to_string(),
            "b".to_string(),
            "a".to_string(),
            "b".to_string(),
            "a".to_string(),
        ];
        assert!(!detect_progressing_cycle_abort(&three_toggles, "b"));

        let four_toggles = vec![
            "a".to_string(),
            "b".to_string(),
            "a".to_string(),
            "b".to_string(),
            "a".to_string(),
            "b".to_string(),
            "a".to_string(),
        ];
        assert!(detect_progressing_cycle_abort(&four_toggles, "b"));
    }

    #[test]
    fn routes_classified_tasks_to_specialist_models_and_fallbacks() {
        let routing = ModelRoutingConfig::default();

        let coding_cls = fallback_classification("Open Terminal and run git status");
        assert_eq!(coding_cls.category, "coding");
        let (role_code, model_code) = select_actor_for_classification(&coding_cls, &routing);
        assert_eq!(role_code, "coding_actor");
        assert_eq!(model_code, routing.coding_actor_model);

        let writing_cls = fallback_classification("Open Notes and write a sprint checklist");
        assert_eq!(writing_cls.category, "writing");
        let (role_write, model_write) = select_actor_for_classification(&writing_cls, &routing);
        assert_eq!(role_write, "writing_actor");
        assert_eq!(model_write, routing.writing_actor_model);

        let browser_cls = fallback_classification("Open Safari to github.com/trending");
        assert_eq!(browser_cls.category, "browser_research");
        let (role_vis, model_vis) = select_actor_for_classification(&browser_cls, &routing);
        assert_eq!(role_vis, "vision_actor");
        assert_eq!(model_vis, routing.vision_actor_model);

        let general_cls = fallback_classification("Open Calculator and compute 42 * 18");
        assert_eq!(general_cls.category, "general_ui");
        assert!(!general_cls.needs_dedicated_planner);
    }

    fn cls(complexity: &str, needs_planner: bool, steps: &[&str]) -> TaskClassification {
        TaskClassification {
            category: "general_ui".into(),
            complexity: complexity.into(),
            recommended_role: "vision_actor".into(),
            reasoning: String::new(),
            needs_dedicated_planner: needs_planner,
            initial_plan_steps: steps.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn simple_task_without_steps_uses_goal_as_plan() {
        assert_eq!(
            plan_without_planner(&cls("simple", false, &[]), "open notes"),
            Some(vec!["open notes".to_string()])
        );
    }

    #[test]
    fn complex_or_flagged_task_goes_to_planner() {
        assert_eq!(plan_without_planner(&cls("complex", true, &["a"]), "g"), None);
        assert_eq!(plan_without_planner(&cls("moderate", false, &[]), "g"), None);
    }

    #[test]
    fn chat_judge_steps_still_fast_path() {
        assert_eq!(
            plan_without_planner(&cls("moderate", false, &["a", "b"]), "g"),
            Some(vec!["a".to_string(), "b".to_string()])
        );
    }

    #[test]
    fn planner_failure_falls_back_to_goal() {
        assert_eq!(planner_failure_plan(&cls("complex", true, &[]), "g"), vec!["g".to_string()]);
        assert_eq!(planner_failure_plan(&cls("complex", true, &["x"]), "g"), vec!["x".to_string()]);
    }

    #[test]
    fn judge_attempt_order_prefers_clef_then_chat() {
        let routing = ModelRoutingConfig::default();
        assert_eq!(
            judge_attempt_order(&routing),
            vec![
                JudgeAttempt::Clef(routing.decision_model.clone()),
                JudgeAttempt::Chat(routing.judge_model.clone()),
                JudgeAttempt::Chat(routing.vision_actor_model.clone()),
            ]
        );
        let chat_only = ModelRoutingConfig {
            judge_backend: crate::config::JudgeBackend::Chat,
            ..ModelRoutingConfig::default()
        };
        assert_eq!(
            judge_attempt_order(&chat_only),
            vec![
                JudgeAttempt::Chat(chat_only.judge_model.clone()),
                JudgeAttempt::Chat(chat_only.vision_actor_model.clone()),
            ]
        );
        let same = ModelRoutingConfig {
            judge_model: "m".into(),
            vision_actor_model: "m".into(),
            ..ModelRoutingConfig::default()
        };
        assert_eq!(judge_attempt_order(&same).len(), 2);
    }

    #[test]
    fn align_checks_pads_and_truncates() {
        let c = StepCheck::AppFocused("Notes".into());
        assert_eq!(align_checks(vec![c.clone()], 3), vec![c.clone(), StepCheck::None, StepCheck::None]);
        assert_eq!(align_checks(vec![c.clone(), c.clone()], 1), vec![c]);
    }

    #[test]
    fn splice_recovery_keeps_checks_aligned() {
        let steps: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let checks = vec![
            StepCheck::AppFocused("A".into()),
            StepCheck::AppFocused("B".into()),
            StepCheck::AppFocused("C".into()),
        ];
        let rec = vec!["r1".to_string(), "r2".to_string()];
        let (s, c) = splice_recovery(&steps, &checks, 1, &rec);
        assert_eq!(s, vec!["a", "r1", "r2", "c"]);
        assert_eq!(
            c,
            vec![
                StepCheck::AppFocused("A".into()),
                StepCheck::None,
                StepCheck::None,
                StepCheck::AppFocused("C".into()),
            ]
        );
        let (s_end, c_end) = splice_recovery(&steps, &checks, 9, &rec);
        assert_eq!(s_end, vec!["a", "b", "c", "r1", "r2"]);
        assert_eq!(c_end.len(), 5);
        let many: Vec<String> = (0..12).map(|i| format!("r{i}")).collect();
        let (s_cap, c_cap) = splice_recovery(&steps, &checks, 0, &many);
        assert_eq!(s_cap.len(), 10);
        assert_eq!(c_cap.len(), 10);
    }

    #[test]
    fn actor_plan_lines_show_check_and_verified_state() {
        let steps = vec!["Open Notes".to_string(), "Type list".to_string()];
        let checks = vec![StepCheck::AppFocused("Notes".into()), StepCheck::None];
        let lines = actor_plan_lines(&steps, &checks, &[true, false]);
        assert_eq!(lines[0], "Open Notes (VERIFIED: app \"Notes\" is focused)");
        assert_eq!(lines[1], "Type list");
        let pending = actor_plan_lines(&steps, &checks, &[]);
        assert_eq!(pending[0], "Open Notes (done when: app \"Notes\" is focused)");
    }

    #[test]
    fn done_gate_trusts_only_strong_checks_and_rejects_once() {
        let strong = StepCheck::FileExists("~/a.txt".into());
        let weak = StepCheck::AppFocused("Notes".into());
        assert_eq!(done_check_gate(&strong, CheckOutcome::Passed, false), DoneGate::Accept);
        assert_eq!(done_check_gate(&weak, CheckOutcome::Passed, false), DoneGate::AskJudge);
        assert_eq!(done_check_gate(&weak, CheckOutcome::Failed, false), DoneGate::Reject);
        assert_eq!(done_check_gate(&weak, CheckOutcome::Failed, true), DoneGate::AskJudge);
        assert_eq!(done_check_gate(&StepCheck::None, CheckOutcome::NotChecked, false), DoneGate::AskJudge);
    }

    #[test]
    fn final_response_falls_back_to_actor_summary() {
        assert_eq!(
            choose_final_text(Err(AgentError::Http("x".into())), "Saved file".into()),
            "Saved file"
        );
        assert_eq!(
            choose_final_text(Ok("I saved notes.txt to Desktop.".into()), "Saved file".into()),
            "I saved notes.txt to Desktop."
        );
    }

    #[test]
    fn resolves_wait_for_and_rejects_missing_check() {
        let metrics = sample_metrics();
        let target_map = merge_targets(Vec::new(), Vec::new(), metrics);
        let mut dec = base_decision("wait_for");
        dec.check_type = Some("window_title_contains".into());
        dec.check_value = Some("Results".into());
        dec.wait_ms = Some(60_000);
        assert_eq!(
            resolve_action_from_decision(&dec, &target_map, metrics).unwrap().0,
            AgentAction::WaitFor {
                check: StepCheck::WindowTitleContains("Results".into()),
                timeout_ms: 15_000,
            }
        );
        dec.check_value = None;
        assert!(resolve_action_from_decision(&dec, &target_map, metrics).is_err());
        assert!(is_naturally_repeatable_action(&AgentAction::WaitFor {
            check: StepCheck::None,
            timeout_ms: 500
        }));
    }
}
