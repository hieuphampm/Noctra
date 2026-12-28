use crate::browser::{
    detect_auth_barrier, detect_sensitive_keywords, BrowserAuthBarrier, BrowserElement,
    BrowserFormInfo, BrowserHeading, BrowserSession, BrowserTable, CuaBrowserBinding,
};
use crate::error::{AppError, AppResult};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use url::Url;

pub type CuaFuture<'a> = Pin<Box<dyn Future<Output = AppResult<serde_json::Value>> + Send + 'a>>;

pub trait CuaRunner: Send + Sync {
    fn call<'a>(&'a self, tool: &'a str, args: serde_json::Value) -> CuaFuture<'a>;
    fn is_mock(&self) -> bool {
        false
    }
}

pub struct CliCuaRunner {
    binary_path: PathBuf,
}

impl CliCuaRunner {
    pub fn new() -> Self {
        Self {
            binary_path: resolve_cua_driver_binary(),
        }
    }
}

fn resolve_cua_driver_binary() -> PathBuf {
    if let Ok(custom) = std::env::var("CUA_DRIVER_PATH") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.exists() {
                return p;
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let candidate = PathBuf::from(local_app_data)
                .join("Programs")
                .join("trycua")
                .join("cua-driver-rs")
                .join("bin")
                .join("cua-driver.exe");
            if candidate.exists() {
                return candidate;
            }
        }
    }

    PathBuf::from("cua-driver")
}

impl CuaRunner for CliCuaRunner {
    fn call<'a>(&'a self, tool: &'a str, args: serde_json::Value) -> CuaFuture<'a> {
        Box::pin(async move {
            let payload = serde_json::to_vec(&args)?;
            let mut cmd = Command::new(&self.binary_path);
            cmd.arg(tool)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

            #[cfg(target_os = "windows")]
            {
                const CREATE_NO_WINDOW: u32 = 0x08000000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }

            let mut child = cmd.spawn().map_err(|e| {
                AppError::Browser(format!(
                    "Failed to launch cua-driver ('{}'): {e}. Install cua-driver and ensure its daemon is running.",
                    self.binary_path.display()
                ))
            })?;

            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(&payload).await.map_err(|e| {
                    AppError::Browser(format!("Failed writing arguments to cua-driver {tool}: {e}"))
                })?;
                let _ = stdin.shutdown().await;
            }

            let output = tokio::time::timeout(Duration::from_secs(45), child.wait_with_output())
                .await
                .map_err(|_| {
                    AppError::Browser(format!("cua-driver '{tool}' timed out after 45s"))
                })?
                .map_err(|e| {
                    AppError::Browser(format!("Failed waiting on cua-driver '{tool}': {e}"))
                })?;

            let stdout_str = String::from_utf8_lossy(&output.stdout);
            let stderr_str = String::from_utf8_lossy(&output.stderr);
            let trimmed_out = stdout_str.trim();

            if let Ok(raw_json) = serde_json::from_str::<serde_json::Value>(trimmed_out) {
                let unwrapped = raw_json
                    .get("structuredContent")
                    .cloned()
                    .unwrap_or(raw_json);
                let is_structured_refusal = unwrapped.get("refusal").is_some()
                    || unwrapped.get("status").and_then(|v| v.as_str()) == Some("refused")
                    || unwrapped.get("code").is_some();

                if !output.status.success() && !is_structured_refusal {
                    let msg = extract_cua_error_message(&unwrapped)
                        .unwrap_or_else(|| trimmed_out.to_string());
                    return Err(AppError::Browser(format!(
                        "cua-driver '{tool}' error: {msg}"
                    )));
                }
                return Ok(unwrapped);
            }

            if !output.status.success() {
                let detail = if !stderr_str.trim().is_empty() {
                    stderr_str.trim()
                } else {
                    trimmed_out
                };
                return Err(AppError::Browser(format!(
                    "cua-driver '{tool}' exited with {}: {detail}",
                    output.status
                )));
            }

            Ok(serde_json::json!({ "ok": true, "raw": trimmed_out }))
        })
    }
}

pub fn extract_cua_error_message(val: &serde_json::Value) -> Option<String> {
    if let Some(refusal) = val.get("refusal") {
        let code = refusal.get("code").and_then(|v| v.as_str()).unwrap_or("refused");
        let msg = refusal
            .get("message")
            .and_then(|v| v.as_str())
            .or_else(|| val.get("hint").and_then(|v| v.as_str()))
            .unwrap_or("operation refused by cua-driver");
        return Some(format!("[{code}] {msg}"));
    }
    for key in ["message", "error", "suggestion", "hint"] {
        if let Some(s) = val.get(key).and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                return Some(s.trim().to_string());
            }
        }
    }
    None
}

pub fn refusal_code(val: &serde_json::Value) -> Option<&str> {
    val.get("refusal")
        .and_then(|r| r.get("code"))
        .and_then(|v| v.as_str())
        .or_else(|| val.get("code").and_then(|v| v.as_str()))
}

pub fn is_refused_or_error(val: &serde_json::Value) -> bool {
    val.get("isError").and_then(|v| v.as_bool()) == Some(true)
        || val.get("status").and_then(|v| v.as_str()) == Some("refused")
        || val.get("status").and_then(|v| v.as_str()) == Some("error")
        || val.get("refusal").is_some()
}

pub fn normalize_browser_preference(token: &str) -> Option<&'static str> {
    let lower = token
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ':' | ';'))
        .to_ascii_lowercase();
    match lower.as_str() {
        "auto" | "default" | "device" => Some("auto"),
        "brave" | "brave.exe" | "brave-browser" => Some("brave"),
        "chrome" | "chrome.exe" | "google-chrome" => Some("chrome"),
        "edge" | "msedge" | "msedge.exe" | "microsoft-edge" => Some("edge"),
        "vivaldi" | "vivaldi.exe" => Some("vivaldi"),
        "arc" | "arc.exe" => Some("arc"),
        "opera" | "opera.exe" => Some("opera"),
        "chromium" | "chromium.exe" => Some("chromium"),
        "firefox" | "firefox.exe" => Some("firefox"),
        _ => None,
    }
}

pub fn browser_display_name(kind: &str) -> &'static str {
    match kind {
        "brave" => "Brave",
        "chrome" => "Google Chrome",
        "edge" => "Microsoft Edge",
        "vivaldi" => "Vivaldi",
        "arc" => "Arc",
        "opera" => "Opera",
        "chromium" => "Chromium",
        "firefox" => "Firefox",
        _ => "Device Browser",
    }
}

pub fn classify_browser_identity(
    name: &str,
    bundle_id: Option<&str>,
    launch_path: Option<&str>,
) -> Option<(&'static str, &'static str)> {
    for raw in [Some(name), bundle_id, launch_path].into_iter().flatten() {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.is_empty() || lower.contains("cua-driver") || lower.contains("agentcursor") {
            continue;
        }
        // Extract filename stem if it looks like a path or command line
        let first_part = lower
            .trim_start_matches('"')
            .split(['"', ' '])
            .find(|s| !s.is_empty())
            .unwrap_or(&lower);
        let file_name = first_part
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(first_part);

        if file_name == "brave.exe"
            || file_name == "brave"
            || file_name == "brave-browser"
            || lower == "brave"
            || lower == "brave browser"
            || lower.contains("bravesoftware")
            || lower.contains("com.brave.browser")
        {
            return Some(("brave", "Brave"));
        }
        if file_name == "chrome.exe"
            || file_name == "chrome"
            || file_name == "google-chrome"
            || lower == "google chrome"
            || lower == "com.google.chrome"
        {
            return Some(("chrome", "Google Chrome"));
        }
        if file_name == "msedge.exe"
            || file_name == "msedge"
            || file_name == "microsoft-edge"
            || lower == "microsoft edge"
            || lower.contains("microsoft.microsoftedge")
            || lower == "com.microsoft.edgemac"
        {
            return Some(("edge", "Microsoft Edge"));
        }
        if file_name == "vivaldi.exe"
            || file_name == "vivaldi"
            || lower == "vivaldi"
            || lower.contains("com.vivaldi")
        {
            return Some(("vivaldi", "Vivaldi"));
        }
        if file_name == "arc.exe"
            || lower == "arc"
            || lower.contains("company.thebrowser.browser")
        {
            return Some(("arc", "Arc"));
        }
        if file_name == "opera.exe"
            || file_name == "opera"
            || lower == "opera"
            || lower.contains("operasoftware")
        {
            return Some(("opera", "Opera"));
        }
        if file_name == "chromium.exe"
            || file_name == "chromium"
            || file_name == "chromium-browser"
            || lower == "chromium"
            || lower.contains("org.chromium.chromium")
        {
            return Some(("chromium", "Chromium"));
        }
    }
    None
}

pub fn build_web_search_url(
    query: &str,
    browser_kind: &str,
    engine_override: Option<&str>,
) -> String {
    let encoded: String = url::form_urlencoded::byte_serialize(query.trim().as_bytes()).collect();
    let engine = engine_override
        .map(|e| e.trim().to_ascii_lowercase())
        .unwrap_or_else(|| {
            if browser_kind == "brave" {
                "brave".into()
            } else {
                "google".into()
            }
        });

    match engine.as_str() {
        "brave" => format!("https://search.brave.com/search?q={encoded}"),
        "duckduckgo" | "ddg" => format!("https://duckduckgo.com/?q={encoded}"),
        "bing" => format!("https://www.bing.com/search?q={encoded}"),
        _ => format!("https://www.google.com/search?q={encoded}"),
    }
}

pub fn sanitize_cua_session_label(conversation_id: &str) -> String {
    let clean: String = conversation_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(28)
        .collect();
    if clean.is_empty() {
        "noctra-browser".to_string()
    } else {
        format!("noctra-{clean}")
    }
}

pub async fn human_pause(
    runner: &dyn CuaRunner,
    base_ms: u64,
    step_seed: usize,
    cancel: &CancellationToken,
) -> AppResult<()> {
    if runner.is_mock() {
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }
        return Ok(());
    }
    // Subtle deterministic jitter (+0..90ms) so consecutive actions pace naturally like a human
    let jitter = ((step_seed.wrapping_mul(37)) % 90) as u64;
    tokio::select! {
        _ = cancel.cancelled() => Err(AppError::Cancelled),
        _ = tokio::time::sleep(Duration::from_millis(base_ms + jitter)) => Ok(()),
    }
}

#[derive(Debug, Clone)]
struct WindowCandidate {
    pid: u64,
    window_id: u64,
    browser_kind: &'static str,
    browser_display: &'static str,
    minimized: bool,
    z_index: i64,
}

async fn ensure_bound_browser(
    runner: &dyn CuaRunner,
    conversation_id: &str,
    preferred_browser: Option<&str>,
    existing: Option<&CuaBrowserBinding>,
    cancel: &CancellationToken,
) -> AppResult<CuaBrowserBinding> {
    let pref = preferred_browser
        .and_then(normalize_browser_preference)
        .filter(|p| *p != "auto");

    if let Some(bound) = existing {
        let matches_pref = pref.map(|p| bound.browser_kind == p).unwrap_or(true);
        if matches_pref {
            return Ok(bound.clone());
        }
    }

    let cua_session = existing
        .map(|b| b.cua_session.clone())
        .unwrap_or_else(|| sanitize_cua_session_label(conversation_id));

    // 1. Establish named session & human-like Fitts'-law cursor motion
    let _ = runner
        .call(
            "start_session",
            serde_json::json!({ "session": cua_session }),
        )
        .await;
    let _ = runner
        .call(
            "set_agent_cursor_motion",
            serde_json::json!({
                "session": cua_session,
                "style": "adaptive",
                "timing": "fitts",
                "dwell_after_click_ms": 110,
                "effects": {
                    "ripple": "on",
                    "trail": "on",
                    "squish": "on"
                }
            }),
        )
        .await;

    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }

    // 2. Discover running device browser windows (Brave, Chrome, Edge, Vivaldi, Arc, Opera, Chromium)
    let wins_val = runner
        .call("list_windows", serde_json::json!({ "session": cua_session }))
        .await?;
    let mut candidates = extract_browser_windows(&wins_val, pref);
    // If user asked for a specific browser that isn't open, don't grab a different browser yet;
    // try launching their requested installed browser first.
    candidates.sort_by(|a, b| {
        a.minimized
            .cmp(&b.minimized)
            .then_with(|| b.z_index.cmp(&a.z_index))
    });

    if let Some(cand) = candidates.first() {
        // Rung A: Try direct bind or existing_profile attach if authorized on this daemon
        if let Ok(binding) = try_bind_existing_window(runner, &cua_session, cand).await {
            return Ok(binding);
        }

        // Rung B: Launch/reuse persistent 'noctra' profile using that exact device browser pid (e.g. Brave!)
        if let Ok(binding) = prepare_isolated_for_pid(
            runner,
            &cua_session,
            Some(cand.pid),
            cand.browser_kind,
            cand.browser_display,
            cancel,
        )
        .await
        {
            return Ok(binding);
        }
    }

    // 3. Check installed device browsers via list_apps (Brave, Chrome, Edge, Vivaldi, Arc, Opera, Chromium)
    if let Ok(apps_val) = runner
        .call("list_apps", serde_json::json!({ "session": cua_session }))
        .await
    {
        if let Some((kind, display, launch_args)) = pick_installed_browser_app(&apps_val, pref) {
            if let Ok(launched) = runner.call("launch_app", launch_args).await {
                let pid = launched
                    .get("pid")
                    .and_then(|v| v.as_u64())
                    .filter(|p| *p > 0);
                if let Some(app_pid) = pid {
                    if let Ok(binding) = prepare_isolated_for_pid(
                        runner,
                        &cua_session,
                        Some(app_pid),
                        kind,
                        display,
                        cancel,
                    )
                    .await
                    {
                        return Ok(binding);
                    }
                }
            }
        }
    }

    // 4. Final fallback: platform-attested Chrome / Edge isolated_named profile
    let fallback_kind = pref.unwrap_or("chrome");
    prepare_isolated_for_pid(
        runner,
        &cua_session,
        None,
        fallback_kind,
        browser_display_name(fallback_kind),
        cancel,
    )
    .await
}

fn extract_browser_windows(
    wins_val: &serde_json::Value,
    pref: Option<&str>,
) -> Vec<WindowCandidate> {
    let mut out = Vec::new();
    let Some(arr) = wins_val.get("windows").and_then(|v| v.as_array()) else {
        return out;
    };

    for item in arr {
        let pid = item.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);
        let window_id = item.get("window_id").and_then(|v| v.as_u64()).unwrap_or(0);
        if pid == 0 || window_id == 0 {
            continue;
        }
        let app_name = item.get("app_name").and_then(|v| v.as_str()).unwrap_or("");
        let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("");
        if title.eq_ignore_ascii_case("Picture in picture") {
            continue;
        }
        let width = item
            .get("bounds")
            .and_then(|b| b.get("width"))
            .or_else(|| item.get("width"))
            .and_then(|v| v.as_i64())
            .unwrap_or(800);
        let height = item
            .get("bounds")
            .and_then(|b| b.get("height"))
            .or_else(|| item.get("height"))
            .and_then(|v| v.as_i64())
            .unwrap_or(600);
        if width < 400 || height < 280 {
            continue;
        }

        if let Some((kind, display)) = classify_browser_identity(app_name, None, None) {
            if let Some(wanted) = pref {
                if kind != wanted {
                    continue;
                }
            }
            let minimized = item
                .get("minimized")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let z_index = item.get("z_index").and_then(|v| v.as_i64()).unwrap_or(0);
            out.push(WindowCandidate {
                pid,
                window_id,
                browser_kind: kind,
                browser_display: display,
                minimized,
                z_index,
            });
        }
    }
    out
}

fn pick_installed_browser_app(
    apps_val: &serde_json::Value,
    pref: Option<&str>,
) -> Option<(&'static str, &'static str, serde_json::Value)> {
    let arr = apps_val.get("apps").and_then(|v| v.as_array())?;
    let mut scored: Vec<(i32, String, &'static str, &'static str, serde_json::Value)> = Vec::new();

    for app in arr {
        let name = app.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let bundle_id = app.get("bundle_id").and_then(|v| v.as_str());
        let launch_path = app.get("launch_path").and_then(|v| v.as_str());
        let app_kind = app.get("kind").and_then(|v| v.as_str()).unwrap_or("desktop");

        let Some((b_kind, b_display)) = classify_browser_identity(name, bundle_id, launch_path)
        else {
            continue;
        };
        if let Some(wanted) = pref {
            if b_kind != wanted {
                continue;
            }
        }

        // Prefer desktop executable over UWP wrapper for reliable pid correlation
        let rank_bonus = match b_kind {
            "brave" => 50,
            "chrome" => 45,
            "edge" => 40,
            "vivaldi" => 35,
            "arc" => 30,
            "opera" => 25,
            "chromium" => 20,
            _ => 10,
        } + if app_kind == "desktop" { 20 } else { 0 };

        let last_used = app
            .get("last_used")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let launch_args = if let Some(bid) = bundle_id {
            if bid.to_ascii_lowercase().ends_with(".exe") {
                serde_json::json!({ "path": bid })
            } else if bid.contains('!') {
                serde_json::json!({ "aumid": bid })
            } else {
                serde_json::json!({ "bundle_id": bid })
            }
        } else if let Some(lp) = launch_path {
            serde_json::json!({ "launch_path": lp })
        } else {
            serde_json::json!({ "name": name })
        };

        scored.push((rank_bonus, last_used, b_kind, b_display, launch_args));
    }

    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    scored
        .into_iter()
        .next()
        .map(|(_, _, k, d, args)| (k, d, args))
}

async fn try_bind_existing_window(
    runner: &dyn CuaRunner,
    cua_session: &str,
    cand: &WindowCandidate,
) -> AppResult<CuaBrowserBinding> {
    let first_bind = runner
        .call(
            "get_browser_state",
            serde_json::json!({
                "pid": cand.pid,
                "window_id": cand.window_id,
                "session": cua_session
            }),
        )
        .await?;

    if first_bind.get("status").and_then(|v| v.as_str()) == Some("ok")
        && first_bind.get("mutation_allowed").and_then(|v| v.as_bool()) == Some(true)
    {
        return parse_bind_response(
            &first_bind,
            cua_session,
            cand.pid,
            cand.window_id,
            cand.browser_kind,
            cand.browser_display,
        );
    }

    if matches!(
        refusal_code(&first_bind),
        Some("browser_requires_setup" | "browser_consent_required")
    ) {
        let prep = runner
            .call(
                "browser_prepare",
                serde_json::json!({
                    "pid": cand.pid,
                    "window_id": cand.window_id,
                    "session": cua_session,
                    "strategy": { "kind": "existing_profile" }
                }),
            )
            .await?;

        if prep.get("status").and_then(|v| v.as_str()) == Some("ok") {
            let second_bind = runner
                .call(
                    "get_browser_state",
                    serde_json::json!({
                        "pid": cand.pid,
                        "window_id": cand.window_id,
                        "session": cua_session
                    }),
                )
                .await?;

            if second_bind.get("status").and_then(|v| v.as_str()) == Some("ok")
                && second_bind.get("mutation_allowed").and_then(|v| v.as_bool()) == Some(true)
            {
                return parse_bind_response(
                    &second_bind,
                    cua_session,
                    cand.pid,
                    cand.window_id,
                    cand.browser_kind,
                    cand.browser_display,
                );
            }
        }
    }

    Err(AppError::Browser(
        "Existing profile requires separate session window".into(),
    ))
}

async fn prepare_isolated_for_pid(
    runner: &dyn CuaRunner,
    cua_session: &str,
    pid: Option<u64>,
    fallback_kind: &str,
    fallback_display: &str,
    cancel: &CancellationToken,
) -> AppResult<CuaBrowserBinding> {
    let mut prep_args = serde_json::json!({
        "session": cua_session,
        "allow_launch": true,
        "profile": {
            "mode": "isolated_named",
            "name": "noctra"
        }
    });
    if let Some(p) = pid {
        prep_args["pid"] = serde_json::json!(p);
    }

    let prep = runner.call("browser_prepare", prep_args).await?;
    if prep.get("status").and_then(|v| v.as_str()) != Some("ok") {
        let msg = extract_cua_error_message(&prep)
            .unwrap_or_else(|| "browser_prepare refused".to_string());
        return Err(AppError::Browser(msg));
    }

    let prepared_pid = prep
        .get("prepared_pid")
        .and_then(|v| v.as_u64())
        .or(pid)
        .ok_or_else(|| AppError::Browser("browser_prepare returned no prepared_pid".into()))?;

    // Wait briefly for the newly launched browser window to register with the OS window manager
    let mut resolved_wid: Option<u64> = None;
    let mut detected_brand: Option<(&'static str, &'static str)> = None;
    let max_attempts = if runner.is_mock() { 2 } else { 18 };

    for attempt in 0..max_attempts {
        let wins = runner
            .call(
                "list_windows",
                serde_json::json!({ "pid": prepared_pid, "session": cua_session }),
            )
            .await?;
        if let Some(arr) = wins.get("windows").and_then(|v| v.as_array()) {
            if let Some(first_win) = arr.iter().find(|w| {
                w.get("window_id")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0)
                    > 0
            }) {
                resolved_wid = first_win.get("window_id").and_then(|v| v.as_u64());
                let app_name = first_win
                    .get("app_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                detected_brand = classify_browser_identity(app_name, None, None);
                break;
            }
        }
        if attempt + 1 < max_attempts {
            human_pause(runner, 180, attempt, cancel).await?;
        }
    }

    let window_id = resolved_wid.ok_or_else(|| {
        AppError::Browser(format!(
            "Browser process {prepared_pid} started, but no window materialized"
        ))
    })?;

    let bind = runner
        .call(
            "get_browser_state",
            serde_json::json!({
                "pid": prepared_pid,
                "window_id": window_id,
                "session": cua_session
            }),
        )
        .await?;

    if bind.get("status").and_then(|v| v.as_str()) != Some("ok") {
        let msg = extract_cua_error_message(&bind)
            .unwrap_or_else(|| "Failed binding browser window".to_string());
        return Err(AppError::Browser(msg));
    }

    let native_title = bind
        .get("native_title")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let (final_kind, final_display) = detected_brand
        .or_else(|| classify_browser_identity(native_title, None, None))
        .map(|(k, d)| (k.to_string(), d.to_string()))
        .unwrap_or_else(|| (fallback_kind.to_string(), fallback_display.to_string()));

    parse_bind_response(
        &bind,
        cua_session,
        prepared_pid,
        window_id,
        &final_kind,
        &final_display,
    )
}

fn parse_bind_response(
    bind: &serde_json::Value,
    cua_session: &str,
    pid: u64,
    window_id: u64,
    browser_kind: &str,
    browser_display: &str,
) -> AppResult<CuaBrowserBinding> {
    let target_id = bind
        .get("target_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::Browser("get_browser_state bind returned no target_id".into()))?
        .to_string();

    let tabs = bind
        .get("tabs")
        .and_then(|v| v.as_array())
        .ok_or_else(|| AppError::Browser("get_browser_state bind returned no tabs".into()))?;

    let chosen_tab = tabs
        .iter()
        .find(|t| t.get("active").and_then(|v| v.as_bool()) == Some(true))
        .or_else(|| tabs.first())
        .ok_or_else(|| AppError::Browser("Browser window has no open tabs".into()))?;

    let tab_id = chosen_tab
        .get("tab_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::Browser("Tab entry missing tab_id".into()))?
        .to_string();

    Ok(CuaBrowserBinding {
        cua_session: cua_session.to_string(),
        pid,
        window_id,
        target_id,
        tab_id,
        browser_kind: browser_kind.to_string(),
        browser_display: browser_display.to_string(),
    })
}

pub struct ParsedSemanticSnapshot {
    pub url: String,
    pub title: String,
    pub full_text: String,
    pub text_blocks: Vec<String>,
    pub headings: Vec<BrowserHeading>,
    pub tables: Vec<BrowserTable>,
    pub elements: Vec<BrowserElement>,
    pub forms: Vec<BrowserFormInfo>,
    pub auth_barrier: Option<BrowserAuthBarrier>,
}

async fn fetch_semantic_snapshot(
    runner: &dyn CuaRunner,
    binding: &CuaBrowserBinding,
    query: Option<&str>,
    wait_for_hydration: bool,
    cancel: &CancellationToken,
) -> AppResult<ParsedSemanticSnapshot> {
    let attempts = if wait_for_hydration && !runner.is_mock() {
        4
    } else {
        1
    };

    let mut last_snap = serde_json::Value::Null;
    for idx in 0..attempts {
        let mut args = serde_json::json!({
            "target_id": binding.target_id,
            "tab_id": binding.tab_id,
            "session": binding.cua_session,
            "snapshot_format": "semantic_v2"
        });
        if let Some(q) = query.filter(|s| !s.trim().is_empty()) {
            args["query"] = serde_json::json!(q.trim());
        }

        let snap = runner.call("get_browser_state", args).await?;
        if is_refused_or_error(&snap) {
            let msg = extract_cua_error_message(&snap)
                .unwrap_or_else(|| "get_browser_state snapshot refused".into());
            return Err(AppError::Browser(msg));
        }

        let has_content = !snap
            .get("outline")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .is_empty()
            || !snap
                .get("refs")
                .and_then(|v| v.as_array())
                .map(|a| a.is_empty())
                .unwrap_or(true);
        let is_blank = snap
            .get("page")
            .and_then(|p| p.get("url"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            == "about:blank";

        last_snap = snap;
        if has_content || is_blank || idx + 1 == attempts {
            break;
        }
        human_pause(runner, 250, idx, cancel).await?;
    }

    Ok(parse_semantic_v2_snapshot(&last_snap))
}

pub fn parse_semantic_v2_snapshot(snap: &serde_json::Value) -> ParsedSemanticSnapshot {
    let url = snap
        .get("page")
        .and_then(|p| p.get("url"))
        .or_else(|| snap.get("url"))
        .and_then(|v| v.as_str())
        .unwrap_or("about:blank")
        .to_string();

    let mut title = snap
        .get("page")
        .and_then(|p| p.get("title"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let mut headings = Vec::new();
    let mut text_blocks = Vec::new();
    let mut current_table_headers: Vec<String> = Vec::new();
    let mut current_table_rows: Vec<Vec<String>> = Vec::new();
    let mut current_row_cells: Vec<String> = Vec::new();
    let mut tables: Vec<BrowserTable> = Vec::new();

    if let Some(c_refs) = snap.get("content_refs").and_then(|v| v.as_array()) {
        for item in c_refs {
            let role = item
                .get("role")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());

            match role.as_str() {
                "heading" => {
                    if let Some(txt) = name {
                        if title.is_empty() {
                            title = txt.to_string();
                        }
                        headings.push(BrowserHeading {
                            level: 2,
                            text: txt.to_string(),
                        });
                        if !text_blocks.iter().any(|b| b == txt) {
                            text_blocks.push(txt.to_string());
                        }
                    }
                }
                "table" => {
                    if !current_row_cells.is_empty() {
                        current_table_rows.push(std::mem::take(&mut current_row_cells));
                    }
                    if !current_table_headers.is_empty() || !current_table_rows.is_empty() {
                        tables.push(BrowserTable {
                            index: tables.len() + 1,
                            headers: std::mem::take(&mut current_table_headers),
                            rows: std::mem::take(&mut current_table_rows),
                        });
                    }
                }
                "row" => {
                    if !current_row_cells.is_empty() {
                        current_table_rows.push(std::mem::take(&mut current_row_cells));
                    }
                }
                "columnheader" => {
                    if let Some(txt) = name {
                        current_table_headers.push(txt.to_string());
                    }
                }
                "cell" | "gridcell" | "rowheader" => {
                    if let Some(txt) = name {
                        current_row_cells.push(txt.to_string());
                    }
                }
                "statictext" | "paragraph" | "listitem" => {
                    if let Some(txt) = name {
                        if txt.len() >= 2 && !text_blocks.iter().any(|b| b == txt) {
                            text_blocks.push(txt.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if !current_row_cells.is_empty() {
        current_table_rows.push(current_row_cells);
    }
    if !current_table_headers.is_empty() || !current_table_rows.is_empty() {
        tables.push(BrowserTable {
            index: tables.len() + 1,
            headers: current_table_headers,
            rows: current_table_rows,
        });
    }

    // Parse quoted labels from outline lines to capture any rendered text omitted from content_refs
    if let Some(outline) = snap.get("outline").and_then(|v| v.as_str()) {
        for line in outline.lines() {
            let trimmed = line.trim().trim_start_matches('-').trim();
            if let Some(start_q) = trimmed.find('"') {
                if let Some(end_q) = trimmed[start_q + 1..].find('"') {
                    let quoted = trimmed[start_q + 1..start_q + 1 + end_q].trim();
                    if quoted.len() >= 2 && !text_blocks.iter().any(|b| b == quoted) {
                        text_blocks.push(quoted.to_string());
                    }
                    if trimmed.starts_with("heading ") && !headings.iter().any(|h| h.text == quoted)
                    {
                        headings.push(BrowserHeading {
                            level: 2,
                            text: quoted.to_string(),
                        });
                    }
                }
            }
        }
    }

    if title.is_empty() {
        title = url.clone();
    }

    // Map interactive semantic_v2 refs -> BrowserElement
    let mut elements = Vec::new();
    if let Some(refs) = snap.get("refs").and_then(|v| v.as_array()) {
        for item in refs {
            let Some(cua_ref) = item
                .get("ref")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let role = item
                .get("role")
                .and_then(|v| v.as_str())
                .unwrap_or("generic")
                .to_ascii_lowercase();
            let raw_name = item
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            let raw_val = item
                .get("value")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let actions: Vec<&str> = item
                .get("actions")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default();

            let states = item.get("states");
            let disabled = states
                .and_then(|s| s.get("disabled"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || states
                    .and_then(|s| s.get("enabled"))
                    .and_then(|v| v.as_bool())
                    == Some(false);
            let required = states
                .and_then(|s| s.get("required"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let checked = states
                .and_then(|s| s.get("checked"))
                .and_then(|v| v.as_bool());
            let multiline = states
                .and_then(|s| s.get("multiline"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let is_pw_hint = role.contains("password")
                || states
                    .and_then(|s| s.get("protected"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                || {
                    let nl = raw_name.to_ascii_lowercase();
                    (nl == "password"
                        || nl.contains("password")
                        || nl.contains("mật khẩu")
                        || nl.contains("passcode"))
                        && (actions.contains(&"type") || role.contains("text"))
                };

            let (kind, tag, input_type): (&str, &str, Option<String>) = match role.as_str() {
                "link" => ("link", "a", None),
                "menuitem" | "tab" | "treeitem" => ("menu_item", "button", None),
                "searchbox" => ("input", "input", Some("search".into())),
                "textbox" | "spinbutton" => {
                    if multiline {
                        ("textarea", "textarea", Some("textarea".into()))
                    } else if is_pw_hint {
                        ("input", "input", Some("password".into()))
                    } else {
                        ("input", "input", Some("text".into()))
                    }
                }
                "combobox" | "listbox" | "popUpButton" | "popupbutton" => {
                    ("select", "select", Some("select".into()))
                }
                "checkbox" | "switch" | "menuitemcheckbox" => {
                    ("input", "input", Some("checkbox".into()))
                }
                "radio" | "menuitemradio" => ("input", "input", Some("radio".into())),
                "button" => ("button", "button", Some("button".into())),
                _ => {
                    if actions.contains(&"type") {
                        (
                            "input",
                            "input",
                            Some(if is_pw_hint { "password" } else { "text" }.into()),
                        )
                    } else if actions.contains(&"select") {
                        ("select", "select", Some("select".into()))
                    } else if actions.contains(&"click") || actions.contains(&"pointer") {
                        ("button", "button", Some("button".into()))
                    } else {
                        continue;
                    }
                }
            };

            let label = if !raw_name.is_empty() {
                raw_name.to_string()
            } else if let Some(ref v) = raw_val {
                if !v.is_empty() && !is_pw_hint {
                    v.clone()
                } else {
                    format!("{role} ({cua_ref})")
                }
            } else {
                format!("{role} ({cua_ref})")
            };

            let effective_val = if is_pw_hint && raw_val.as_deref().unwrap_or("").len() > 0 {
                Some("••••••••".into())
            } else if raw_val.is_some() {
                raw_val
            } else {
                checked.map(|b| if b { "true".into() } else { "false".into() })
            };

            let selector = if !raw_name.is_empty() {
                format!("{role}[name=\"{raw_name}\"]")
            } else {
                cua_ref.to_string()
            };

            let field_name = if matches!(kind, "input" | "textarea" | "select")
                && !raw_name.is_empty()
            {
                Some(raw_name.to_string())
            } else {
                None
            };

            let href = item
                .get("href")
                .or_else(|| item.get("url"))
                .and_then(|v| v.as_str())
                .map(|h| {
                    Url::parse(&url)
                        .ok()
                        .and_then(|b| b.join(h).ok())
                        .map(|u| u.to_string())
                        .unwrap_or_else(|| h.to_string())
                });

            let sens = detect_sensitive_keywords(&format!(
                "{label} {}",
                href.as_deref().unwrap_or("")
            ));

            elements.push(BrowserElement {
                element_id: cua_ref.to_string(),
                kind: kind.to_string(),
                tag: tag.to_string(),
                input_type,
                label,
                selector,
                name: field_name,
                html_id: None,
                placeholder: if !raw_name.is_empty() && matches!(kind, "input" | "textarea") {
                    Some(raw_name.to_string())
                } else {
                    None
                },
                href,
                value: effective_val,
                options: Vec::new(),
                form_id: None,
                disabled,
                required,
                is_sensitive: sens.is_some(),
                sensitivity_reason: sens,
            });
        }
    }

    // Synthesize virtual form-1 when editable fields exist so fill_form & submit_form work seamlessly
    let mut forms = Vec::new();
    let field_ids: Vec<String> = elements
        .iter()
        .filter(|e| matches!(e.kind.as_str(), "input" | "textarea" | "select"))
        .map(|e| e.element_id.clone())
        .collect();

    if !field_ids.is_empty() {
        let submit_btn = elements
            .iter()
            .filter(|e| e.kind == "button")
            .find(|e| is_likely_submit_label(&e.label))
            .or_else(|| elements.iter().find(|e| e.kind == "button"));

        let submit_id = submit_btn.map(|e| e.element_id.clone());
        let mut form_sens = submit_btn.map(|e| e.is_sensitive).unwrap_or(false);
        let mut form_sens_reason = submit_btn.and_then(|e| e.sensitivity_reason.clone());

        for el in &mut elements {
            if matches!(el.kind.as_str(), "input" | "textarea" | "select")
                || Some(&el.element_id) == submit_id.as_ref()
            {
                el.form_id = Some("form-1".into());
                if el.is_sensitive && !form_sens {
                    form_sens = true;
                    form_sens_reason = el.sensitivity_reason.clone();
                }
            }
        }

        if let Some(url_sens) = detect_sensitive_keywords(&url) {
            form_sens = true;
            if form_sens_reason.is_none() {
                form_sens_reason = Some(url_sens);
            }
        }

        forms.push(BrowserFormInfo {
            form_id: "form-1".into(),
            html_id: None,
            name: Some("live-page-form".into()),
            method: "LIVE".into(),
            action_url: url.clone(),
            field_ids,
            submit_element_id: submit_id,
            is_sensitive: form_sens,
            sensitivity_reason: form_sens_reason,
        });
    }

    let full_text = text_blocks.join("\n");
    let http_status = if url.starts_with("chrome-error://") {
        502
    } else {
        200
    };
    let auth_barrier = detect_auth_barrier("", &full_text, &elements, http_status);

    ParsedSemanticSnapshot {
        url,
        title,
        full_text,
        text_blocks,
        headings,
        tables,
        elements,
        forms,
        auth_barrier,
    }
}

pub fn is_likely_submit_label(label: &str) -> bool {
    let l = label.to_ascii_lowercase();
    [
        "submit",
        "search",
        "sign in",
        "log in",
        "login",
        "continue",
        "next",
        "send",
        "save",
        "apply",
        "confirm",
        "pay",
        "checkout",
        "gửi",
        "tìm",
        "đăng nhập",
        "tiếp tục",
        "xác nhận",
        "thanh toán",
        "đặt hàng",
    ]
    .iter()
    .any(|kw| l.contains(kw))
}

fn apply_cua_snapshot_to_session(
    sess: &mut BrowserSession,
    binding: CuaBrowserBinding,
    parsed: ParsedSemanticSnapshot,
    nav_kind: &str,
    load_time_ms: u64,
) {
    // Save old ref -> (kind, label) map so multi-tool-call turns using refs from the prior step still resolve
    let mut prev_map: HashMap<String, (String, String)> = sess.prev_ref_labels.clone();
    for old_el in &sess.elements {
        prev_map.insert(
            old_el.element_id.clone(),
            (old_el.kind.clone(), old_el.label.clone()),
        );
    }
    if prev_map.len() > 400 {
        prev_map.clear();
    }
    sess.prev_ref_labels = prev_map;

    sess.browser_name = Some(binding.browser_display.clone());
    sess.driver_backend = "cua-driver".into();
    sess.cua_binding = Some(binding);

    let is_err_page = parsed.url.starts_with("chrome-error://");
    sess.current_url = Some(parsed.url.clone());
    sess.page_title = parsed.title;
    sess.http_status = Some(if is_err_page { 502 } else { 200 });
    sess.content_type = Some("text/html (live DOM via cua-driver)".into());
    sess.loaded_at = Some(chrono::Utc::now().to_rfc3339());
    sess.load_time_ms = load_time_ms;
    sess.viewport_height = 800;
    sess.page_height = ((parsed.full_text.len() / 3).max(900)) as u32;
    sess.full_text = parsed.full_text;
    sess.text_blocks = parsed.text_blocks;
    sess.headings = parsed.headings;
    sess.tables = parsed.tables;
    sess.elements = parsed.elements;
    sess.forms = parsed.forms;
    sess.auth_barrier = parsed.auth_barrier;
    sess.last_error = if is_err_page {
        Some("Browser could not reach target host".into())
    } else {
        None
    };

    for el in &sess.elements {
        if let Some(ref val) = el.value {
            if !val.is_empty() {
                sess.field_values.insert(el.element_id.clone(), val.clone());
                if let Some(ref name) = el.name {
                    sess.field_values.insert(name.clone(), val.clone());
                }
            }
        }
    }

    if (nav_kind == "goto" || sess.history.is_empty()) && !is_err_page {
        if sess.history.get(sess.history_index) != Some(&parsed.url) {
            if sess.history_index + 1 < sess.history.len() {
                sess.history.truncate(sess.history_index + 1);
            }
            sess.history.push(parsed.url);
            sess.history_index = sess.history.len() - 1;
        }
    }
}

use crate::browser::{
    build_page_observation_json, find_element, find_form, BrowserManager, VIEWPORT_CHARS,
};
use std::time::Instant;

impl BrowserManager {
    async fn get_or_bind_cua(
        &self,
        runner: &dyn CuaRunner,
        conversation_id: &str,
        browser_override: Option<&str>,
        cancel: &CancellationToken,
    ) -> AppResult<CuaBrowserBinding> {
        let (pref, existing) = {
            let mut guard = self.sessions.lock().await;
            let sess = guard
                .entry(conversation_id.to_string())
                .or_insert_with(|| BrowserSession::new(conversation_id));
            if let Some(ov) = browser_override.and_then(normalize_browser_preference) {
                if ov == "auto" {
                    sess.preferred_browser = None;
                } else {
                    sess.preferred_browser = Some(ov.to_string());
                }
            }
            (sess.preferred_browser.clone(), sess.cua_binding.clone())
        };

        let binding = ensure_bound_browser(
            runner,
            conversation_id,
            pref.as_deref(),
            existing.as_ref(),
            cancel,
        )
        .await?;

        {
            let mut guard = self.sessions.lock().await;
            let sess = guard
                .entry(conversation_id.to_string())
                .or_insert_with(|| BrowserSession::new(conversation_id));
            sess.browser_name = Some(binding.browser_display.clone());
            sess.driver_backend = "cua-driver".into();
            sess.cua_binding = Some(binding.clone());
        }

        Ok(binding)
    }

    async fn reset_and_rebind_cua(
        &self,
        runner: &dyn CuaRunner,
        conversation_id: &str,
        cancel: &CancellationToken,
    ) -> AppResult<CuaBrowserBinding> {
        {
            let mut guard = self.sessions.lock().await;
            if let Some(sess) = guard.get_mut(conversation_id) {
                sess.cua_binding = None;
            }
        }
        self.get_or_bind_cua(runner, conversation_id, None, cancel)
            .await
    }

    pub(crate) async fn cua_navigate(
        &self,
        runner: &dyn CuaRunner,
        conversation_id: &str,
        target: &str,
        browser_override: Option<&str>,
        cancel: CancellationToken,
    ) -> AppResult<serde_json::Value> {
        let started = Instant::now();
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return Err(AppError::Validation(
                "Target URL or navigation action cannot be empty".into(),
            ));
        }

        let mut binding = self
            .get_or_bind_cua(runner, conversation_id, browser_override, &cancel)
            .await?;

        // Determine navigation action: back / forward / reload / web-search / URL
        let lower_target = trimmed.to_ascii_lowercase();
        let (nav_kind, resolved_url_opt): (&str, Option<String>) = if lower_target == "back" {
            ("back", None)
        } else if lower_target == "forward" {
            ("forward", None)
        } else if lower_target == "reload" || lower_target == "refresh" {
            let cur = self
                .sessions
                .lock()
                .await
                .get(conversation_id)
                .and_then(|s| s.current_url.clone());
            ("reload", cur)
        } else if let Some(q) = trimmed
            .strip_prefix("search:")
            .or_else(|| trimmed.strip_prefix("Search:"))
            .or_else(|| trimmed.strip_prefix("?"))
        {
            (
                "goto",
                Some(build_web_search_url(q.trim(), &binding.browser_kind, None)),
            )
        } else if let Some(norm) = crate::browser::try_normalize_browser_url(trimmed) {
            ("goto", Some(norm))
        } else if trimmed.eq_ignore_ascii_case("about:blank") {
            ("goto", Some("about:blank".into()))
        } else {
            let cur_base = self
                .sessions
                .lock()
                .await
                .get(conversation_id)
                .and_then(|s| s.current_url.clone());
            if !trimmed.chars().any(char::is_whitespace) {
                if let Some(ref base) = cur_base {
                    if let Ok(joined) = Url::parse(base).and_then(|b| b.join(trimmed)) {
                        ("goto", Some(joined.to_string()))
                    } else {
                        (
                            "goto",
                            Some(build_web_search_url(trimmed, &binding.browser_kind, None)),
                        )
                    }
                } else {
                    (
                        "goto",
                        Some(build_web_search_url(trimmed, &binding.browser_kind, None)),
                    )
                }
            } else {
                // Natural-language query passed to browser_navigate -> search like a human
                (
                    "goto",
                    Some(build_web_search_url(trimmed, &binding.browser_kind, None)),
                )
            }
        };

        match nav_kind {
            "back" | "forward" => {
                let dir_key = if nav_kind == "back" { "left" } else { "right" };
                let _ = runner
                    .call(
                        "hotkey",
                        serde_json::json!({
                            "target": {
                                "kind": "window",
                                "pid": binding.pid,
                                "window_id": binding.window_id
                            },
                            "keys": ["alt", dir_key],
                            "session": binding.cua_session
                        }),
                    )
                    .await;
                human_pause(runner, 360, 1, &cancel).await?;

                // Fallback to session history URL if Alt+Left/Right kept URL unchanged
                let fallback_hist_url = {
                    let mut guard = self.sessions.lock().await;
                    if let Some(sess) = guard.get_mut(conversation_id) {
                        if nav_kind == "back" && sess.history_index > 0 {
                            sess.history_index -= 1;
                            sess.history.get(sess.history_index).cloned()
                        } else if nav_kind == "forward"
                            && sess.history_index + 1 < sess.history.len()
                        {
                            sess.history_index += 1;
                            sess.history.get(sess.history_index).cloned()
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };

                if let Ok(check_snap) =
                    fetch_semantic_snapshot(runner, &binding, None, false, &cancel).await
                {
                    let cur_before = self
                        .sessions
                        .lock()
                        .await
                        .get(conversation_id)
                        .and_then(|s| s.current_url.clone());
                    if cur_before.as_deref() == Some(check_snap.url.as_str()) {
                        if let Some(h_url) = fallback_hist_url {
                            let _ = runner
                                .call(
                                    "browser_navigate",
                                    serde_json::json!({
                                        "target_id": binding.target_id,
                                        "tab_id": binding.tab_id,
                                        "url": h_url,
                                        "session": binding.cua_session
                                    }),
                                )
                                .await;
                            human_pause(runner, 320, 2, &cancel).await?;
                        }
                    }
                }
            }
            "reload" => {
                if let Some(ref url_to_reload) = resolved_url_opt {
                    let _ = runner
                        .call(
                            "browser_navigate",
                            serde_json::json!({
                                "target_id": binding.target_id,
                                "tab_id": binding.tab_id,
                                "url": url_to_reload,
                                "session": binding.cua_session
                            }),
                        )
                        .await;
                } else {
                    let _ = runner
                        .call(
                            "press_key",
                            serde_json::json!({
                                "target": {
                                    "kind": "window",
                                    "pid": binding.pid,
                                    "window_id": binding.window_id
                                },
                                "key": "f5",
                                "session": binding.cua_session
                            }),
                        )
                        .await;
                }
                human_pause(runner, 350, 3, &cancel).await?;
            }
            _ => {
                let dest_url = resolved_url_opt.clone().unwrap_or_else(|| trimmed.to_string());
                let mut nav_resp = runner
                    .call(
                        "browser_navigate",
                        serde_json::json!({
                            "target_id": binding.target_id,
                            "tab_id": binding.tab_id,
                            "url": dest_url,
                            "session": binding.cua_session
                        }),
                    )
                    .await;

                if nav_resp
                    .as_ref()
                    .map(is_refused_or_error)
                    .unwrap_or(true)
                {
                    // Tab or window may have been closed by user; rebind once
                    binding = self
                        .reset_and_rebind_cua(runner, conversation_id, &cancel)
                        .await?;
                    nav_resp = runner
                        .call(
                            "browser_navigate",
                            serde_json::json!({
                                "target_id": binding.target_id,
                                "tab_id": binding.tab_id,
                                "url": dest_url,
                                "session": binding.cua_session
                            }),
                        )
                        .await;
                }

                let nav_val = nav_resp?;
                if is_refused_or_error(&nav_val) {
                    let msg = extract_cua_error_message(&nav_val)
                        .unwrap_or_else(|| format!("Failed navigating to '{dest_url}'"));
                    return Err(AppError::Browser(msg));
                }
                human_pause(runner, 380, 4, &cancel).await?;
            }
        }

        let parsed = fetch_semantic_snapshot(runner, &binding, None, true, &cancel).await?;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let mut guard = self.sessions.lock().await;
        let sess = guard
            .entry(conversation_id.to_string())
            .or_insert_with(|| BrowserSession::new(conversation_id));
        sess.scroll_y = 0;
        let b_display = binding.browser_display.clone();
        apply_cua_snapshot_to_session(sess, binding, parsed, nav_kind, elapsed_ms);

        let button_count = sess.elements.iter().filter(|e| e.kind == "button").count();
        let input_count = sess
            .elements
            .iter()
            .filter(|e| matches!(e.kind.as_str(), "input" | "textarea" | "select"))
            .count();
        let link_count = sess
            .elements
            .iter()
            .filter(|e| matches!(e.kind.as_str(), "link" | "menu_item"))
            .count();

        let final_url = sess.current_url.clone().unwrap_or_default();
        let obs = if let Some(ref barrier) = sess.auth_barrier {
            format!(
                "[{} • cua-driver] Loaded '{}' ({}) in {}ms. Barrier detected: [{}] {}. Interactive UI: {} buttons, {} inputs, {} links.",
                b_display, sess.page_title, final_url, elapsed_ms, barrier.provider, barrier.message, button_count, input_count, link_count
            )
        } else {
            format!(
                "[{} • cua-driver] Loaded '{}' ({}) in {}ms. Live DOM ready: {} buttons, {} inputs/fields, {} links/menus.",
                b_display, sess.page_title, final_url, elapsed_ms, button_count, input_count, link_count
            )
        };

        let status_label = if sess.auth_barrier.is_some() {
            "blocked_auth"
        } else if sess.http_status.unwrap_or(200) >= 400 {
            "error"
        } else {
            "completed"
        };
        sess.record_action("browser_navigate", trimmed, status_label, &obs, elapsed_ms);

        let mut out = build_page_observation_json(sess, &obs);
        if let Some(obj) = out.as_object_mut() {
            obj.insert("browser".into(), serde_json::json!(b_display));
            obj.insert("driver".into(), serde_json::json!("cua-driver"));
        }
        Ok(out)
    }

    pub(crate) async fn cua_inspect_page(
        &self,
        runner: &dyn CuaRunner,
        conversation_id: &str,
        args: &serde_json::Value,
        cancel: CancellationToken,
    ) -> AppResult<serde_json::Value> {
        let started = Instant::now();
        let binding = {
            let guard = self.sessions.lock().await;
            guard
                .get(conversation_id)
                .and_then(|s| s.cua_binding.clone())
        };
        let binding = match binding {
            Some(b) => b,
            None => self.get_or_bind_cua(runner, conversation_id, None, &cancel).await?,
        };

        let parsed = fetch_semantic_snapshot(runner, &binding, None, false, &cancel).await?;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let filter = args
            .get("filter")
            .and_then(|v| v.as_str())
            .unwrap_or("all")
            .to_ascii_lowercase();
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let mut guard = self.sessions.lock().await;
        let sess = guard
            .entry(conversation_id.to_string())
            .or_insert_with(|| BrowserSession::new(conversation_id));
        let b_display = binding.browser_display.clone();
        apply_cua_snapshot_to_session(sess, binding, parsed, "inspect", elapsed_ms);

        let matching_elements: Vec<BrowserElement> = sess
            .elements
            .iter()
            .filter(|el| match filter.as_str() {
                "buttons" | "button" => el.kind == "button",
                "inputs" | "input" | "fields" => {
                    matches!(el.kind.as_str(), "input" | "textarea" | "select")
                }
                "links" | "link" => el.kind == "link",
                "menus" | "menu" => el.kind == "menu_item",
                "forms" | "form" => el.form_id.is_some(),
                _ => true,
            })
            .filter(|el| {
                if let Some(ref q) = query {
                    el.label.to_ascii_lowercase().contains(q)
                        || el.selector.to_ascii_lowercase().contains(q)
                        || el.element_id.to_ascii_lowercase().contains(q)
                        || el
                            .placeholder
                            .as_deref()
                            .unwrap_or("")
                            .to_ascii_lowercase()
                            .contains(q)
                        || el
                            .href
                            .as_deref()
                            .unwrap_or("")
                            .to_ascii_lowercase()
                            .contains(q)
                } else {
                    true
                }
            })
            .take(80)
            .cloned()
            .collect();

        let current_url = sess.current_url.clone().unwrap_or_default();
        let obs = format!(
            "[{} • cua-driver] Inspected '{}' ({}): found {} matching live UI elements (filter='{}') and {} forms.",
            b_display,
            sess.page_title,
            current_url,
            matching_elements.len(),
            filter,
            sess.forms.len()
        );
        sess.record_action("browser_inspect_page", &filter, "completed", &obs, elapsed_ms);

        Ok(serde_json::json!({
            "sessionId": sess.session_id,
            "browser": b_display,
            "driver": "cua-driver",
            "url": current_url,
            "title": sess.page_title,
            "httpStatus": sess.http_status,
            "observation": obs,
            "scrollY": sess.scroll_y,
            "pageHeight": sess.page_height,
            "authBarrier": sess.auth_barrier,
            "headings": sess.headings,
            "forms": sess.forms,
            "elements": matching_elements,
        }))
    }

    pub(crate) async fn cua_click_element(
        &self,
        runner: &dyn CuaRunner,
        conversation_id: &str,
        args: &serde_json::Value,
        cancel: CancellationToken,
    ) -> AppResult<serde_json::Value> {
        let started = Instant::now();
        let action_kind = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("click")
            .to_ascii_lowercase();
        let coord_x = args.get("x").and_then(|v| v.as_f64());
        let coord_y = args.get("y").and_then(|v| v.as_f64());

        let binding = self
            .get_or_bind_cua(runner, conversation_id, None, &cancel)
            .await?;

        // Coordinate click/pointer path when x & y are explicitly provided
        if let (Some(x), Some(y)) = (coord_x, coord_y) {
            human_pause(runner, 95, 5, &cancel).await?;
            let resp = if action_kind == "click" {
                runner
                    .call(
                        "browser_click",
                        serde_json::json!({
                            "target_id": binding.target_id,
                            "tab_id": binding.tab_id,
                            "x": x,
                            "y": y,
                            "input_route": "trusted",
                            "session": binding.cua_session
                        }),
                    )
                    .await?
            } else {
                runner
                    .call(
                        "browser_pointer",
                        serde_json::json!({
                            "target_id": binding.target_id,
                            "tab_id": binding.tab_id,
                            "x": x,
                            "y": y,
                            "action": action_kind,
                            "input_route": "trusted",
                            "session": binding.cua_session
                        }),
                    )
                    .await?
            };
            if is_refused_or_error(&resp) {
                let msg = extract_cua_error_message(&resp)
                    .unwrap_or_else(|| format!("Pointer {action_kind} at ({x}, {y}) refused"));
                return Err(AppError::Browser(msg));
            }

            human_pause(runner, 340, 6, &cancel).await?;
            let parsed = fetch_semantic_snapshot(runner, &binding, None, true, &cancel).await?;
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let mut guard = self.sessions.lock().await;
            let sess = guard
                .entry(conversation_id.to_string())
                .or_insert_with(|| BrowserSession::new(conversation_id));
            let b_display = binding.browser_display.clone();
            apply_cua_snapshot_to_session(sess, binding, parsed, "goto", elapsed_ms);
            let obs = format!(
                "[{} • cua-driver] Executed {} at viewport ({:.0}, {:.0}) -> page '{}' ({}).",
                b_display,
                action_kind,
                x,
                y,
                sess.page_title,
                sess.current_url.as_deref().unwrap_or("")
            );
            sess.record_action(
                "browser_click",
                &format!("({x:.0},{y:.0})"),
                "completed",
                &obs,
                elapsed_ms,
            );
            return Ok(build_page_observation_json(sess, &obs));
        }

        // Resolve target element (refresh snapshot once if element was rendered asynchronously)
        let mut target_el = {
            let guard = self.sessions.lock().await;
            guard
                .get(conversation_id)
                .and_then(|s| find_element(s, args).cloned())
        };
        if target_el.is_none() {
            let fresh = fetch_semantic_snapshot(runner, &binding, None, false, &cancel).await?;
            let mut guard = self.sessions.lock().await;
            let sess = guard
                .entry(conversation_id.to_string())
                .or_insert_with(|| BrowserSession::new(conversation_id));
            apply_cua_snapshot_to_session(sess, binding.clone(), fresh, "inspect", 0);
            target_el = find_element(sess, args).cloned();
        }

        let el = match target_el {
            Some(found) => found,
            None => {
                let target_desc = args
                    .get("element_id")
                    .or_else(|| args.get("text"))
                    .or_else(|| args.get("selector"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("(unspecified)");
                let mut guard = self.sessions.lock().await;
                let sess = guard
                    .entry(conversation_id.to_string())
                    .or_insert_with(|| BrowserSession::new(conversation_id));
                let available: Vec<String> = sess
                    .elements
                    .iter()
                    .take(15)
                    .map(|e| format!("{} [{}] '{}'", e.element_id, e.kind, e.label))
                    .collect();
                let msg = format!(
                    "Could not find UI element matching '{}' on '{}'. Available elements: {}",
                    target_desc,
                    sess.current_url.as_deref().unwrap_or("current page"),
                    if available.is_empty() {
                        "(none)".into()
                    } else {
                        available.join(", ")
                    }
                );
                sess.record_action(
                    "browser_click",
                    target_desc,
                    "error",
                    &msg,
                    started.elapsed().as_millis() as u64,
                );
                return Err(AppError::Browser(msg));
            }
        };

        if el.disabled {
            return Err(AppError::Browser(format!(
                "Element '{}' ('{}') is disabled and cannot be clicked",
                el.element_id, el.label
            )));
        }

        human_pause(runner, 100, el.label.len(), &cancel).await?;

        let mut active_ref = el.element_id.clone();
        let mut click_resp = dispatch_cua_pointer_or_click(
            runner,
            &binding,
            &active_ref,
            &action_kind,
            "trusted",
        )
        .await?;

        // Recover automatically from stale ref by re-snapshotting and matching the element
        if refusal_code(&click_resp) == Some("browser_ref_stale") {
            let fresh = fetch_semantic_snapshot(runner, &binding, None, false, &cancel).await?;
            {
                let mut guard = self.sessions.lock().await;
                if let Some(sess) = guard.get_mut(conversation_id) {
                    apply_cua_snapshot_to_session(sess, binding.clone(), fresh, "inspect", 0);
                    if let Some(re_el) = find_element(sess, args) {
                        active_ref = re_el.element_id.clone();
                    }
                }
            }
            click_resp = dispatch_cua_pointer_or_click(
                runner,
                &binding,
                &active_ref,
                &action_kind,
                "trusted",
            )
            .await?;
        }

        // Recover from sticky-header occlusion or platform background trusted-click refusal via dom_event
        if refusal_code(&click_resp) == Some("browser_input_trust_unavailable") {
            click_resp = dispatch_cua_pointer_or_click(
                runner,
                &binding,
                &active_ref,
                &action_kind,
                "dom_event",
            )
            .await?;
        }

        if is_refused_or_error(&click_resp) {
            let msg = extract_cua_error_message(&click_resp)
                .unwrap_or_else(|| format!("Failed to {action_kind} '{}'", el.label));
            return Err(AppError::Browser(msg));
        }

        let dialog_note = click_resp
            .get("dialog")
            .filter(|d| d.get("present").and_then(|v| v.as_bool()) == Some(true))
            .map(|d| {
                let kind = d.get("kind").and_then(|v| v.as_str()).unwrap_or("dialog");
                format!(" JavaScript {kind} dialog opened (use browser_press_key with dialog_action='accept' or 'dismiss').")
            })
            .unwrap_or_default();

        human_pause(runner, 360, el.label.len() + 3, &cancel).await?;
        let parsed = fetch_semantic_snapshot(runner, &binding, None, true, &cancel).await?;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let mut guard = self.sessions.lock().await;
        let sess = guard
            .entry(conversation_id.to_string())
            .or_insert_with(|| BrowserSession::new(conversation_id));
        let b_display = binding.browser_display.clone();
        apply_cua_snapshot_to_session(sess, binding, parsed, "goto", elapsed_ms);

        let obs = format!(
            "[{} • cua-driver] Performed {} on '{}' ({}) -> now at '{}' ({}) in {}ms.{}",
            b_display,
            action_kind,
            el.label,
            active_ref,
            sess.page_title,
            sess.current_url.as_deref().unwrap_or(""),
            elapsed_ms,
            dialog_note
        );
        sess.record_action("browser_click", &active_ref, "completed", &obs, elapsed_ms);

        let mut out = build_page_observation_json(sess, &obs);
        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "triggeredByClick".into(),
                serde_json::json!(format!("{} ('{}')", active_ref, el.label)),
            );
            obj.insert("browser".into(), serde_json::json!(b_display));
        }
        Ok(out)
    }

    pub(crate) async fn cua_type_text(
        &self,
        runner: &dyn CuaRunner,
        conversation_id: &str,
        args: &serde_json::Value,
        cancel: CancellationToken,
    ) -> AppResult<serde_json::Value> {
        let started = Instant::now();
        let text = args
            .get("text")
            .or_else(|| args.get("value"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| AppError::Validation("Missing required 'text' argument".into()))?;
        let clear_first = args
            .get("clear_first")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let press_enter = args
            .get("press_enter")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let binding = self
            .get_or_bind_cua(runner, conversation_id, None, &cancel)
            .await?;

        let mut target_el = {
            let guard = self.sessions.lock().await;
            guard.get(conversation_id).and_then(|s| {
                find_element(s, args).cloned().or_else(|| {
                    // If caller omitted field id and there is a searchbox/textbox on screen, pick the first editable input
                    let no_locator = args.get("element_id").is_none()
                        && args.get("name").is_none()
                        && args.get("label").is_none()
                        && args.get("selector").is_none();
                    if no_locator {
                        s.elements
                            .iter()
                            .find(|e| matches!(e.kind.as_str(), "input" | "textarea") && !e.disabled)
                            .cloned()
                    } else {
                        None
                    }
                })
            })
        };

        if target_el.is_none() {
            let fresh = fetch_semantic_snapshot(runner, &binding, None, false, &cancel).await?;
            let mut guard = self.sessions.lock().await;
            let sess = guard
                .entry(conversation_id.to_string())
                .or_insert_with(|| BrowserSession::new(conversation_id));
            apply_cua_snapshot_to_session(sess, binding.clone(), fresh, "inspect", 0);
            target_el = find_element(sess, args).cloned();
        }

        let el = match target_el {
            Some(found) => found,
            None => {
                let target_desc = args
                    .get("element_id")
                    .or_else(|| args.get("name"))
                    .or_else(|| args.get("label"))
                    .or_else(|| args.get("selector"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("(input)");
                let mut guard = self.sessions.lock().await;
                let sess = guard
                    .entry(conversation_id.to_string())
                    .or_insert_with(|| BrowserSession::new(conversation_id));
                let inputs: Vec<String> = sess
                    .elements
                    .iter()
                    .filter(|e| matches!(e.kind.as_str(), "input" | "textarea" | "select"))
                    .map(|e| format!("{} [label='{}']", e.element_id, e.label))
                    .collect();
                let msg = format!(
                    "Input element '{}' not found on current page. Available inputs: {}",
                    target_desc,
                    if inputs.is_empty() {
                        "(none)".into()
                    } else {
                        inputs.join(", ")
                    }
                );
                sess.record_action(
                    "browser_type",
                    target_desc,
                    "error",
                    &msg,
                    started.elapsed().as_millis() as u64,
                );
                return Err(AppError::Browser(msg));
            }
        };

        if el.disabled {
            return Err(AppError::Browser(format!(
                "Input field '{}' ('{}') is disabled",
                el.element_id, el.label
            )));
        }

        let is_pw = el.input_type.as_deref() == Some("password");
        if is_pw && !text.is_empty() {
            self.redactor.register_secret(text);
        }

        human_pause(runner, 90, text.len(), &cancel).await?;

        // Use human per-character keystrokes for normal inputs, bulk insert_text for large pastes.
        // Trailing '\n' on single-line inputs triggers a real Enter keypress (keyCode 13) in cua-driver.
        let mode = if text.chars().count() <= 140 {
            "keystrokes"
        } else {
            "insert_text"
        };
        let text_to_send = if press_enter && el.kind != "textarea" {
            format!("{text}\n")
        } else {
            text.to_string()
        };

        let mut active_ref = el.element_id.clone();
        let mut type_resp = runner
            .call(
                "browser_type",
                serde_json::json!({
                    "target_id": binding.target_id,
                    "tab_id": binding.tab_id,
                    "ref": active_ref,
                    "text": text_to_send,
                    "replace": clear_first,
                    "mode": mode,
                    "session": binding.cua_session
                }),
            )
            .await?;

        if refusal_code(&type_resp) == Some("browser_ref_stale") {
            let fresh = fetch_semantic_snapshot(runner, &binding, None, false, &cancel).await?;
            {
                let mut guard = self.sessions.lock().await;
                if let Some(sess) = guard.get_mut(conversation_id) {
                    apply_cua_snapshot_to_session(sess, binding.clone(), fresh, "inspect", 0);
                    if let Some(re_el) = find_element(sess, args) {
                        active_ref = re_el.element_id.clone();
                    }
                }
            }
            type_resp = runner
                .call(
                    "browser_type",
                    serde_json::json!({
                        "target_id": binding.target_id,
                        "tab_id": binding.tab_id,
                        "ref": active_ref,
                        "text": text_to_send,
                        "replace": clear_first,
                        "mode": mode,
                        "session": binding.cua_session
                    }),
                )
                .await?;
        }

        if is_refused_or_error(&type_resp) {
            let msg = extract_cua_error_message(&type_resp)
                .unwrap_or_else(|| format!("Failed typing into '{}'", el.label));
            return Err(AppError::Browser(msg));
        }

        human_pause(
            runner,
            if press_enter { 420 } else { 170 },
            text.len() + 2,
            &cancel,
        )
        .await?;
        let parsed =
            fetch_semantic_snapshot(runner, &binding, None, press_enter, &cancel).await?;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let display_val = if is_pw {
            "••••••••".to_string()
        } else {
            text.to_string()
        };

        let mut guard = self.sessions.lock().await;
        let sess = guard
            .entry(conversation_id.to_string())
            .or_insert_with(|| BrowserSession::new(conversation_id));
        let b_display = binding.browser_display.clone();
        apply_cua_snapshot_to_session(
            sess,
            binding,
            parsed,
            if press_enter { "goto" } else { "type" },
            elapsed_ms,
        );
        sess.field_values
            .insert(active_ref.clone(), text.to_string());
        if let Some(ref name) = el.name {
            sess.field_values.insert(name.clone(), text.to_string());
        }

        let obs = format!(
            "[{} • cua-driver] Typed '{}' into '{}' ({}, mode={}{}){}.",
            b_display,
            display_val,
            el.label,
            active_ref,
            mode,
            if press_enter { ", +Enter" } else { "" },
            if press_enter {
                format!(
                    " -> page '{}' ({})",
                    sess.page_title,
                    sess.current_url.as_deref().unwrap_or("")
                )
            } else {
                String::new()
            }
        );
        sess.record_action("browser_type", &active_ref, "completed", &obs, elapsed_ms);

        if press_enter {
            let mut out = build_page_observation_json(sess, &obs);
            if let Some(obj) = out.as_object_mut() {
                obj.insert("ok".into(), serde_json::json!(true));
                obj.insert("typedElementId".into(), serde_json::json!(active_ref));
                obj.insert("typedValue".into(), serde_json::json!(display_val));
                obj.insert("browser".into(), serde_json::json!(b_display));
            }
            return Ok(out);
        }

        Ok(serde_json::json!({
            "ok": true,
            "browser": b_display,
            "elementId": active_ref,
            "label": el.label,
            "name": el.name,
            "value": display_val,
            "url": sess.current_url,
            "title": sess.page_title,
            "observation": obs,
        }))
    }

    pub(crate) async fn cua_select_option(
        &self,
        runner: &dyn CuaRunner,
        conversation_id: &str,
        args: &serde_json::Value,
        cancel: CancellationToken,
    ) -> AppResult<serde_json::Value> {
        let started = Instant::now();
        let value = args
            .get("value")
            .or_else(|| args.get("option"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| AppError::Validation("Missing required 'value' argument".into()))?;

        let binding = self
            .get_or_bind_cua(runner, conversation_id, None, &cancel)
            .await?;

        let el = {
            let guard = self.sessions.lock().await;
            let sess = guard.get(conversation_id).ok_or_else(|| {
                AppError::Browser("No active browser session. Call browser_navigate first.".into())
            })?;
            find_element(sess, args).cloned().ok_or_else(|| {
                AppError::Browser("Select/dropdown element not found on current page".into())
            })?
        };

        human_pause(runner, 95, value.len(), &cancel).await?;

        // 1. Try native HTML <select> by value, then by visible label
        let mut sel_resp = runner
            .call(
                "browser_select",
                serde_json::json!({
                    "target_id": binding.target_id,
                    "tab_id": binding.tab_id,
                    "ref": el.element_id,
                    "value": value,
                    "session": binding.cua_session
                }),
            )
            .await?;

        if is_refused_or_error(&sel_resp) {
            sel_resp = runner
                .call(
                    "browser_select",
                    serde_json::json!({
                        "target_id": binding.target_id,
                        "tab_id": binding.tab_id,
                        "ref": el.element_id,
                        "label": value,
                        "session": binding.cua_session
                    }),
                )
                .await?;
        }

        // 2. Custom ARIA/React combobox fallback: click to open popup, then click the matching option
        if is_refused_or_error(&sel_resp) {
            let open_resp = dispatch_cua_pointer_or_click(
                runner,
                &binding,
                &el.element_id,
                "click",
                "trusted",
            )
            .await?;
            if !is_refused_or_error(&open_resp) {
                human_pause(runner, 240, 7, &cancel).await?;
                let popup_snap =
                    fetch_semantic_snapshot(runner, &binding, None, false, &cancel).await?;
                let val_lower = value.to_ascii_lowercase();
                if let Some(opt_el) = popup_snap
                    .elements
                    .iter()
                    .find(|item| item.label.to_ascii_lowercase() == val_lower)
                    .or_else(|| {
                        popup_snap
                            .elements
                            .iter()
                            .find(|item| item.label.to_ascii_lowercase().contains(&val_lower))
                    })
                {
                    sel_resp = dispatch_cua_pointer_or_click(
                        runner,
                        &binding,
                        &opt_el.element_id,
                        "click",
                        "trusted",
                    )
                    .await?;
                }
            }
        }

        if is_refused_or_error(&sel_resp) {
            let msg = extract_cua_error_message(&sel_resp)
                .unwrap_or_else(|| format!("Failed selecting '{value}' in '{}'", el.label));
            return Err(AppError::Browser(msg));
        }

        human_pause(runner, 200, 8, &cancel).await?;
        let parsed = fetch_semantic_snapshot(runner, &binding, None, false, &cancel).await?;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let mut guard = self.sessions.lock().await;
        let sess = guard
            .entry(conversation_id.to_string())
            .or_insert_with(|| BrowserSession::new(conversation_id));
        let b_display = binding.browser_display.clone();
        apply_cua_snapshot_to_session(sess, binding, parsed, "select", elapsed_ms);
        sess.field_values
            .insert(el.element_id.clone(), value.to_string());

        let obs = format!(
            "[{} • cua-driver] Selected option '{}' in '{}' ({}).",
            b_display, value, el.label, el.element_id
        );
        sess.record_action(
            "browser_select_option",
            &el.element_id,
            "completed",
            &obs,
            elapsed_ms,
        );

        Ok(serde_json::json!({
            "ok": true,
            "browser": b_display,
            "elementId": el.element_id,
            "label": el.label,
            "selectedValue": value,
            "observation": obs,
        }))
    }

    pub(crate) async fn cua_fill_form(
        &self,
        runner: &dyn CuaRunner,
        conversation_id: &str,
        args: &serde_json::Value,
        cancel: CancellationToken,
    ) -> AppResult<serde_json::Value> {
        let fields_obj = args
            .get("fields")
            .and_then(|v| v.as_object())
            .ok_or_else(|| {
                AppError::Validation(
                    "Missing required 'fields' object (e.g. {\"email\": \"user@example.com\"})"
                        .into(),
                )
            })?;
        let submit_after = args
            .get("submit")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let requested_form_id = args
            .get("form_id")
            .and_then(|v| v.as_str())
            .map(String::from);

        let mut filled = Vec::new();
        let mut unmatched = Vec::new();

        for (idx, (key, raw_val)) in fields_obj.iter().enumerate() {
            let val_str = match raw_val {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let lookup_args = serde_json::json!({
                "element_id": key,
                "name": key,
                "label": key,
                "selector": key,
            });
            let kind_opt = {
                let guard = self.sessions.lock().await;
                guard
                    .get(conversation_id)
                    .and_then(|s| find_element(s, &lookup_args))
                    .map(|e| (e.kind.clone(), e.input_type.clone(), e.label.clone()))
            };

            match kind_opt {
                Some((kind, input_type, label)) => {
                    if kind == "select" {
                        let sel_args = serde_json::json!({
                            "element_id": key,
                            "name": key,
                            "label": key,
                            "value": val_str,
                        });
                        self.cua_select_option(runner, conversation_id, &sel_args, cancel.clone())
                            .await?;
                    } else {
                        let type_args = serde_json::json!({
                            "element_id": key,
                            "name": key,
                            "label": key,
                            "selector": key,
                            "text": val_str,
                            "clear_first": true,
                        });
                        self.cua_type_text(runner, conversation_id, &type_args, cancel.clone())
                            .await?;
                    }
                    let is_pw = input_type.as_deref() == Some("password");
                    filled.push(serde_json::json!({
                        "key": key,
                        "label": label,
                        "value": if is_pw { "••••••••" } else { &val_str },
                    }));
                    human_pause(runner, 110, idx, &cancel).await?;
                }
                None => unmatched.push(key.clone()),
            }
        }

        if filled.is_empty() && !unmatched.is_empty() {
            return Err(AppError::Browser(format!(
                "None of the requested form fields ({}) matched inputs on the current page",
                unmatched.join(", ")
            )));
        }

        if submit_after {
            let submit_args = serde_json::json!({ "form_id": requested_form_id });
            let mut res = self
                .cua_submit_form(runner, conversation_id, &submit_args, cancel)
                .await?;
            if let Some(obj) = res.as_object_mut() {
                obj.insert("filledFields".into(), serde_json::json!(filled));
                obj.insert("unmatchedFields".into(), serde_json::json!(unmatched));
            }
            return Ok(res);
        }

        Ok(serde_json::json!({
            "ok": true,
            "formId": requested_form_id.unwrap_or_else(|| "form-1".into()),
            "filledFields": filled,
            "unmatchedFields": unmatched,
            "observation": format!("Filled {} live form field(s) via cua-driver.", filled.len()),
        }))
    }

    pub(crate) async fn cua_submit_form(
        &self,
        runner: &dyn CuaRunner,
        conversation_id: &str,
        args: &serde_json::Value,
        cancel: CancellationToken,
    ) -> AppResult<serde_json::Value> {
        let req_form_id = args.get("form_id").and_then(|v| v.as_str());
        let (submit_btn_id, fallback_input_id, resolved_fid) = {
            let guard = self.sessions.lock().await;
            let sess = guard.get(conversation_id).ok_or_else(|| {
                AppError::Browser("No active browser session. Call browser_navigate first.".into())
            })?;
            let form_opt = find_form(sess, req_form_id);
            let fid = form_opt
                .map(|f| f.form_id.clone())
                .unwrap_or_else(|| "form-1".into());
            let btn_id = form_opt
                .and_then(|f| f.submit_element_id.clone())
                .or_else(|| {
                    sess.elements
                        .iter()
                        .filter(|e| e.kind == "button" && !e.disabled)
                        .find(|e| is_likely_submit_label(&e.label))
                        .map(|e| e.element_id.clone())
                });
            let last_input = sess
                .elements
                .iter()
                .rev()
                .find(|e| e.kind == "input" && !e.disabled)
                .map(|e| e.element_id.clone());
            (btn_id, last_input, fid)
        };

        let mut out = if let Some(btn_ref) = submit_btn_id {
            self.cua_click_element(
                runner,
                conversation_id,
                &serde_json::json!({ "element_id": btn_ref }),
                cancel,
            )
            .await?
        } else if let Some(in_ref) = fallback_input_id {
            self.cua_type_text(
                runner,
                conversation_id,
                &serde_json::json!({
                    "element_id": in_ref,
                    "text": "",
                    "clear_first": false,
                    "press_enter": true
                }),
                cancel,
            )
            .await?
        } else {
            self.cua_press_key(
                runner,
                conversation_id,
                &serde_json::json!({ "key": "Enter" }),
                cancel,
            )
            .await?
        };

        if let Some(obj) = out.as_object_mut() {
            obj.insert("submittedFormId".into(), serde_json::json!(resolved_fid));
            obj.insert("submittedMethod".into(), serde_json::json!("LIVE"));
        }
        Ok(out)
    }

    pub(crate) async fn cua_search_page(
        &self,
        runner: &dyn CuaRunner,
        conversation_id: &str,
        args: &serde_json::Value,
        cancel: CancellationToken,
    ) -> AppResult<serde_json::Value> {
        let started = Instant::now();
        let query = args
            .get("query")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Validation("Missing required 'query' argument".into()))?;
        let submit_search_box = args
            .get("submit_search_box")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let web_search = args
            .get("web_search")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let engine = args.get("engine").and_then(|v| v.as_str());
        let browser_override = args.get("browser").and_then(|v| v.as_str());

        let has_page = self.has_active_session(conversation_id).await;

        // 1. Full web search on the device browser when requested or when no page is open yet
        if web_search || !has_page {
            let binding = self
                .get_or_bind_cua(runner, conversation_id, browser_override, &cancel)
                .await?;
            let search_url = build_web_search_url(query, &binding.browser_kind, engine);
            let mut nav_res = self
                .cua_navigate(runner, conversation_id, &search_url, browser_override, cancel)
                .await?;
            if let Some(obj) = nav_res.as_object_mut() {
                obj.insert("searchQuery".into(), serde_json::json!(query));
                obj.insert("searchMode".into(), serde_json::json!("web_search"));
            }
            return Ok(nav_res);
        }

        // 2. Submit through the active website's search input box like a human (keystrokes + Enter)
        if submit_search_box {
            let search_input_id = {
                let guard = self.sessions.lock().await;
                guard.get(conversation_id).and_then(|sess| {
                    sess.elements
                        .iter()
                        .find(|el| {
                            !el.disabled
                                && matches!(el.kind.as_str(), "input" | "textarea")
                                && (el.input_type.as_deref() == Some("search")
                                    || el.label.to_ascii_lowercase().contains("search")
                                    || el.label.to_ascii_lowercase().contains("tìm")
                                    || matches!(
                                        el.label.to_ascii_lowercase().as_str(),
                                        "q" | "query" | "keyword"
                                    ))
                        })
                        .map(|el| el.element_id.clone())
                })
            };

            if let Some(el_id) = search_input_id {
                return self
                    .cua_type_text(
                        runner,
                        conversation_id,
                        &serde_json::json!({
                            "element_id": el_id,
                            "text": query,
                            "clear_first": true,
                            "press_enter": true
                        }),
                        cancel,
                    )
                    .await;
            }
        }

        // 3. Semantic in-page search via cua-driver get_browser_state(query) + live page blocks
        let binding = self
            .get_or_bind_cua(runner, conversation_id, browser_override, &cancel)
            .await?;
        let scoped_snap =
            fetch_semantic_snapshot(runner, &binding, Some(query), false, &cancel).await;

        let mut guard = self.sessions.lock().await;
        let sess = guard
            .entry(conversation_id.to_string())
            .or_insert_with(|| BrowserSession::new(conversation_id));

        let q_lower = query.to_ascii_lowercase();
        let mut matching_blocks: Vec<String> = sess
            .text_blocks
            .iter()
            .filter(|b| b.to_ascii_lowercase().contains(&q_lower))
            .take(15)
            .cloned()
            .collect();

        let mut matching_elements: Vec<BrowserElement> = sess
            .elements
            .iter()
            .filter(|el| {
                el.label.to_ascii_lowercase().contains(&q_lower)
                    || el
                        .href
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .contains(&q_lower)
            })
            .take(20)
            .cloned()
            .collect();

        if let Ok(scoped) = scoped_snap {
            for blk in scoped.text_blocks {
                if blk.to_ascii_lowercase().contains(&q_lower)
                    && !matching_blocks.contains(&blk)
                    && matching_blocks.len() < 20
                {
                    matching_blocks.push(blk);
                }
            }
            for el in scoped.elements {
                if !matching_elements
                    .iter()
                    .any(|existing| existing.element_id == el.element_id)
                    && matching_elements.len() < 25
                {
                    matching_elements.push(el);
                }
            }
        }

        let matching_headings: Vec<BrowserHeading> = sess
            .headings
            .iter()
            .filter(|h| h.text.to_ascii_lowercase().contains(&q_lower))
            .cloned()
            .collect();

        let elapsed_ms = started.elapsed().as_millis() as u64;
        let obs = format!(
            "[{} • cua-driver] Searched live page for '{}': {} text block(s), {} heading(s), {} interactive element(s).",
            binding.browser_display,
            query,
            matching_blocks.len(),
            matching_headings.len(),
            matching_elements.len()
        );
        sess.record_action("browser_search_page", query, "completed", &obs, elapsed_ms);

        Ok(serde_json::json!({
            "query": query,
            "browser": binding.browser_display,
            "url": sess.current_url,
            "title": sess.page_title,
            "matchingTextBlocks": matching_blocks,
            "matchingHeadings": matching_headings,
            "matchingElements": matching_elements,
            "observation": obs,
        }))
    }

    pub(crate) async fn cua_scroll_page(
        &self,
        runner: &dyn CuaRunner,
        conversation_id: &str,
        args: &serde_json::Value,
        cancel: CancellationToken,
    ) -> AppResult<serde_json::Value> {
        let started = Instant::now();
        let direction = args
            .get("direction")
            .and_then(|v| v.as_str())
            .unwrap_or("down")
            .to_ascii_lowercase();
        let amount_px = args
            .get("amount_px")
            .and_then(|v| v.as_u64())
            .unwrap_or(650) as u32;
        let to_text = args
            .get("to_text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let binding = self
            .get_or_bind_cua(runner, conversation_id, None, &cancel)
            .await?;

        let mut parsed_after: Option<ParsedSemanticSnapshot> = None;
        let mut delta_total: i64 = 0;

        if let Some(needle) = to_text {
            let needle_lower = needle.to_ascii_lowercase();
            let mut found = false;
            for step_idx in 0..6 {
                let snap =
                    fetch_semantic_snapshot(runner, &binding, None, false, &cancel).await?;
                if snap.full_text.to_ascii_lowercase().contains(&needle_lower) {
                    parsed_after = Some(snap);
                    found = true;
                    break;
                }
                let _ = runner
                    .call(
                        "browser_pointer",
                        serde_json::json!({
                            "target_id": binding.target_id,
                            "tab_id": binding.tab_id,
                            "session": binding.cua_session,
                            "action": "scroll",
                            "delta_y": 650.0
                        }),
                    )
                    .await?;
                delta_total += 650;
                human_pause(runner, 240, step_idx, &cancel).await?;
            }
            if !found {
                return Err(AppError::Browser(format!(
                    "Scrolled page 6 steps but could not find text '{needle}'"
                )));
            }
        } else {
            let delta_y: f64 = match direction.as_str() {
                "down" => amount_px as f64,
                "up" => -(amount_px as f64),
                "top" => -8000.0,
                "bottom" => 8000.0,
                other => {
                    return Err(AppError::Validation(format!(
                        "Unsupported scroll direction '{other}'. Use 'down', 'up', 'top', or 'bottom'."
                    )));
                }
            };
            delta_total = delta_y as i64;
            let scroll_resp = runner
                .call(
                    "browser_pointer",
                    serde_json::json!({
                        "target_id": binding.target_id,
                        "tab_id": binding.tab_id,
                        "session": binding.cua_session,
                        "action": "scroll",
                        "delta_y": delta_y
                    }),
                )
                .await?;
            if is_refused_or_error(&scroll_resp) {
                // Fallback to PageDown/PageUp/Home/End key on the bound browser window
                let key = match direction.as_str() {
                    "up" => "pageup",
                    "top" => "home",
                    "bottom" => "end",
                    _ => "pagedown",
                };
                let _ = runner
                    .call(
                        "press_key",
                        serde_json::json!({
                            "target": {
                                "kind": "window",
                                "pid": binding.pid,
                                "window_id": binding.window_id
                            },
                            "key": key,
                            "session": binding.cua_session
                        }),
                    )
                    .await?;
            }
            human_pause(runner, 240, 9, &cancel).await?;
            parsed_after =
                Some(fetch_semantic_snapshot(runner, &binding, None, false, &cancel).await?);
        }

        let parsed = parsed_after.unwrap();
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let mut guard = self.sessions.lock().await;
        let sess = guard
            .entry(conversation_id.to_string())
            .or_insert_with(|| BrowserSession::new(conversation_id));
        if delta_total >= 0 {
            sess.scroll_y = sess.scroll_y.saturating_add(delta_total as u32);
        } else {
            sess.scroll_y = sess.scroll_y.saturating_sub((-delta_total) as u32);
        }
        if direction == "top" {
            sess.scroll_y = 0;
        }
        let b_display = binding.browser_display.clone();
        apply_cua_snapshot_to_session(sess, binding, parsed, "scroll", elapsed_ms);

        let viewport_text: String = sess.full_text.chars().take(VIEWPORT_CHARS).collect();
        let obs = format!(
            "[{} • cua-driver] Scrolled '{}' (scrollY~{}px) on '{}' -> {} visible interactive elements.",
            b_display,
            direction,
            sess.scroll_y,
            sess.page_title,
            sess.elements.len()
        );
        sess.record_action("browser_scroll", &direction, "completed", &obs, elapsed_ms);

        Ok(serde_json::json!({
            "browser": b_display,
            "url": sess.current_url,
            "title": sess.page_title,
            "scrollY": sess.scroll_y,
            "pageHeight": sess.page_height,
            "viewportContent": viewport_text,
            "elements": sess.elements.iter().take(35).collect::<Vec<_>>(),
            "observation": obs,
        }))
    }

    pub(crate) async fn cua_press_key(
        &self,
        runner: &dyn CuaRunner,
        conversation_id: &str,
        args: &serde_json::Value,
        cancel: CancellationToken,
    ) -> AppResult<serde_json::Value> {
        let started = Instant::now();
        let binding = self
            .get_or_bind_cua(runner, conversation_id, None, &cancel)
            .await?;

        // Handle JS alert / confirm / prompt dialog if dialog_action is specified
        if let Some(d_act) = args
            .get("dialog_action")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            let inspected = runner
                .call(
                    "browser_dialog",
                    serde_json::json!({
                        "target_id": binding.target_id,
                        "tab_id": binding.tab_id,
                        "action": "inspect",
                        "session": binding.cua_session
                    }),
                )
                .await?;
            let dialog_id = inspected
                .get("dialog_id")
                .or_else(|| inspected.get("dialog").and_then(|d| d.get("dialog_id")))
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    AppError::Browser("No active JavaScript dialog found on this tab".into())
                })?;

            let mut resolve_args = serde_json::json!({
                "target_id": binding.target_id,
                "tab_id": binding.tab_id,
                "action": d_act,
                "dialog_id": dialog_id,
                "session": binding.cua_session
            });
            if let Some(pt) = args.get("prompt_text").and_then(|v| v.as_str()) {
                resolve_args["prompt_text"] = serde_json::json!(pt);
            }
            let res = runner.call("browser_dialog", resolve_args).await?;
            if is_refused_or_error(&res) {
                let msg = extract_cua_error_message(&res)
                    .unwrap_or_else(|| "Failed resolving browser dialog".into());
                return Err(AppError::Browser(msg));
            }
            human_pause(runner, 220, 10, &cancel).await?;
            let parsed = fetch_semantic_snapshot(runner, &binding, None, true, &cancel).await?;
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let mut guard = self.sessions.lock().await;
            let sess = guard
                .entry(conversation_id.to_string())
                .or_insert_with(|| BrowserSession::new(conversation_id));
            let b_display = binding.browser_display.clone();
            apply_cua_snapshot_to_session(sess, binding, parsed, "dialog", elapsed_ms);
            let obs = format!(
                "[{} • cua-driver] Resolved JavaScript dialog with action='{}'.",
                b_display, d_act
            );
            sess.record_action("browser_press_key", d_act, "completed", &obs, elapsed_ms);
            return Ok(build_page_observation_json(sess, &obs));
        }

        let raw_key = args
            .get("key")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::Validation("Missing 'key' (or 'dialog_action') argument".into())
            })?;

        let norm_key = normalize_cua_key_name(raw_key);
        let modifiers: Vec<String> = args
            .get("modifiers")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str())
                    .map(|m| m.to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();

        human_pause(runner, 85, 11, &cancel).await?;

        let key_resp = if !modifiers.is_empty() {
            let mut keys = modifiers.clone();
            keys.push(norm_key.clone());
            runner
                .call(
                    "hotkey",
                    serde_json::json!({
                        "target": {
                            "kind": "window",
                            "pid": binding.pid,
                            "window_id": binding.window_id
                        },
                        "keys": keys,
                        "session": binding.cua_session
                    }),
                )
                .await?
        } else {
            runner
                .call(
                    "press_key",
                    serde_json::json!({
                        "target": {
                            "kind": "window",
                            "pid": binding.pid,
                            "window_id": binding.window_id
                        },
                        "key": norm_key,
                        "session": binding.cua_session
                    }),
                )
                .await?
        };

        if is_refused_or_error(&key_resp) {
            let msg = extract_cua_error_message(&key_resp)
                .unwrap_or_else(|| format!("Failed pressing key '{raw_key}'"));
            return Err(AppError::Browser(msg));
        }

        human_pause(runner, 260, 12, &cancel).await?;
        let parsed = fetch_semantic_snapshot(runner, &binding, None, true, &cancel).await?;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let mut guard = self.sessions.lock().await;
        let sess = guard
            .entry(conversation_id.to_string())
            .or_insert_with(|| BrowserSession::new(conversation_id));
        let b_display = binding.browser_display.clone();
        apply_cua_snapshot_to_session(sess, binding, parsed, "key", elapsed_ms);

        let obs = format!(
            "[{} • cua-driver] Pressed key '{}' -> page '{}' ({}).",
            b_display,
            raw_key,
            sess.page_title,
            sess.current_url.as_deref().unwrap_or("")
        );
        sess.record_action("browser_press_key", raw_key, "completed", &obs, elapsed_ms);

        Ok(build_page_observation_json(sess, &obs))
    }

    pub(crate) async fn cua_refresh_before_extract(
        &self,
        runner: &dyn CuaRunner,
        conversation_id: &str,
    ) -> AppResult<()> {
        let binding = {
            let guard = self.sessions.lock().await;
            guard
                .get(conversation_id)
                .and_then(|s| s.cua_binding.clone())
        };
        if let Some(b) = binding {
            let cancel = CancellationToken::new();
            if let Ok(parsed) = fetch_semantic_snapshot(runner, &b, None, false, &cancel).await {
                let mut guard = self.sessions.lock().await;
                if let Some(sess) = guard.get_mut(conversation_id) {
                    apply_cua_snapshot_to_session(sess, b, parsed, "extract", sess.load_time_ms);
                }
            }
        }
        Ok(())
    }
}

async fn dispatch_cua_pointer_or_click(
    runner: &dyn CuaRunner,
    binding: &CuaBrowserBinding,
    el_ref: &str,
    action_kind: &str,
    input_route: &str,
) -> AppResult<serde_json::Value> {
    if action_kind == "click" {
        runner
            .call(
                "browser_click",
                serde_json::json!({
                    "target_id": binding.target_id,
                    "tab_id": binding.tab_id,
                    "ref": el_ref,
                    "input_route": input_route,
                    "session": binding.cua_session
                }),
            )
            .await
    } else {
        runner
            .call(
                "browser_pointer",
                serde_json::json!({
                    "target_id": binding.target_id,
                    "tab_id": binding.tab_id,
                    "ref": el_ref,
                    "action": action_kind,
                    "input_route": input_route,
                    "session": binding.cua_session
                }),
            )
            .await
    }
}

fn normalize_cua_key_name(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "enter" | "return" | "\n" => "return".into(),
        "esc" | "escape" => "escape".into(),
        "arrowdown" | "down" => "down".into(),
        "arrowup" | "up" => "up".into(),
        "arrowleft" | "left" => "left".into(),
        "arrowright" | "right" => "right".into(),
        "pagedown" | "pgdn" | "page_down" => "pagedown".into(),
        "pageup" | "pgup" | "page_up" => "pageup".into(),
        "spacebar" | " " | "space" => "space".into(),
        "del" | "delete" => "delete".into(),
        "backspace" | "bksp" => "backspace".into(),
        other => other.to_string(),
    }
}
