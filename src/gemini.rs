//! Gemini UI mechanics. No localized button text is used for control decisions.
mod delete;
mod history;
mod input;
mod media;
#[cfg(test)]
pub(crate) mod mock_cdp;
mod models;
mod pages;
mod stream;
mod system_tab;
mod url;

pub use crate::domain::{ModelOption, ThinkingOption};
use crate::{
    agent::CancelToken,
    browser_host::{self, TargetInfo},
    cdp::CdpClient,
};
pub use delete::{
    clear_web_history, clear_web_history_with_store, delete_web_conversation,
    delete_web_conversation_with_store,
};
pub use history::{list_web_conversations, list_web_conversations_with_tab_pool};
pub use input::AttachmentProgress;
pub(crate) use input::{
    evaluate_chip_poll, ChipPollState, CHIP_APPEAR_TIMEOUT, CHIP_UPLOAD_TIMEOUT,
};
pub use media::{read_web_usage, read_web_usage_with_identity};
pub use models::ModelCatalog;
pub(crate) use models::{
    model_probe_confirmed, normalize_model_label, probe_matches_model_aliases,
    probe_matches_thinking,
};
pub use pages::{fetch_page, BrowserFetchOutput};
pub(crate) use stream::{emit_observed, is_stream_finished, next_stream_delta, StreamWaitTracker};
pub use stream::{AskResult, StreamUpdate};
pub(crate) use system_tab::{
    is_nav_context_error, mark_pending_nav, navigate_tab_commit, poll_pending_nav,
    wait_for_default_context, SystemGeminiTab,
};
pub use url::is_reusable_gemini_url;
pub(crate) use url::{is_gemini_origin, is_gemini_page_url, is_gemini_usage_url, url_has_chat_id};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HumanPace {
    Fast,
    Low,
    High,
    Os,
}

#[allow(clippy::derivable_impls)]
impl Default for HumanPace {
    fn default() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self::Os
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::High
        }
    }
}

impl HumanPace {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fast" | "direct" | "immediate" | "none" | "off" | "0" => Some(Self::Fast),
            "low" | "normal" | "balanced" | "1" => Some(Self::Low),
            "high" | "safe" | "human" | "cautious" | "2" => Some(Self::High),
            "os" | "native" | "physical" | "3" => Some(Self::Os),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Low => "low",
            Self::High => "high",
            Self::Os => "os",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Fast => "fast (no artificial pointer/typing delays; quickest)",
            Self::Low => "low (balanced human mouse arc & short pauses)",
            Self::High => "high (cautious multi-step mouse, typing bursts & cooldown)",
            Self::Os => {
                "os (OS-level mouse/click via XTEST/SendInput/CGEvent; default on Linux Xvfb)"
            }
        }
    }

    pub fn uses_os_input(self) -> bool {
        self == Self::Os
    }
}

// 0 = unset, 1 = Fast, 2 = Low, 3 = High, 4 = Os
static HUMAN_PACE_OVERRIDE: AtomicU8 = AtomicU8::new(0);
pub(crate) fn pace_override() -> Option<String> {
    (HUMAN_PACE_OVERRIDE.load(Ordering::SeqCst) > 0)
        .then(|| load_human_pace(None).as_str().to_owned())
}

pub fn set_human_pace(store: Option<&crate::store::Store>, pace: HumanPace) {
    let code = match pace {
        HumanPace::Fast => 1,
        HumanPace::Low => 2,
        HumanPace::High => 3,
        HumanPace::Os => 4,
    };
    HUMAN_PACE_OVERRIDE.store(code, Ordering::SeqCst);
    if let Some(store) = store {
        let _ = store.put(
            "local",
            "runtime",
            "human_pace",
            &json!({ "pace": pace.as_str() }),
        );
    }
}

pub fn load_human_pace(store: Option<&crate::store::Store>) -> HumanPace {
    match HUMAN_PACE_OVERRIDE.load(Ordering::SeqCst) {
        1 => return HumanPace::Fast,
        2 => return HumanPace::Low,
        3 => return HumanPace::High,
        4 => return HumanPace::Os,
        _ => {}
    }
    if let Some(pace) = store
        .and_then(|s| s.get::<Value>("local", "runtime", "human_pace").ok())
        .and_then(|v| v["pace"].as_str().and_then(HumanPace::parse))
    {
        return pace;
    }
    HumanPace::default()
}

static STALLED_MOUSE_MOVE_PORTS: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();

pub(crate) fn is_mouse_move_stalled(port: u16) -> bool {
    port != 0
        && STALLED_MOUSE_MOVE_PORTS
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
            .is_ok_and(|set| set.contains(&port))
}

pub(crate) fn mark_mouse_move_stalled(port: u16) {
    if port != 0 {
        if let Ok(mut set) = STALLED_MOUSE_MOVE_PORTS
            .get_or_init(|| Mutex::new(HashSet::new()))
            .lock()
        {
            set.insert(port);
        }
    }
}

static JITTER_SEQ: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);

fn next_rand_u64() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let seq = JITTER_SEQ.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    let mut x = nanos ^ seq.rotate_left(17);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

pub(crate) fn jitter_u64(min: u64, max: u64) -> u64 {
    if max <= min {
        return min;
    }
    min + (next_rand_u64() % (max - min + 1))
}

pub(crate) fn jitter_f64() -> f64 {
    ((next_rand_u64() >> 11) as f64) / ((1u64 << 53) as f64)
}

#[derive(Serialize)]
pub struct AuthStatus {
    pub signed_in: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ChatSessionMode {
    NewChat,
    Continue,
    TempChat,
}

pub struct GeminiTab {
    pub(super) port: u16,
    pub(super) cdp: CdpClient,
    target: TargetInfo,
    pub(super) home_url: String,
    pub(super) input_lock: Option<Arc<Mutex<()>>>,
    pub(super) cancel: CancelToken,
    pub(super) deadline: Instant,
    pub(super) network: tokio::sync::broadcast::Receiver<Value>,
    pub(super) image_requests: std::collections::HashMap<String, String>,
    pub(super) cursor: Option<(f64, f64)>,
    pub(super) mouse_move_stalled: bool,
    pub(super) pace: HumanPace,
    pub(super) ready_probe: Value,
}

pub(crate) const MISSING_MODELS_RELOAD_GRACE: Duration = Duration::from_secs(6);
pub(crate) const READINESS_WARNING_DELAY: Duration = Duration::from_secs(15);
pub(crate) const MIN_DEADLINE_FOR_RELOAD: Duration = Duration::from_secs(4);
pub(crate) const RELOAD_COMMIT_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, Debug)]
pub(crate) struct ReadinessPolicy {
    pub(crate) reload_after: Duration,
    pub(crate) warn_after: Duration,
    pub(crate) min_deadline_for_reload: Duration,
    pub(crate) reload_commit_timeout: Duration,
}

impl Default for ReadinessPolicy {
    fn default() -> Self {
        Self {
            reload_after: MISSING_MODELS_RELOAD_GRACE,
            warn_after: READINESS_WARNING_DELAY,
            min_deadline_for_reload: MIN_DEADLINE_FOR_RELOAD,
            reload_commit_timeout: RELOAD_COMMIT_TIMEOUT,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TempChatActivationPolicy {
    pub(crate) control_ready_timeout: Duration,
    pub(crate) verify_timeout: Duration,
    pub(crate) first_retry_after: Duration,
    pub(crate) retry_interval: Duration,
}

impl Default for TempChatActivationPolicy {
    fn default() -> Self {
        Self {
            control_ready_timeout: Duration::from_secs(12),
            verify_timeout: Duration::from_secs(8),
            first_retry_after: Duration::from_millis(1200),
            retry_interval: Duration::from_millis(1500),
        }
    }
}

pub(crate) trait TempChatActivationTarget {
    fn temp_check(&mut self) -> Result<(), String>;
    fn temp_probe(&mut self) -> Result<Value, String>;
    fn temp_human_click(&mut self) -> Result<Value, String>;
    fn temp_dom_click(&mut self) -> Result<Value, String>;
    fn temp_pause(&mut self) -> Result<(), String>;
}

pub(crate) fn activate_temporary_chat<T: TempChatActivationTarget>(
    target: &mut T,
    policy: TempChatActivationPolicy,
) -> Result<Option<Value>, String> {
    let probe_temporary = |t: &mut T| -> Result<Option<Value>, String> {
        match t.temp_probe() {
            Ok(v) if v["temporary"] == true => Ok(Some(v)),
            Ok(_) => Ok(None),
            Err(err) if is_nav_context_error(&err) => Ok(None),
            Err(err) => Err(err),
        }
    };

    let ready = Instant::now() + policy.control_ready_timeout;
    loop {
        target.temp_check()?;
        if let Some(probed) = probe_temporary(target)? {
            return Ok(Some(probed));
        }
        let clicked = match target.temp_human_click() {
            Ok(v) => v,
            Err(err) if is_nav_context_error(&err) => Value::Null,
            Err(err) => return Err(err),
        };
        if clicked["already_active"] == true {
            return Ok(probe_temporary(target)?);
        }
        if clicked["ok"] == true {
            break;
        }
        if Instant::now() >= ready {
            return Err("unsupported capability: temporary chat control unavailable".into());
        }
        target.temp_pause()?;
    }

    let until = Instant::now() + policy.verify_timeout;
    let mut next_retry = Instant::now() + policy.first_retry_after;
    let mut retry_attempt = 0u32;
    loop {
        target.temp_check()?;
        if let Some(probed) = probe_temporary(target)? {
            return Ok(Some(probed));
        }
        let now = Instant::now();
        if now >= until {
            return Err("UI contract changed: temporary chat activation not verified".into());
        }
        if now >= next_retry {
            let retried = match if retry_attempt == 0 {
                target.temp_human_click()
            } else {
                target.temp_dom_click()
            } {
                Ok(v) => v,
                Err(err) if is_nav_context_error(&err) => Value::Null,
                Err(err) => return Err(err),
            };
            retry_attempt = retry_attempt.saturating_add(1);
            next_retry = Instant::now() + policy.retry_interval;
            if retried["already_active"] == true {
                return Ok(probe_temporary(target)?);
            }
        }
        target.temp_pause()?;
    }
}

impl TempChatActivationTarget for GeminiTab {
    fn temp_check(&mut self) -> Result<(), String> {
        self.check()
    }

    fn temp_probe(&mut self) -> Result<Value, String> {
        self.probe()
    }

    fn temp_human_click(&mut self) -> Result<Value, String> {
        let input_lock = self.input_lock.clone();
        let _input_guard = input_lock
            .as_ref()
            .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        self.human_click("temporary", json!({}))
    }

    fn temp_dom_click(&mut self) -> Result<Value, String> {
        let input_lock = self.input_lock.clone();
        let _input_guard = input_lock
            .as_ref()
            .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        self.action("temporary", json!({}))
    }

    fn temp_pause(&mut self) -> Result<(), String> {
        self.pause_jitter(90, 165)
    }
}

pub(crate) type StageCallback<'a> = &'a mut dyn FnMut(&str, &str);

pub(crate) struct ReadinessWatch {
    wait_started: Instant,
    policy: ReadinessPolicy,
    mode: ChatSessionMode,
    allow_reload: bool,
    missing_models_since: Option<Instant>,
    reloaded_for_missing_models: bool,
    warned_slow_readiness: bool,
}

impl ReadinessWatch {
    pub(crate) fn new(policy: ReadinessPolicy, mode: ChatSessionMode, allow_reload: bool) -> Self {
        Self {
            wait_started: Instant::now(),
            policy,
            mode,
            allow_reload,
            missing_models_since: None,
            reloaded_for_missing_models: false,
            warned_slow_readiness: false,
        }
    }

    pub(crate) fn reset_missing_models(&mut self) {
        self.missing_models_since = None;
    }

    pub(crate) fn maybe_emit_warning(
        &mut self,
        last_probe: &Value,
        on_stage: &mut Option<StageCallback<'_>>,
    ) {
        if !self.warned_slow_readiness && self.wait_started.elapsed() >= self.policy.warn_after {
            self.warned_slow_readiness = true;
            if let Some(cb) = on_stage.as_deref_mut() {
                let msg = readiness_delay_warning(last_probe);
                cb("browser_warning", &msg);
            }
        }
    }

    pub(crate) fn should_reload(&mut self, probe: &Value, deadline: Instant) -> bool {
        if !self.allow_reload || self.reloaded_for_missing_models {
            return false;
        }
        if deadline.saturating_duration_since(Instant::now()) <= self.policy.min_deadline_for_reload
        {
            self.missing_models_since = None;
            return false;
        }
        if can_reload_missing_models(probe, self.mode) {
            let since = *self.missing_models_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= self.policy.reload_after {
                self.reloaded_for_missing_models = true;
                self.missing_models_since = None;
                return true;
            }
        } else {
            self.missing_models_since = None;
        }
        false
    }
}

pub(crate) fn can_reload_missing_models(probe: &Value, mode: ChatSessionMode) -> bool {
    let doc_ready = probe["ready"].as_bool().unwrap_or(true);
    let editor_ready = probe["editor"] == true;
    let signed_in = probe["signed_in"] == true;
    let models_missing = probe["models"] == false;
    let not_verifying = probe["verification"] != true;
    let not_generating = probe["generating"] != true;
    // Never reload a temporary chat when continuing a session (even if response_count
    // transiently reads 0 during hydration) or when it already has responses.
    let temp_protected = probe["temporary"] == true
        && (mode == ChatSessionMode::Continue || probe["response_count"].as_u64().unwrap_or(0) > 0);
    doc_ready
        && editor_ready
        && signed_in
        && models_missing
        && not_verifying
        && not_generating
        && !temp_protected
}

pub(crate) fn readiness_delay_warning(last_probe: &Value) -> String {
    let flag = |name: &str| match last_probe[name].as_bool() {
        Some(true) => "true",
        Some(false) => "false",
        None => "unknown",
    };
    format!(
        "Browser page is taking longer than expected to become ready (editor={}, models={}, signed_in={}, verification={}). Run /account view or `vxc account view` to inspect the browser.",
        flag("editor"),
        flag("models"),
        flag("signed_in"),
        flag("verification")
    )
}

fn readiness_error(error: String, last_probe: &Value) -> String {
    let lower = error.to_ascii_lowercase();
    if !lower.contains("deadline") && !lower.contains("timed out") {
        return error;
    }
    let flag = |name: &str| match last_probe[name].as_bool() {
        Some(true) => "true",
        Some(false) => "false",
        None => "unknown",
    };
    format!(
        "deadline exceeded: browser controls not ready (editor={}, models={}, signed_in={}, verification={}); show the browser window or use headless mode",
        flag("editor"),
        flag("models"),
        flag("signed_in"),
        flag("verification")
    )
}

impl GeminiTab {
    pub fn set_control(&mut self, cancel: CancelToken, deadline: Instant) {
        self.cancel = cancel.clone();
        self.deadline = deadline;
        self.cdp.set_control(cancel, deadline);
    }

    pub(super) fn sync_deadline(&mut self) {
        self.cdp.set_control(self.cancel.clone(), self.deadline);
    }

    pub fn set_pace(&mut self, pace: HumanPace) {
        self.pace = pace;
    }

    pub fn set_input_lock(&mut self, lock: Option<Arc<Mutex<()>>>) {
        self.input_lock = lock;
    }

    pub fn initial_probe(&self) -> &Value {
        &self.ready_probe
    }

    pub fn read_tab_health(&mut self) -> crate::tab_pool::TabHealthSnapshot {
        let probe_deadline = self
            .deadline
            .min(Instant::now() + crate::tab_pool::TabHealthPolicy::PROBE_TIMEOUT);
        self.cdp.set_control(self.cancel.clone(), probe_deadline);
        let snap = crate::tab_pool::read_tab_health_cdp(&mut self.cdp);
        self.sync_deadline();
        snap
    }

    pub fn reload_and_wait_ready(
        &mut self,
        mode: ChatSessionMode,
        on_stage: &mut dyn FnMut(&str, &str),
    ) -> Result<Value, String> {
        let pending_nav = system_tab::mark_pending_nav(&mut self.cdp);
        self.cdp.call("Page.reload", json!({}))?;
        if pending_nav {
            let nav_deadline = self.deadline.min(Instant::now() + Duration::from_secs(10));
            while Instant::now() < nav_deadline {
                self.check()?;
                if !system_tab::poll_pending_nav(&mut self.cdp)? {
                    break;
                }
                self.pause(40)?;
            }
        }
        let mut stage_cb = Some(on_stage);
        let probed = self.wait_ready(mode, ReadinessPolicy::default(), &mut stage_cb)?;
        self.ready_probe = probed.clone();
        Ok(probed)
    }

    pub(super) fn eval(&mut self, expression: &str) -> Result<Value, String> {
        let result = self.cdp.call(
            "Runtime.evaluate",
            json!({"expression":expression,"returnByValue":true,"awaitPromise":true}),
        )?;
        if result.get("exceptionDetails").is_some() {
            return Err("adapter JavaScript failed; inspect the local adapter fixture".into());
        }
        Ok(result["result"]["value"].clone())
    }

    pub(super) fn action(&mut self, op: &str, args: Value) -> Result<Value, String> {
        let mut args = args;
        args["op"] = json!(op);
        self.eval(&format!(
            "({})({args})",
            crate::adapter::script("driver.js")?
        ))
    }

    pub(super) fn check(&self) -> Result<(), String> {
        self.cancel.check()?;
        if Instant::now() >= self.deadline {
            return Err("deadline exceeded".into());
        }
        Ok(())
    }

    pub(super) fn pause(&self, ms: u64) -> Result<(), String> {
        if self.cancel.sleep_or_cancelled(Duration::from_millis(ms)) {
            return Err("cancelled".into());
        }
        self.check()
    }

    pub(super) fn pause_jitter(&self, min_ms: u64, max_ms: u64) -> Result<(), String> {
        self.pause(jitter_u64(min_ms, max_ms))
    }

    pub(super) fn human_pause(&self, min_ms: u64, max_ms: u64) -> Result<(), String> {
        // Keep tight unit-test or near-expired deadlines unaffected.
        if self.deadline.saturating_duration_since(Instant::now()) < Duration::from_secs(3) {
            return self.check();
        }
        match self.pace {
            HumanPace::Fast => self.check(),
            HumanPace::Low => self.pause_jitter(min_ms, max_ms),
            HumanPace::High | HumanPace::Os => {
                self.pause_jitter(min_ms.saturating_mul(5) / 2, max_ms.saturating_mul(3))
            }
        }
    }

    pub(super) fn probe(&mut self) -> Result<Value, String> {
        let value = self.action("probe", json!({}))?;
        if value["verification"] == true {
            return Err("verification required".into());
        }
        Ok(value)
    }

    pub fn wait_owned_response(&mut self, expected: u64) -> Result<(), String> {
        let until = Instant::now() + Duration::from_secs(12);
        loop {
            self.collect_image_requests();
            let probe = self.probe()?;
            if probe["response_count"].as_u64() == Some(expected) && probe["generating"] != true {
                return Ok(());
            }
            if Instant::now() >= until {
                return Err("UI contract changed: saved response count differs".into());
            }
            self.pause(100)?;
        }
    }

    pub fn verify_owned_turns(&mut self, expected: u64) -> Result<(), String> {
        if self.probe()?["response_count"].as_u64() != Some(expected) {
            return Err(
                "UI contract changed: owned conversation was modified outside this service".into(),
            );
        }
        Ok(())
    }

    pub fn attach(
        port: u16,
        target: TargetInfo,
        mode: ChatSessionMode,
        cancel: CancelToken,
        deadline: Instant,
        capture_media: bool,
    ) -> Result<Self, String> {
        Self::attach_with_home_url(
            port,
            target,
            browser_host::GEMINI_APP_URL,
            mode,
            cancel,
            deadline,
            capture_media,
        )
    }

    pub fn attach_with_home_url(
        port: u16,
        target: TargetInfo,
        home_url: &str,
        mode: ChatSessionMode,
        cancel: CancelToken,
        deadline: Instant,
        capture_media: bool,
    ) -> Result<Self, String> {
        Self::attach_inner(
            port,
            target,
            home_url.to_owned(),
            mode,
            false,
            cancel,
            deadline,
            capture_media,
            None,
            ReadinessPolicy::default(),
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn attach_with_home_url_and_stage(
        port: u16,
        target: TargetInfo,
        home_url: &str,
        mode: ChatSessionMode,
        cancel: CancelToken,
        deadline: Instant,
        capture_media: bool,
        input_lock: Option<Arc<Mutex<()>>>,
        on_stage: &mut dyn FnMut(&str, &str),
    ) -> Result<Self, String> {
        Self::attach_inner(
            port,
            target,
            home_url.to_owned(),
            mode,
            false,
            cancel,
            deadline,
            capture_media,
            input_lock,
            ReadinessPolicy::default(),
            Some(on_stage),
        )
    }

    /// Attach to an already-open Gemini tab, starting a fresh chat in-tab when requested
    /// instead of creating a new browser tab or window.
    pub fn attach_reused(
        port: u16,
        target: TargetInfo,
        mode: ChatSessionMode,
        cancel: CancelToken,
        deadline: Instant,
        capture_media: bool,
    ) -> Result<Self, String> {
        Self::attach_reused_with_home_url(
            port,
            target,
            browser_host::GEMINI_APP_URL,
            mode,
            cancel,
            deadline,
            capture_media,
        )
    }

    pub fn attach_reused_with_home_url(
        port: u16,
        target: TargetInfo,
        home_url: &str,
        mode: ChatSessionMode,
        cancel: CancelToken,
        deadline: Instant,
        capture_media: bool,
    ) -> Result<Self, String> {
        Self::attach_inner(
            port,
            target,
            home_url.to_owned(),
            mode,
            true,
            cancel,
            deadline,
            capture_media,
            None,
            ReadinessPolicy::default(),
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn attach_reused_with_home_url_and_stage(
        port: u16,
        target: TargetInfo,
        home_url: &str,
        mode: ChatSessionMode,
        cancel: CancelToken,
        deadline: Instant,
        capture_media: bool,
        input_lock: Option<Arc<Mutex<()>>>,
        on_stage: &mut dyn FnMut(&str, &str),
    ) -> Result<Self, String> {
        Self::attach_inner(
            port,
            target,
            home_url.to_owned(),
            mode,
            true,
            cancel,
            deadline,
            capture_media,
            input_lock,
            ReadinessPolicy::default(),
            Some(on_stage),
        )
    }

    fn wait_ready(
        &mut self,
        mode: ChatSessionMode,
        policy: ReadinessPolicy,
        on_stage: &mut Option<StageCallback<'_>>,
    ) -> Result<Value, String> {
        const VERIFICATION_GRACE: Duration = Duration::from_secs(6);
        let mut last_probe = Value::Null;
        let mut saw_transition = false;
        let mut verification_since: Option<Instant> = None;
        let mut watch = ReadinessWatch::new(policy, mode, true);
        let prepared: Result<Value, String> = (|| loop {
            self.check()?;
            let probed = match self.action("probe", json!({})) {
                Ok(v) => v,
                Err(err) if is_nav_context_error(&err) => {
                    saw_transition = true;
                    watch.reset_missing_models();
                    watch.maybe_emit_warning(&last_probe, on_stage);
                    self.pause_jitter(150, 260)?;
                    continue;
                }
                Err(err) => return Err(err),
            };
            last_probe = probed;
            if last_probe["verification"] == true {
                saw_transition = true;
                watch.reset_missing_models();
                if self.deadline.saturating_duration_since(Instant::now()) <= Duration::from_secs(3)
                {
                    return Err("verification required".into());
                }
                let started = *verification_since.get_or_insert_with(Instant::now);
                if started.elapsed() >= VERIFICATION_GRACE {
                    return Err("verification required".into());
                }
                watch.maybe_emit_warning(&last_probe, on_stage);
                self.pause_jitter(220, 380)?;
                continue;
            }
            verification_since = None;
            if last_probe["url"]
                .as_str()
                .is_some_and(|u| u.contains("accounts.google.com"))
            {
                return Err("sign in required".into());
            }
            let doc_ready = last_probe["ready"].as_bool().unwrap_or(true);
            if doc_ready && last_probe["editor"] == true && last_probe["models"] == true {
                watch.reset_missing_models();
                if !saw_transition {
                    return Ok(last_probe.clone());
                }
                let first_url = last_probe["url"].as_str().map(str::to_owned);
                self.human_pause(220, 420)?;
                match self.action("probe", json!({})) {
                    Ok(confirmed)
                        if confirmed["verification"] != true
                            && confirmed["ready"].as_bool().unwrap_or(true)
                            && confirmed["editor"] == true
                            && confirmed["models"] == true
                            && confirmed["url"].as_str() == first_url.as_deref() =>
                    {
                        return Ok(confirmed);
                    }
                    Ok(other) => {
                        last_probe = other;
                        watch.maybe_emit_warning(&last_probe, on_stage);
                        self.pause_jitter(150, 260)?;
                        continue;
                    }
                    Err(err) if is_nav_context_error(&err) => {
                        watch.maybe_emit_warning(&last_probe, on_stage);
                        self.pause_jitter(150, 260)?;
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            }
            saw_transition = true;
            if watch.should_reload(&last_probe, self.deadline) {
                if let Some(cb) = on_stage.as_deref_mut() {
                    cb(
                        "reloading_tab",
                        "model selector missing while signed in; reloading Gemini page",
                    );
                }
                let pending_nav = system_tab::mark_pending_nav(&mut self.cdp);
                self.cdp.call("Page.reload", json!({}))?;
                if pending_nav {
                    let commit_deadline =
                        (Instant::now() + policy.reload_commit_timeout).min(self.deadline);
                    while Instant::now() < commit_deadline {
                        self.check()?;
                        if !system_tab::poll_pending_nav(&mut self.cdp)? {
                            break;
                        }
                        watch.maybe_emit_warning(&last_probe, on_stage);
                        self.pause(40)?;
                    }
                } else {
                    watch.maybe_emit_warning(&last_probe, on_stage);
                    self.pause_jitter(250, 400)?;
                }
                continue;
            }
            watch.maybe_emit_warning(&last_probe, on_stage);
            self.pause_jitter(110, 190)?;
        })();
        prepared.map_err(|error| readiness_error(error, &last_probe))
    }

    fn reset_in_tab_to_new_chat(
        &mut self,
        mode: ChatSessionMode,
        policy: ReadinessPolicy,
        on_stage: &mut Option<StageCallback<'_>>,
    ) -> Result<Value, String> {
        let want_persistent = mode == ChatSessionMode::NewChat;
        let is_clean = |probe: &Value| {
            probe["editor"] == true
                && probe["models"] == true
                && probe["response_count"].as_u64().unwrap_or(0) == 0
                && !probe["url"].as_str().is_some_and(url_has_chat_id)
                && (!want_persistent || probe["temporary"] != true)
        };
        let initial = self.probe()?;
        if initial["generating"] == true {
            return Err("reused browser tab is generating; retry after completion".into());
        }
        if is_clean(&initial) {
            return Ok(initial);
        }
        let click_deadline = Instant::now() + Duration::from_secs(4);
        let mut next_click = Instant::now();
        while Instant::now() < click_deadline {
            self.check()?;
            let current = self.probe()?;
            if is_clean(&current) {
                return Ok(current);
            }
            if Instant::now() >= next_click {
                let clicked = {
                    let input_lock = self.input_lock.clone();
                    let _input_guard = input_lock
                        .as_ref()
                        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
                    self.human_click("new_chat", json!({}))?["ok"] == true
                };
                next_click = Instant::now() + Duration::from_millis(jitter_u64(380, 620));
                if clicked && Instant::now() >= click_deadline {
                    let post_click = Instant::now() + Duration::from_millis(600);
                    while Instant::now() < post_click {
                        self.pause(100)?;
                        let probed = self.probe()?;
                        if is_clean(&probed) {
                            return Ok(probed);
                        }
                    }
                }
            }
            self.pause_jitter(60, 110)?;
        }
        // Fallback: navigate within the exact same existing tab rather than opening a new tab.
        self.cdp
            .call("Page.navigate", json!({"url": self.home_url}))?;
        self.wait_ready(mode, policy, on_stage)?;
        let settle_deadline = Instant::now() + Duration::from_secs(6);
        loop {
            self.check()?;
            let current = match self.probe() {
                Ok(v) => v,
                Err(err) if is_nav_context_error(&err) => {
                    self.pause_jitter(120, 200)?;
                    continue;
                }
                Err(err) => return Err(err),
            };
            if is_clean(&current) {
                return Ok(current);
            }
            if Instant::now() >= settle_deadline {
                return Err(
                    "UI contract changed: could not start a new chat in existing tab".into(),
                );
            }
            self.pause_jitter(60, 110)?;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn attach_inner(
        port: u16,
        target: TargetInfo,
        home_url: String,
        mode: ChatSessionMode,
        reset_reused: bool,
        cancel: CancelToken,
        deadline: Instant,
        capture_media: bool,
        input_lock: Option<Arc<Mutex<()>>>,
        policy: ReadinessPolicy,
        mut on_stage: Option<StageCallback<'_>>,
    ) -> Result<Self, String> {
        let cdp = CdpClient::connect(port, &browser_host::ws_path_from_url(&target.ws_url)?)?;
        let network = cdp.subscribe();
        let mut tab = Self {
            port,
            cdp,
            network,
            image_requests: std::collections::HashMap::new(),
            target,
            home_url,
            input_lock,
            cancel,
            deadline,
            cursor: None,
            mouse_move_stalled: is_mouse_move_stalled(port),
            pace: load_human_pace(None),
            ready_probe: Value::Null,
        };
        tab.cdp.set_control(tab.cancel.clone(), tab.deadline);
        tab.cdp.call("Runtime.enable", json!({}))?;
        wait_for_default_context(&mut tab.network, &tab.target.url, &tab.cancel, tab.deadline)?;
        let _ = tab.cdp.call(
            "Emulation.setFocusEmulationEnabled",
            json!({"enabled": true}),
        );
        if capture_media {
            tab.cdp.call(
                "Network.enable",
                json!({"maxTotalBufferSize":67108864,"maxResourceBufferSize":33554432}),
            )?;
        }
        tab.ready_probe = tab.wait_ready(mode, policy, &mut on_stage)?;
        if reset_reused && mode != ChatSessionMode::Continue {
            tab.ready_probe = tab.reset_in_tab_to_new_chat(mode, policy, &mut on_stage)?;
        }
        if mode == ChatSessionMode::NewChat
            && tab.ready_probe["response_count"].as_u64().unwrap_or(0) != 0
        {
            return Err("new chat target already contains messages".into());
        }
        if mode != ChatSessionMode::Continue && tab.ready_probe["has_draft"] == true {
            // Gemini can restore a draft into a freshly created /app target.
            // Clear only this newly owned non-empty composer; continuations refuse unexpected drafts.
            // Emulate focus without Page.bringToFront so visible Chrome windows do not steal OS focus.
            let input_lock = tab.input_lock.clone();
            let _input_guard = input_lock
                .as_ref()
                .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
            let _ = tab.cdp.call(
                "Emulation.setFocusEmulationEnabled",
                json!({"enabled": true}),
            );
            if tab.action("select_draft", json!({}))?["ok"] != true {
                return Err("UI contract changed: new composer unavailable".into());
            }
            for kind in ["keyDown", "keyUp"] {
                tab.cdp.call("Input.dispatchKeyEvent",json!({"type":kind,"key":"Backspace","code":"Backspace","windowsVirtualKeyCode":8}))?;
            }
        }
        if mode == ChatSessionMode::TempChat {
            if let Some(probed) =
                activate_temporary_chat(&mut tab, TempChatActivationPolicy::default())?
            {
                tab.ready_probe = probed;
            }
        }
        Ok(tab)
    }

    pub fn check_auth_status(&mut self) -> Result<AuthStatus, String> {
        self.check_auth_status_expecting(false)
    }

    pub fn check_auth_status_expecting(
        &mut self,
        expect_signed_in: bool,
    ) -> Result<AuthStatus, String> {
        let now = Instant::now();
        let ready = now + Duration::from_secs(8);
        let signed_out_until = if expect_signed_in {
            now + Duration::from_secs(2)
        } else {
            now
        };
        loop {
            let probe = match self.probe() {
                Ok(v) => v,
                Err(err) if is_nav_context_error(&err) => {
                    if Instant::now() >= ready {
                        return Ok(AuthStatus { signed_in: false });
                    }
                    self.pause_jitter(120, 200)?;
                    continue;
                }
                Err(err) => return Err(err),
            };
            if probe["signed_in"] == true {
                return Ok(AuthStatus { signed_in: true });
            }
            if probe["signed_out"] == true && Instant::now() >= signed_out_until {
                return Ok(AuthStatus { signed_in: false });
            }
            if Instant::now() >= ready {
                return Ok(AuthStatus { signed_in: false });
            }
            self.pause(100)?;
        }
    }

    pub fn into_target(self) -> TargetInfo {
        self.target
    }

    /// A fresh CDP connection stops only this owned target after the original call was cancelled.
    pub fn stop_owned(port: u16, target: &str) -> Result<(), String> {
        let target = browser_host::list_targets(port)?
            .into_iter()
            .find(|t| t.id == target)
            .ok_or("owned target gone")?;
        let mut cdp = CdpClient::connect(port, &browser_host::ws_path_from_url(&target.ws_url)?)?;
        cdp.set_control(CancelToken::new(), Instant::now() + Duration::from_secs(2));
        cdp.call("Runtime.evaluate",json!({"expression":format!("({})({})",crate::adapter::script("driver.js")?,json!({"op":"stop"})),"returnByValue":true}))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gemini::mock_cdp::MockCdpServer;

    #[test]
    fn attach_deadline_reports_last_readiness_flags_without_page_content() {
        let server = MockCdpServer::start_results(1, Duration::from_secs(2), |request, _| {
            if request["method"] == "Runtime.evaluate" {
                json!({"result":{"type":"object","value":{
                    "editor":true,"models":false,"signed_in":true,"verification":false,
                    "url":"https://gemini.google.com/app/private-path?token=private-token",
                    "private_account":"person@example.invalid"
                }}})
            } else {
                json!({})
            }
        });
        let result = GeminiTab::attach(
            server.port,
            server.gemini_target(),
            ChatSessionMode::NewChat,
            CancelToken::new(),
            Instant::now() + Duration::from_millis(500),
            false,
        );
        server.join();
        let error = result.err().unwrap();
        assert!(error.contains("editor=true, models=false, signed_in=true, verification=false"));
        assert!(error.contains("show the browser window or use headless mode"));
        assert!(!error.contains("private"));
        assert!(!error.contains("person@"));
        assert_eq!(
            crate::domain::ServiceError::backend(error, false).code,
            crate::domain::ErrorCode::DeadlineExceeded
        );
    }

    #[test]
    fn readiness_context_does_not_change_cancel_or_sign_in_errors() {
        for error in ["cancelled", "sign in required", "verification required"] {
            assert_eq!(readiness_error(error.into(), &Value::Null), error);
        }
        assert!(
            readiness_error("CDP deadline exceeded".into(), &Value::Null).contains(
                "editor=unknown, models=unknown, signed_in=unknown, verification=unknown"
            )
        );
        let submitted = crate::domain::ServiceError::backend("deadline exceeded".into(), true);
        assert_eq!(
            submitted.code,
            crate::domain::ErrorCode::SubmissionOutcomeUnknown
        );
        assert_eq!(submitted.retry, "after_reconcile");
        let verification =
            crate::domain::ServiceError::backend("verification required".into(), false);
        assert_eq!(
            verification.code,
            crate::domain::ErrorCode::VerificationRequired
        );
    }

    #[test]
    fn attach_recovers_from_transient_default_execution_context_and_settles() {
        let eval_count = Arc::new(AtomicU64::new(0));
        let eval_counter = eval_count.clone();
        let server = MockCdpServer::start(1, Duration::from_secs(6), move |request, _| {
            if request["method"] == "Runtime.evaluate" {
                let n = eval_counter.fetch_add(1, Ordering::SeqCst) + 1;
                match n {
                    1 => json!({
                        "id": request["id"],
                        "error": {"code": -32000, "message": "Cannot find default execution context"}
                    }),
                    2 => json!({
                        "id": request["id"],
                        "result": {"result": {"type": "object", "value": {
                            "ready": false, "editor": true, "models": true,
                            "signed_in": true, "verification": false,
                            "url": "https://gemini.google.com/app", "response_count": 0
                        }}}
                    }),
                    _ => json!({
                        "id": request["id"],
                        "result": {"result": {"type": "object", "value": {
                            "ready": true, "editor": true, "models": true,
                            "signed_in": true, "verification": false,
                            "url": "https://gemini.google.com/app", "response_count": 0
                        }}}
                    }),
                }
            } else {
                json!({"id": request["id"], "result": {}})
            }
        });
        let tab = GeminiTab::attach(
            server.port,
            server.gemini_target(),
            ChatSessionMode::NewChat,
            CancelToken::new(),
            Instant::now() + Duration::from_secs(10),
            false,
        )
        .expect("attach should recover from transient context error");
        assert_eq!(tab.initial_probe()["ready"], true);
        assert_eq!(eval_count.load(Ordering::SeqCst), 4);
        drop(tab);
        server.join();
    }

    #[test]
    fn attach_allows_transient_verification_challenge_to_clear() {
        let eval_count = Arc::new(AtomicU64::new(0));
        let eval_counter = eval_count.clone();
        let server = MockCdpServer::start(1, Duration::from_secs(6), move |request, _| {
            if request["method"] == "Runtime.evaluate" {
                let n = eval_counter.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    json!({
                        "id": request["id"],
                        "result": {"result": {"type": "object", "value": {
                            "ready": false, "editor": false, "models": false,
                            "signed_in": false, "verification": true,
                            "url": "https://gemini.google.com/app", "response_count": 0
                        }}}
                    })
                } else {
                    json!({
                        "id": request["id"],
                        "result": {"result": {"type": "object", "value": {
                            "ready": true, "editor": true, "models": true,
                            "signed_in": true, "verification": false,
                            "url": "https://gemini.google.com/app", "response_count": 0
                        }}}
                    })
                }
            } else {
                json!({"id": request["id"], "result": {}})
            }
        });
        let tab = GeminiTab::attach(
            server.port,
            server.gemini_target(),
            ChatSessionMode::NewChat,
            CancelToken::new(),
            Instant::now() + Duration::from_secs(10),
            false,
        )
        .expect("attach should succeed once transient verification clears");
        assert_eq!(tab.initial_probe()["verification"], false);
        assert_eq!(eval_count.load(Ordering::SeqCst), 3);
        drop(tab);
        server.join();
    }

    #[test]
    fn check_auth_status_expecting_waits_for_hydration_after_transient_signed_out() {
        let eval_count = Arc::new(AtomicU64::new(0));
        let eval_counter = eval_count.clone();
        let server = MockCdpServer::start(1, Duration::from_secs(6), move |request, _| {
            if request["method"] == "Runtime.evaluate" {
                let n = eval_counter.fetch_add(1, Ordering::SeqCst) + 1;
                match n {
                    // 1: attach wait_ready probe (editor ready, signed_out momentarily true)
                    1 => json!({
                        "id": request["id"],
                        "result": {"result": {"type": "object", "value": {
                            "ready": true, "editor": true, "models": true,
                            "signed_in": false, "signed_out": true, "verification": false,
                            "url": "https://gemini.google.com/app", "response_count": 0
                        }}}
                    }),
                    // 2: first check_auth_status_expecting(true) probe still sees signed_out
                    2 => json!({
                        "id": request["id"],
                        "result": {"result": {"type": "object", "value": {
                            "ready": true, "editor": true, "models": true,
                            "signed_in": false, "signed_out": true, "verification": false,
                            "url": "https://gemini.google.com/app", "response_count": 0
                        }}}
                    }),
                    // 3+: hydration finishes and signed_in flips true
                    _ => json!({
                        "id": request["id"],
                        "result": {"result": {"type": "object", "value": {
                            "ready": true, "editor": true, "models": true,
                            "signed_in": true, "signed_out": false, "verification": false,
                            "url": "https://gemini.google.com/app", "response_count": 0
                        }}}
                    }),
                }
            } else {
                json!({"id": request["id"], "result": {}})
            }
        });
        let mut tab = GeminiTab::attach(
            server.port,
            server.gemini_target(),
            ChatSessionMode::NewChat,
            CancelToken::new(),
            Instant::now() + Duration::from_secs(10),
            false,
        )
        .unwrap();
        let auth = tab.check_auth_status_expecting(true).unwrap();
        assert!(auth.signed_in);
        assert!(eval_count.load(Ordering::SeqCst) >= 3);
        drop(tab);
        server.join();
    }

    #[test]
    fn can_reload_missing_models_respects_safety_guards() {
        assert!(can_reload_missing_models(
            &json!({
                "ready": true,
                "editor": true,
                "signed_in": true,
                "models": false,
                "verification": false,
                "generating": false,
                "temporary": false,
                "response_count": 0
            }),
            ChatSessionMode::NewChat
        ));
        // Signed-out or anonymous pages should not reload.
        assert!(!can_reload_missing_models(
            &json!({
                "ready": true, "editor": true, "signed_in": false, "models": false
            }),
            ChatSessionMode::NewChat
        ));
        // Generating or verifying tabs must not be interrupted.
        assert!(!can_reload_missing_models(
            &json!({
                "ready": true, "editor": true, "signed_in": true, "models": false, "generating": true
            }),
            ChatSessionMode::NewChat
        ));
        assert!(!can_reload_missing_models(
            &json!({
                "ready": true, "editor": true, "signed_in": true, "models": false, "verification": true
            }),
            ChatSessionMode::NewChat
        ));
        // Temporary chats with existing responses must not lose history on reload.
        assert!(!can_reload_missing_models(
            &json!({
                "ready": true, "editor": true, "signed_in": true, "models": false,
                "temporary": true, "response_count": 1
            }),
            ChatSessionMode::TempChat
        ));
        // Continuing a temporary chat must never reload even if response_count transiently reads 0.
        assert!(!can_reload_missing_models(
            &json!({
                "ready": true, "editor": true, "signed_in": true, "models": false,
                "temporary": true, "response_count": 0
            }),
            ChatSessionMode::Continue
        ));
        // A fresh temporary chat with 0 responses is safe to reload.
        assert!(can_reload_missing_models(
            &json!({
                "ready": true, "editor": true, "signed_in": true, "models": false,
                "temporary": true, "response_count": 0
            }),
            ChatSessionMode::TempChat
        ));
    }

    #[test]
    fn attach_reloads_once_when_models_missing_and_recovers() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let reloads = Arc::new(AtomicU64::new(0));
        let reload_counter = reloads.clone();
        let server = MockCdpServer::start(1, Duration::from_secs(6), move |request, _| {
            if request["method"] == "Page.reload" {
                reload_counter.fetch_add(1, Ordering::SeqCst);
                json!({"id": request["id"], "result": {}})
            } else if request["method"] == "Runtime.evaluate" {
                let reloaded = reload_counter.load(Ordering::SeqCst) > 0;
                json!({
                    "id": request["id"],
                    "result": {"result": {"type": "object", "value": {
                        "ready": true,
                        "editor": true,
                        "models": reloaded,
                        "signed_in": true,
                        "verification": false,
                        "generating": false,
                        "temporary": false,
                        "response_count": 0,
                        "url": "https://gemini.google.com/app"
                    }}}
                })
            } else {
                json!({"id": request["id"], "result": {}})
            }
        });
        let mut stages: Vec<(String, String)> = Vec::new();
        let mut on_stage = |stage: &str, detail: &str| {
            stages.push((stage.to_owned(), detail.to_owned()));
        };
        let tab = GeminiTab::attach_inner(
            server.port,
            server.gemini_target(),
            browser_host::GEMINI_APP_URL.to_owned(),
            ChatSessionMode::NewChat,
            false,
            CancelToken::new(),
            Instant::now() + Duration::from_secs(6),
            false,
            None,
            ReadinessPolicy {
                reload_after: Duration::from_millis(120),
                warn_after: Duration::from_secs(5),
                min_deadline_for_reload: Duration::from_millis(200),
                ..ReadinessPolicy::default()
            },
            Some(&mut on_stage),
        )
        .unwrap();
        assert_eq!(reloads.load(Ordering::SeqCst), 1);
        assert_eq!(tab.initial_probe()["models"], true);
        assert!(stages.iter().any(|(s, _)| s == "reloading_tab"));
        assert!(!stages.iter().any(|(s, _)| s == "browser_warning"));
        drop(tab);
        server.join();
    }

    #[test]
    fn attach_emits_browser_warning_once_when_readiness_stalls() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let reloads = Arc::new(AtomicU64::new(0));
        let reload_counter = reloads.clone();
        let server = MockCdpServer::start(1, Duration::from_secs(4), move |request, _| {
            if request["method"] == "Page.reload" {
                reload_counter.fetch_add(1, Ordering::SeqCst);
                json!({"id": request["id"], "result": {}})
            } else if request["method"] == "Runtime.evaluate" {
                json!({
                    "id": request["id"],
                    "result": {"result": {"type": "object", "value": {
                        "ready": true,
                        "editor": true,
                        "models": false,
                        "signed_in": true,
                        "verification": false,
                        "generating": false,
                        "temporary": false,
                        "response_count": 0,
                        "url": "https://gemini.google.com/app"
                    }}}
                })
            } else {
                json!({"id": request["id"], "result": {}})
            }
        });
        let mut stages: Vec<(String, String)> = Vec::new();
        let mut on_stage = |stage: &str, detail: &str| {
            stages.push((stage.to_owned(), detail.to_owned()));
        };
        let err = GeminiTab::attach_inner(
            server.port,
            server.gemini_target(),
            browser_host::GEMINI_APP_URL.to_owned(),
            ChatSessionMode::NewChat,
            false,
            CancelToken::new(),
            Instant::now() + Duration::from_millis(900),
            false,
            None,
            ReadinessPolicy {
                reload_after: Duration::from_millis(100),
                warn_after: Duration::from_millis(250),
                min_deadline_for_reload: Duration::from_millis(200),
                ..ReadinessPolicy::default()
            },
            Some(&mut on_stage),
        )
        .err()
        .unwrap();
        server.join();
        assert!(err.contains("models=false"), "unexpected err: {err}");
        // Reload must be attempted at most once even if models stays false.
        assert_eq!(reloads.load(Ordering::SeqCst), 1);
        let warnings: Vec<&String> = stages
            .iter()
            .filter(|(s, _)| s == "browser_warning")
            .map(|(_, d)| d)
            .collect();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("/account view"), "{warnings:?}");
        assert!(warnings[0].contains("vxc account view"), "{warnings:?}");
        assert!(warnings[0].contains("models=false"), "{warnings:?}");
    }

    #[test]
    fn attach_skips_reload_when_deadline_is_nearly_exhausted() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let reloads = Arc::new(AtomicU64::new(0));
        let reload_counter = reloads.clone();
        let server = MockCdpServer::start(1, Duration::from_secs(3), move |request, _| {
            if request["method"] == "Page.reload" {
                reload_counter.fetch_add(1, Ordering::SeqCst);
                json!({"id": request["id"], "result": {}})
            } else if request["method"] == "Runtime.evaluate" {
                json!({
                    "id": request["id"],
                    "result": {"result": {"type": "object", "value": {
                        "ready": true,
                        "editor": true,
                        "models": false,
                        "signed_in": true,
                        "verification": false,
                        "url": "https://gemini.google.com/app"
                    }}}
                })
            } else {
                json!({"id": request["id"], "result": {}})
            }
        });
        let err = GeminiTab::attach_inner(
            server.port,
            server.gemini_target(),
            browser_host::GEMINI_APP_URL.to_owned(),
            ChatSessionMode::NewChat,
            false,
            CancelToken::new(),
            Instant::now() + Duration::from_millis(450),
            false,
            None,
            ReadinessPolicy {
                reload_after: Duration::from_millis(50),
                warn_after: Duration::from_secs(5),
                min_deadline_for_reload: Duration::from_secs(4),
                ..ReadinessPolicy::default()
            },
            None,
        )
        .err()
        .unwrap();
        server.join();
        assert_eq!(reloads.load(Ordering::SeqCst), 0);
        assert!(err.contains("editor=true, models=false, signed_in=true"));
    }

    #[test]
    fn attach_emits_browser_warning_during_repeated_nav_context_errors() {
        let server = MockCdpServer::start(1, Duration::from_secs(3), move |request, _| {
            if request["method"] == "Runtime.evaluate" {
                json!({
                    "id": request["id"],
                    "error": {"code": -32000, "message": "Execution context was destroyed."}
                })
            } else {
                json!({"id": request["id"], "result": {}})
            }
        });
        let mut warnings = Vec::new();
        let mut on_stage = |stage: &str, detail: &str| {
            if stage == "browser_warning" {
                warnings.push(detail.to_owned());
            }
        };
        let _ = GeminiTab::attach_inner(
            server.port,
            server.gemini_target(),
            browser_host::GEMINI_APP_URL.to_owned(),
            ChatSessionMode::NewChat,
            false,
            CancelToken::new(),
            Instant::now() + Duration::from_millis(650),
            false,
            None,
            ReadinessPolicy {
                reload_after: Duration::from_secs(5),
                warn_after: Duration::from_millis(180),
                min_deadline_for_reload: Duration::from_millis(200),
                ..ReadinessPolicy::default()
            },
            Some(&mut on_stage),
        );
        server.join();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("/account view"), "{warnings:?}");
    }

    #[test]
    fn attach_waits_for_pending_nav_commit_after_reload() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let reloads = Arc::new(AtomicU64::new(0));
        let poll_count = Arc::new(AtomicU64::new(0));
        let r = reloads.clone();
        let p = poll_count.clone();
        let server = MockCdpServer::start(1, Duration::from_secs(6), move |request, _| {
            if request["method"] == "Page.reload" {
                r.fetch_add(1, Ordering::SeqCst);
                json!({"id": request["id"], "result": {}})
            } else if request["method"] == "Runtime.evaluate" {
                let expr = request["params"]["expression"].as_str().unwrap_or("");
                if expr.contains("window.__volvoxcodePendingNav = true") {
                    json!({"id": request["id"], "result": {"result": {"type": "boolean", "value": true}}})
                } else if expr == "window.__volvoxcodePendingNav === true" {
                    // Simulate 2 polls still on old DOM before reload commits.
                    let n = p.fetch_add(1, Ordering::SeqCst) + 1;
                    let still_old = n <= 2;
                    json!({"id": request["id"], "result": {"result": {"type": "boolean", "value": still_old}}})
                } else {
                    // Only report models=true once reload has committed (poll_count >= 3).
                    let committed = p.load(Ordering::SeqCst) >= 3;
                    json!({
                        "id": request["id"],
                        "result": {"result": {"type": "object", "value": {
                            "ready": true,
                            "editor": true,
                            "models": committed,
                            "signed_in": true,
                            "verification": false,
                            "url": "https://gemini.google.com/app"
                        }}}
                    })
                }
            } else {
                json!({"id": request["id"], "result": {}})
            }
        });
        let tab = GeminiTab::attach_inner(
            server.port,
            server.gemini_target(),
            browser_host::GEMINI_APP_URL.to_owned(),
            ChatSessionMode::NewChat,
            false,
            CancelToken::new(),
            Instant::now() + Duration::from_secs(6),
            false,
            None,
            ReadinessPolicy {
                reload_after: Duration::from_millis(80),
                warn_after: Duration::from_secs(5),
                min_deadline_for_reload: Duration::from_millis(200),
                ..ReadinessPolicy::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(reloads.load(Ordering::SeqCst), 1);
        assert!(poll_count.load(Ordering::SeqCst) >= 3);
        assert_eq!(tab.initial_probe()["models"], true);
        drop(tab);
        server.join();
    }

    #[test]
    fn attach_caps_pending_nav_wait_when_reload_never_commits() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let reloads = Arc::new(AtomicU64::new(0));
        let r = reloads.clone();
        let server = MockCdpServer::start(1, Duration::from_secs(4), move |request, _| {
            if request["method"] == "Page.reload" {
                r.fetch_add(1, Ordering::SeqCst);
                json!({"id": request["id"], "result": {}})
            } else if request["method"] == "Runtime.evaluate" {
                let expr = request["params"]["expression"].as_str().unwrap_or("");
                if expr.contains("window.__volvoxcodePendingNav = true")
                    || expr == "window.__volvoxcodePendingNav === true"
                {
                    // Simulate a reload that never clears the pending-nav marker.
                    json!({"id": request["id"], "result": {"result": {"type": "boolean", "value": true}}})
                } else {
                    let reloaded = r.load(Ordering::SeqCst) > 0;
                    json!({
                        "id": request["id"],
                        "result": {"result": {"type": "object", "value": {
                            "ready": true,
                            "editor": true,
                            "models": reloaded,
                            "signed_in": true,
                            "verification": false,
                            "url": "https://gemini.google.com/app"
                        }}}
                    })
                }
            } else {
                json!({"id": request["id"], "result": {}})
            }
        });
        let tab = GeminiTab::attach_inner(
            server.port,
            server.gemini_target(),
            browser_host::GEMINI_APP_URL.to_owned(),
            ChatSessionMode::NewChat,
            false,
            CancelToken::new(),
            Instant::now() + Duration::from_secs(4),
            false,
            None,
            ReadinessPolicy {
                reload_after: Duration::from_millis(80),
                warn_after: Duration::from_secs(5),
                min_deadline_for_reload: Duration::from_millis(200),
                reload_commit_timeout: Duration::from_millis(150),
            },
            None,
        )
        .unwrap();
        assert_eq!(reloads.load(Ordering::SeqCst), 1);
        assert_eq!(tab.initial_probe()["models"], true);
        drop(tab);
        server.join();
    }

    #[test]
    fn jitter_helpers_stay_within_bounds() {
        for _ in 0..64 {
            let v = jitter_u64(10, 25);
            assert!((10..=25).contains(&v), "out of bounds: {v}");
            assert_eq!(jitter_u64(42, 42), 42);
            let f = jitter_f64();
            assert!((0.0..1.0).contains(&f), "out of bounds: {f}");
        }
    }

    #[test]
    fn read_tab_health_and_reload_and_wait_ready_detects_heap_leak_and_reloads_once() {
        let reloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reloads_srv = Arc::clone(&reloads);
        let server = MockCdpServer::start(1, Duration::from_secs(4), move |request, _| {
            let method = request["method"].as_str().unwrap_or("");
            if method == "Performance.getMetrics" {
                json!({
                    "id": request["id"],
                    "result": {
                        "metrics": [
                            {"name": "JSHeapUsedSize", "value": 900_000_000.0},
                            {"name": "JSEventListeners", "value": 5200.0}
                        ]
                    }
                })
            } else if method == "Page.reload" {
                reloads_srv.fetch_add(1, Ordering::SeqCst);
                json!({"id": request["id"], "result": {}})
            } else if method == "Runtime.evaluate" {
                let expr = request["params"]["expression"].as_str().unwrap_or("");
                if expr == "1" {
                    json!({"id": request["id"], "result": {"result": {"type": "number", "value": 1}}})
                } else if expr.contains("__volvoxcodePendingNav") {
                    json!({"id": request["id"], "result": {"result": {"type": "boolean", "value": false}}})
                } else {
                    json!({
                        "id": request["id"],
                        "result": {"result": {"type": "object", "value": {
                            "ready": true,
                            "editor": true,
                            "models": true,
                            "signed_in": true,
                            "verification": false,
                            "generating": false,
                            "url": "https://gemini.google.com/app/chat-1"
                        }}}
                    })
                }
            } else {
                json!({"id": request["id"], "result": {}})
            }
        });

        let mut tab = GeminiTab::attach_with_home_url(
            server.port,
            server.gemini_target(),
            browser_host::GEMINI_APP_URL,
            ChatSessionMode::Continue,
            CancelToken::new(),
            Instant::now() + Duration::from_secs(4),
            false,
        )
        .unwrap();

        let health = tab.read_tab_health();
        assert_eq!(health.js_heap_used_bytes, 900_000_000);
        assert_eq!(health.js_event_listeners, 5_200);
        assert_eq!(
            crate::tab_pool::TabHealthPolicy::needs_reload(&health),
            Some(crate::tab_pool::TabHealthReason::Heap)
        );

        let mut on_stage = |_: &str, _: &str| {};
        let probed = tab
            .reload_and_wait_ready(ChatSessionMode::Continue, &mut on_stage)
            .unwrap();
        assert_eq!(reloads.load(Ordering::SeqCst), 1);
        assert_eq!(probed["editor"], true);
        drop(tab);
        server.join();
    }

    struct FakeTempChatTarget {
        temporary: bool,
        control_available: bool,
        human_clicks: usize,
        dom_clicks: usize,
        activate_on_human_click: Option<usize>,
        activate_on_dom_click: Option<usize>,
        nav_errors_remaining: usize,
    }

    impl FakeTempChatTarget {
        fn new() -> Self {
            Self {
                temporary: false,
                control_available: true,
                human_clicks: 0,
                dom_clicks: 0,
                activate_on_human_click: None,
                activate_on_dom_click: None,
                nav_errors_remaining: 0,
            }
        }
    }

    impl TempChatActivationTarget for FakeTempChatTarget {
        fn temp_check(&mut self) -> Result<(), String> {
            Ok(())
        }

        fn temp_probe(&mut self) -> Result<Value, String> {
            if self.nav_errors_remaining > 0 {
                self.nav_errors_remaining -= 1;
                return Err("Execution context was destroyed.".into());
            }
            Ok(json!({ "temporary": self.temporary }))
        }

        fn temp_human_click(&mut self) -> Result<Value, String> {
            self.human_clicks += 1;
            if self.temporary {
                return Ok(json!({ "ok": true, "already_active": true }));
            }
            if !self.control_available {
                return Ok(json!({ "ok": false }));
            }
            if self.activate_on_human_click == Some(self.human_clicks) {
                self.temporary = true;
            }
            Ok(json!({ "ok": true }))
        }

        fn temp_dom_click(&mut self) -> Result<Value, String> {
            self.dom_clicks += 1;
            if self.temporary {
                return Ok(json!({ "ok": true }));
            }
            if !self.control_available {
                return Ok(json!({ "ok": false }));
            }
            if self.activate_on_dom_click == Some(self.dom_clicks) {
                self.temporary = true;
            }
            Ok(json!({ "ok": true }))
        }

        fn temp_pause(&mut self) -> Result<(), String> {
            std::thread::sleep(Duration::from_millis(5));
            Ok(())
        }
    }

    fn fast_temp_policy() -> TempChatActivationPolicy {
        TempChatActivationPolicy {
            control_ready_timeout: Duration::from_millis(60),
            verify_timeout: Duration::from_millis(250),
            first_retry_after: Duration::from_millis(25),
            retry_interval: Duration::from_millis(25),
        }
    }

    #[test]
    fn temp_chat_activation_retries_human_click_then_falls_back_to_dom_click() {
        // 1. Already active: succeeds without clicking.
        let mut already = FakeTempChatTarget::new();
        already.temporary = true;
        activate_temporary_chat(&mut already, fast_temp_policy()).unwrap();
        assert_eq!(already.human_clicks, 0);
        assert_eq!(already.dom_clicks, 0);

        // 2. First human_click dropped (e.g. concurrent tab focus/hydration race), second succeeds.
        let mut retry_human = FakeTempChatTarget::new();
        retry_human.activate_on_human_click = Some(2);
        activate_temporary_chat(&mut retry_human, fast_temp_policy()).unwrap();
        assert_eq!(retry_human.human_clicks, 2);
        assert_eq!(retry_human.dom_clicks, 0);

        // 3. Both CDP human_clicks dropped; DOM click fallback succeeds (even across transient nav errors).
        let mut dom_fallback = FakeTempChatTarget::new();
        dom_fallback.activate_on_dom_click = Some(1);
        dom_fallback.nav_errors_remaining = 2;
        activate_temporary_chat(&mut dom_fallback, fast_temp_policy()).unwrap();
        assert_eq!(dom_fallback.human_clicks, 2);
        assert_eq!(dom_fallback.dom_clicks, 1);

        // 4. Control unavailable: returns unsupported capability error.
        let mut unavailable = FakeTempChatTarget::new();
        unavailable.control_available = false;
        let err = activate_temporary_chat(&mut unavailable, fast_temp_policy()).unwrap_err();
        assert!(err.contains("temporary chat control unavailable"), "{err}");

        // 5. Control clickable but never activates: returns verification error after retries + DOM fallback.
        let mut stuck = FakeTempChatTarget::new();
        let err = activate_temporary_chat(&mut stuck, fast_temp_policy()).unwrap_err();
        assert!(
            err.contains("temporary chat activation not verified"),
            "{err}"
        );
        assert_eq!(stuck.human_clicks, 2);
        assert!(stuck.dom_clicks >= 1);
    }
}
