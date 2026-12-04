//! Autonomous Triggers: 5-field UTC Cron scheduler + Webhook firing.
use crate::{
    agent::CancelToken,
    core::{event_bus::GlobalEventBus, orchestrator::SessionOrchestrator},
    domain::{id, now_ms, Result, ServiceError},
    rpc::pb,
    store::Store,
};
use std::{sync::Arc, time::Duration};

/// Validates that `expr` is a well-formed 5-field UTC cron expression (`min hour dom mon dow`).
pub fn validate_cron_expr(expr: &str) -> Result<()> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(ServiceError::invalid(
            "cron_expr must have 5 whitespace-separated fields: min hour dom mon dow",
        ));
    }
    let bounds = [(0u32, 59u32), (0, 23), (1, 31), (1, 12), (0, 6)];
    for (spec, (lo, hi)) in fields.into_iter().zip(bounds) {
        if !field_syntax_valid(spec, lo, hi) {
            return Err(ServiceError::invalid(format!(
                "invalid cron field '{spec}' (expected range {lo}..={hi})"
            )));
        }
    }
    Ok(())
}

fn field_syntax_valid(spec: &str, min_val: u32, max_val: u32) -> bool {
    if spec.is_empty() {
        return false;
    }
    for part in spec.split(',') {
        if part.is_empty() {
            return false;
        }
        let (range_part, step) = match part.split_once('/') {
            Some((r, s)) => match s.parse::<u32>() {
                Ok(n) if n > 0 => (r, n),
                _ => return false,
            },
            None => (part, 1),
        };
        let _ = step;
        if range_part == "*" {
            continue;
        } else if let Some((a, b)) = range_part.split_once('-') {
            let (Ok(lo), Ok(hi)) = (a.parse::<u32>(), b.parse::<u32>()) else {
                return false;
            };
            let hi_limit = if max_val == 6 { 7 } else { max_val };
            if lo > hi || lo < min_val || hi > hi_limit {
                return false;
            }
        } else {
            let Ok(n) = range_part.parse::<u32>() else {
                return false;
            };
            let hi_limit = if max_val == 6 { 7 } else { max_val };
            if n < min_val || n > hi_limit {
                return false;
            }
        }
    }
    true
}

/// Computes the next UTC fire timestamp in milliseconds strictly after `after_ms`.
pub fn next_cron_fire_ms(expr: &str, after_ms: i64) -> Option<i64> {
    if validate_cron_expr(expr).is_err() {
        return None;
    }
    let start_min = (after_ms.max(0) / 60_000) + 1;
    // Scan up to 366 days ahead (527,040 minutes).
    const MAX_SCAN_MINUTES: i64 = 366 * 24 * 60;
    for offset in 0..MAX_SCAN_MINUTES {
        let candidate_min = start_min + offset;
        let epoch_secs = (candidate_min * 60) as u64;
        if cron_matches_utc_minute(expr, epoch_secs) {
            return Some(candidate_min * 60_000);
        }
    }
    None
}

/// Checks if a standard 5-field UTC cron expression (`min hour dom mon dow`) matches `epoch_secs`.
pub fn cron_matches_utc_minute(expr: &str, epoch_secs: u64) -> bool {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return false;
    }
    let (min, hour, dom, mon, dow) = utc_components(epoch_secs);
    field_matches(fields[0], min, 0, 59)
        && field_matches(fields[1], hour, 0, 23)
        && field_matches(fields[2], dom, 1, 31)
        && field_matches(fields[3], mon, 1, 12)
        && field_matches(fields[4], dow, 0, 6)
}

fn field_matches(spec: &str, value: u32, min_val: u32, max_val: u32) -> bool {
    for part in spec.split(',') {
        let (range_part, step) = match part.split_once('/') {
            Some((r, s)) => match s.parse::<u32>() {
                Ok(n) if n > 0 => (r, n),
                _ => return false,
            },
            None => (part, 1),
        };
        let (start, end) = if range_part == "*" {
            (min_val, max_val)
        } else if let Some((a, b)) = range_part.split_once('-') {
            match (a.parse::<u32>(), b.parse::<u32>()) {
                (Ok(lo), Ok(hi)) if lo <= hi => (lo, hi),
                _ => return false,
            }
        } else {
            match range_part.parse::<u32>() {
                Ok(n) => {
                    let normalized = if max_val == 6 && n == 7 { 0 } else { n };
                    if normalized == value {
                        return true;
                    }
                    continue;
                }
                Err(_) => return false,
            }
        };
        if value >= start && value <= end && (value - start).is_multiple_of(step) {
            return true;
        }
    }
    false
}

/// Converts Unix epoch seconds to UTC `(minute, hour, day_of_month, month, day_of_week 0=Sun..6=Sat)`.
fn utc_components(epoch_secs: u64) -> (u32, u32, u32, u32, u32) {
    let secs_of_day = epoch_secs % 86400;
    let hour = (secs_of_day / 3600) as u32;
    let minute = ((secs_of_day % 3600) / 60) as u32;
    let days = (epoch_secs / 86400) as i64;
    let dow = ((days + 4).rem_euclid(7)) as u32; // 1970-01-01 was Thursday (4)
    let z = days + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let dom = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let mon = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (minute, hour, dom, mon, dow)
}

pub struct TriggerEngine {
    store: Store,
    orchestrator: Arc<SessionOrchestrator>,
    global_bus: Arc<GlobalEventBus>,
}

impl TriggerEngine {
    pub fn new(
        store: Store,
        orchestrator: Arc<SessionOrchestrator>,
        global_bus: Arc<GlobalEventBus>,
    ) -> Self {
        Self {
            store,
            orchestrator,
            global_bus,
        }
    }

    /// Fires a trigger immediately (by ID), optionally substituting `{{payload}}` in the prompt template.
    pub fn fire_trigger(
        &self,
        trigger: &pb::Trigger,
        trigger_kind: &str,
        payload_override: Option<&str>,
    ) -> Result<pb::SendInputResponse> {
        let session_id = match trigger.target_session_id.as_deref() {
            Some(sid) if !sid.is_empty() => sid.to_string(),
            _ => {
                let created = self.store.create_session(
                    pb::CreateSessionRequest {
                        workspace_id: trigger.workspace_id.clone(),
                        title: Some(format!("[Trigger] {}", trigger.name)),
                        profile_id: None,
                        model: None,
                        isolation: pb::SessionIsolation::SharedDir as i32,
                        policy_override: None,
                        temporary: false,
                    },
                    None,
                    None,
                )?;
                self.global_bus
                    .publish(pb::global_event::Payload::SessionChanged(created.clone()));
                created.id
            }
        };

        let prompt = match payload_override {
            Some(body) if trigger.prompt_template.contains("{{payload}}") => {
                trigger.prompt_template.replace("{{payload}}", body)
            }
            Some(body) if !body.is_empty() => {
                format!("{}\n\nWebhook payload:\n{}", trigger.prompt_template, body)
            }
            _ => trigger.prompt_template.clone(),
        };

        let now = now_ms();
        // Cron triggers deduplicate within the same UTC minute; webhooks and manual runs
        // get a unique fire ID so rapid back-to-back events are never silently collapsed.
        let idempotency_key = if trigger_kind == "cron" {
            format!("trg:{}:{}", trigger.id, now / 60_000)
        } else {
            format!("trg:{}:{}", trigger.id, id("fire"))
        };
        let resp = self.orchestrator.send_input(
            pb::SendInputRequest {
                session_id,
                idempotency_key,
                origin: Some(pb::InputOrigin {
                    channel_id: format!("trigger:{trigger_kind}"),
                    actor_id: format!("trigger:{}", trigger.id),
                    actor_name: trigger.name.clone(),
                    external_message_id: None,
                }),
                parts: vec![pb::ContentPart {
                    kind: Some(pb::content_part::Kind::Text(prompt)),
                }],
                busy_policy: pb::BusyPolicy::Queue as i32,
                model_override: None,
            },
            trigger_kind,
        )?;
        let next_fire_at_ms = match trigger.schedule.as_ref() {
            Some(pb::trigger::Schedule::CronExpr(expr)) if trigger.enabled => {
                next_cron_fire_ms(expr, now)
            }
            _ => None,
        };
        let _ = self
            .store
            .mark_trigger_fired(&trigger.id, now, next_fire_at_ms);
        Ok(resp)
    }

    pub fn fire_now(&self, trigger_id: &str) -> Result<pb::SendInputResponse> {
        let trigger = self.store.get_trigger(trigger_id)?;
        self.fire_trigger(&trigger, "manual", None)
    }

    pub fn fire_webhook(&self, slug: &str, body: &str) -> Result<pb::SendInputResponse> {
        let Some(trigger) = self.store.find_webhook_trigger(slug)? else {
            return Err(ServiceError::not_found(format!(
                "no enabled webhook trigger for slug '{slug}'"
            )));
        };
        self.fire_trigger(&trigger, "webhook", Some(body))
    }

    /// Spawns the background Cron scheduler task when a Tokio runtime is active.
    pub fn spawn_cron_loop(self: &Arc<Self>, cancel: CancelToken) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let engine = Arc::clone(self);
        handle.spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(20)) => {
                        engine.tick_cron();
                    }
                }
            }
        });
    }

    pub fn tick_cron(&self) {
        let now = now_ms();
        let now_min = now / 60_000;
        let epoch_secs = (now / 1000) as u64;
        let Ok(triggers) = self.store.list_triggers(None) else {
            return;
        };
        for trigger in triggers {
            if !trigger.enabled {
                continue;
            }
            let Some(pb::trigger::Schedule::CronExpr(expr)) = trigger.schedule.as_ref() else {
                continue;
            };
            if trigger
                .last_fired_at_ms
                .is_some_and(|last| last / 60_000 == now_min)
            {
                continue;
            }
            if cron_matches_utc_minute(expr, epoch_secs) {
                let _ = self.fire_trigger(&trigger, "cron", None);
            }
        }
    }
}
