use super::{jitter_u64, GeminiTab};
use crate::{
    agent::CancelToken,
    browser_host::{self, TargetInfo},
    cdp::CdpClient,
};
use base64::Engine;
use serde_json::{json, Value};
use std::{
    path::Path,
    time::{Duration, Instant},
};

/// Read an owned usage page without preparing a composer or submitting a turn.
pub fn read_web_usage(
    port: u16,
    target: TargetInfo,
    cancel: CancelToken,
    deadline: Instant,
) -> Result<Value, String> {
    read_web_usage_with_identity(port, target, cancel, deadline).map(|(usage, _)| usage)
}

/// Read an owned usage page and return `(usage_json, observed_identity)`.
pub fn read_web_usage_with_identity(
    port: u16,
    target: TargetInfo,
    cancel: CancelToken,
    deadline: Instant,
) -> Result<(Value, Option<String>), String> {
    let mut cdp = CdpClient::connect(port, &browser_host::ws_path_from_url(&target.ws_url)?)?;
    cdp.set_control(cancel.clone(), deadline);
    cdp.call("Runtime.enable", json!({}))?;
    let _ = cdp.call(
        "Emulation.setFocusEmulationEnabled",
        json!({"enabled": true}),
    );
    let script = crate::adapter::script("usage.js")?;
    let expression = format!(
        "(() => {{ if (location.origin !== 'https://gemini.google.com') return {{state: location.hostname === 'accounts.google.com' ? 'auth_required' : 'loading', url: location.href}}; const out = ({script}); let identity = null; try {{ const wiz = window.WIZ_global_data; if (wiz && typeof wiz.oPEP7c === 'string' && wiz.oPEP7c.includes('@')) identity = wiz.oPEP7c.trim().toLowerCase(); if (!identity) {{ const btn = document.querySelector('a[aria-label*=\"Google Account\"], a[aria-label*=\"Google 계정\"], button[aria-label*=\"Google Account\"], button[aria-label*=\"Google 계정\"], a[href*=\"accounts.google.com/SignOutOptions\"]'); const m = (btn?.getAttribute('aria-label') || '').match(/[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\\.[A-Za-z]{{2,}}/); if (m) identity = m[0].toLowerCase(); }} }} catch (_) {{}} return Object.assign({{}}, out, {{url: location.href, identity}}); }})()"
    );
    let mut page_present_since: Option<Instant> = None;
    loop {
        cancel.check()?;
        let now = Instant::now();
        if page_present_since.is_some_and(|since| {
            now.saturating_duration_since(since) >= crate::account::WEB_USAGE_DOM_GRACE
        }) || (now >= deadline && page_present_since.is_some())
        {
            return Err("UI contract changed: the usage page did not expose supported usage counters; check https://gemini.google.com/usage in the browser".into());
        }
        if now >= deadline {
            return Err("deadline exceeded: web account usage page was not ready; show the browser window and try /usage again".into());
        }
        let result = match cdp.call(
            "Runtime.evaluate",
            json!({
                "expression": expression, "returnByValue": true, "awaitPromise": true
            }),
        ) {
            Ok(v) => v,
            Err(err) if super::is_nav_context_error(&err) => {
                page_present_since = None;
                if cancel.sleep_or_cancelled(Duration::from_millis(jitter_u64(160, 260))) {
                    return Err("cancelled".into());
                }
                continue;
            }
            Err(err) => return Err(err),
        };
        if result.get("exceptionDetails").is_some() {
            return Err("UI contract changed: usage adapter JavaScript failed".into());
        }
        let value = &result["result"]["value"];
        if value["page_present"] == true {
            page_present_since.get_or_insert_with(Instant::now);
        } else {
            page_present_since = None;
        }
        match value["state"].as_str() {
            Some("ready") => {
                let observed = value["identity"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                return Ok((value["usage"].clone(), observed));
            }
            Some("auth_required") => {
                return Err("sign in required: use /account login, then try /usage again".into());
            }
            Some("verification") => {
                return Err(
                    "verification required on the browser host; run /account view or /account status for recovery instructions"
                        .into(),
                );
            }
            _ => (),
        }
        if cancel.sleep_or_cancelled(Duration::from_millis(jitter_u64(160, 260))) {
            return Err("cancelled".into());
        }
    }
}

impl GeminiTab {
    pub(super) fn collect_image_requests(&mut self) {
        loop {
            match self.network.try_recv() {
                Ok(event) => {
                    let p = &event["params"];
                    if p["type"] == "Image" {
                        let url = p["response"]["url"]
                            .as_str()
                            .or_else(|| p["request"]["url"].as_str());
                        if let (Some(url), Some(id)) = (url, p["requestId"].as_str()) {
                            if self.image_requests.len() >= 128 {
                                self.image_requests.clear();
                            }
                            self.image_requests.insert(url.into(), id.into());
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    }

    pub fn download_generated_media(&mut self, destination: &Path) -> Result<Vec<String>, String> {
        // A fresh recovery connection has no observed response bodies. Enable
        // cached page resources before reading an already loaded/revoked blob.
        self.cdp.call("Page.enable", json!({}))?;
        let until = Instant::now() + Duration::from_secs(12);
        let media = loop {
            self.collect_image_requests();
            let media = self.action("media", json!({}))?;
            if media.as_array().is_some_and(|v| !v.is_empty()) || Instant::now() >= until {
                break media;
            }
            self.probe()?;
            self.pause(100)?;
        };
        let media = media.as_array().ok_or("invalid media state")?;
        if media.is_empty() {
            return Err("unsupported capability: no generated media elements".into());
        }
        let mut paths = Vec::new();
        for (index, item) in media.iter().enumerate() {
            let url = item["url"].as_str().ok_or("missing media URL")?;
            // Read the image already loaded by this owned page. This avoids cross-origin fetch restrictions
            // and does not change browser-wide download settings or copy authentication cookies.
            let frame = self.cdp.call("Page.getFrameTree", json!({}))?;
            let resource = if let Some(request) = self.image_requests.get(url) {
                self.cdp
                    .call("Network.getResponseBody", json!({"requestId":request}))
                    .map(|v| json!({"content":v["body"],"base64Encoded":v["base64Encoded"]}))
            } else {
                Err("image response was not observed".into())
            }
            .or_else(|_| {
                self.cdp.call(
                    "Page.getResourceContent",
                    json!({"frameId":frame["frameTree"]["frame"]["id"],"url":url}),
                )
            });
            let encoded = match resource {
                Ok(value) if value["base64Encoded"] == true => value["content"]
                    .as_str()
                    .ok_or("image resource has no content")?
                    .to_owned(),
                _ => {
                    let js = format!(
                        "(async()=>{{try{{const r=await fetch({});if(!r.ok)return null;const b=await r.blob();if(b.size>33554432)return null;return await new Promise(ok=>{{const reader=new FileReader();reader.onload=()=>ok(reader.result);reader.onerror=()=>ok(null);reader.readAsDataURL(b);}});}}catch{{return null;}}}})()",
                        serde_json::to_string(url).unwrap()
                    );
                    let result = self.eval(&js)?;
                    result
                        .as_str()
                        .and_then(|s| s.split_once(','))
                        .ok_or("generated image exists but its bytes could not be read; retry download without regenerating")?
                        .1
                        .to_owned()
                }
            };
            if encoded.len() > 44 * 1024 * 1024 {
                return Err("generated media exceeds 32 MiB".into());
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|e| e.to_string())?;
            if bytes.len() > 32 * 1024 * 1024 {
                return Err("generated media exceeds 32 MiB".into());
            }
            let extension = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                "png"
            } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
                "jpg"
            } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
                "webp"
            } else {
                return Err("unsupported generated media type".into());
            };
            let path = destination.join(format!("image-{}.{}", index + 1, extension));
            std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
            paths.push(path.to_string_lossy().into());
        }
        Ok(paths)
    }
}
