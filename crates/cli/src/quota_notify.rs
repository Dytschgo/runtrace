use anyhow::Result;
use serde_json::{Value, json};
use t3ui_core::{
    analytics,
    config::Config,
    quota_alerts,
    storage::{Store, clock},
};

pub fn run(c: &Config, s: &Store) -> Result<Value> {
    let now = clock();
    let mut report = if !c.quota.notifications {
        json!({"state":"disabled","shown":0,"failed":0})
    } else if !cfg!(windows) {
        json!({"state":"unsupported","reason":"Native quota notifications require Windows","shown":0,"failed":0})
    } else {
        let readings = analytics::query(s, "quota/current", &Default::default())?;
        quota_alerts::dispatch_configured(
            s,
            &c.quota,
            clock().timestamp_millis(),
            readings["data"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default(),
            |alert| native(c, alert),
        )?
    };
    report["checked_at"] = json!(now.to_rfc3339());
    s.set("quota:notifications", &report.to_string())?;
    Ok(report)
}

pub fn routes(store: Store) -> axum::Router {
    use axum::{Json, http::StatusCode, routing::post};
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Snooze {
        provider: String,
    }
    let store = std::sync::Arc::new(std::sync::Mutex::new(store));
    axum::Router::new().route(
        "/api/v1/quota/notifications/snooze",
        post(move |Json(request): Json<Snooze>| {
            let store = store.clone();
            async move {
                if !quota_alerts::valid_provider(&request.provider) {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":{"code":"invalid_quota_provider"}})),
                    );
                }
                match tokio::task::spawn_blocking(move || {
                    let store = store
                        .lock()
                        .map_err(|_| anyhow::anyhow!("Quota store lock unavailable"))?;
                    let until = quota_alerts::snooze(
                        &store,
                        &request.provider,
                        clock().timestamp_millis(),
                    )?;
                    Ok::<_, anyhow::Error>(
                        json!({"provider":request.provider,"snoozed_until":until}),
                    )
                })
                .await
                {
                    Ok(Ok(body)) => (StatusCode::OK, Json(body)),
                    _ => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":{"code":"quota_snooze_unavailable"}})),
                    ),
                }
            }
        }),
    )
}

pub fn snooze(c: &Config, provider: &str) -> Result<()> {
    anyhow::ensure!(
        quota_alerts::valid_provider(provider),
        "Invalid quota provider"
    );
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .timeout_global(Some(std::time::Duration::from_secs(5)))
        .build()
        .into();
    let reply: Value = agent
        .post(format!(
            "{}/api/v1/quota/notifications/snooze",
            crate::control::url(c)
        ))
        .send_json(json!({"provider":provider}))?
        .body_mut()
        .read_json()?;
    println!("{reply}");
    Ok(())
}

#[cfg(not(windows))]
fn native(_: &Config, _: &quota_alerts::Alert) -> Result<()> {
    anyhow::bail!("Native quota notifications require Windows")
}

#[cfg(windows)]
fn native(c: &Config, alert: &quota_alerts::Alert) -> Result<()> {
    use std::{
        io::{BufRead, BufReader},
        os::windows::process::CommandExt,
        process::{Command, Stdio},
        sync::mpsc,
        time::Duration,
    };
    // Text travels as environment data, never executable PowerShell source.
    // BalloonTipShown acknowledges actual shell display, rather than API launch.
    const SCRIPT: &str = r#"
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$notice=[System.Windows.Forms.NotifyIcon]::new()
$menu=[System.Windows.Forms.ContextMenuStrip]::new()
$open={Start-Process -FilePath $env:RUNTRACE_NOTIFY_URL}
$null=$menu.Items.Add('Open dashboard',$null,$open)
$null=$menu.Items.Add('Snooze 30 min',$null,{
  try {
    $null=Invoke-RestMethod -Method Post -Uri ($env:RUNTRACE_NOTIFY_URL + '/api/v1/quota/notifications/snooze') -ContentType 'application/json' -Body $env:RUNTRACE_NOTIFY_SNOOZE -TimeoutSec 3
  } catch {
    $notice.ShowBalloonTip(4000,'Runtrace quota','Could not snooze quota notifications.',[System.Windows.Forms.ToolTipIcon]::Warning)
  }
})
try {
  $notice.Icon=[System.Drawing.SystemIcons]::Information
  $notice.Text='Runtrace quota'
  $notice.ContextMenuStrip=$menu
  $notice.add_BalloonTipClicked($open)
  $notice.add_BalloonTipShown({[Console]::Out.WriteLine('RUNTRACE_QUOTA_SHOWN');[Console]::Out.Flush()})
  $notice.Visible=$true
  $notice.ShowBalloonTip(12000,$env:RUNTRACE_NOTIFY_TITLE,$env:RUNTRACE_NOTIFY_BODY,[System.Windows.Forms.ToolTipIcon]::Info)
  $until=[DateTime]::UtcNow.AddSeconds(16)
  while([DateTime]::UtcNow -lt $until) {[System.Windows.Forms.Application]::DoEvents();[Threading.Thread]::Sleep(50)}
} finally {$notice.Dispose();$menu.Dispose()}
"#;
    let (title, body) = message(alert);
    let mut child = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("RUNTRACE_NOTIFY_TITLE", title)
        .env("RUNTRACE_NOTIFY_BODY", body)
        .env("RUNTRACE_NOTIFY_URL", crate::control::url(c))
        .env(
            "RUNTRACE_NOTIFY_SNOOZE",
            json!({"provider":alert.provider}).to_string(),
        )
        .creation_flags(0x08000000)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()?;
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let shown = BufReader::new(stdout).read_line(&mut line).is_ok()
            && line.trim() == "RUNTRACE_QUOTA_SHOWN";
        let _ = tx.send(shown);
    });
    if rx.recv_timeout(Duration::from_secs(8)) == Ok(true) {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    } else {
        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!("Windows did not acknowledge displaying the quota notification")
    }
}

#[cfg(any(windows, test))]
fn message(alert: &quota_alerts::Alert) -> (&'static str, String) {
    let provider = match alert.provider.as_str() {
        "claude" | "claudeAgent" => "Claude",
        "codex" => "Codex",
        "grok" => "Grok",
        "muse" => "Muse",
        "antigravity" => "Antigravity",
        other => other,
    };
    let window = match alert.window.as_str() {
        "five_hour" | "primary" => "5-hour",
        "weekly" | "seven_day" | "secondary" => "weekly",
        other => other,
    };
    let time = |at: chrono::DateTime<chrono::Utc>| {
        at.with_timezone(&chrono::Local).format("%H:%M").to_string()
    };
    if let Some(eta) = alert.limit_hit_at {
        let band = alert
            .limit_hit_band
            .as_ref()
            .map_or_else(String::new, |band| {
                let first = time(band.earliest_at);
                band.latest_at.map_or_else(
                    || format!(" (as early as {first}, slower pace may last until reset)"),
                    |last| format!(" ({first}–{})", time(last)),
                )
            });
        (
            "Runtrace quota forecast",
            format!(
                "{provider} {window} limit at about {} at this pace{band}.",
                time(eta)
            ),
        )
    } else {
        (
            "Runtrace quota reminder",
            format!(
                "{provider} {window} limit is {:.0}% used.",
                100.0 - alert.remaining_percentage
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};

    #[test]
    fn message_shows_local_eta_and_band_or_observed_usage() {
        let eta = "2026-11-17T12:00:00Z"
            .parse::<chrono::DateTime<Utc>>()
            .unwrap();
        let mut alert = quota_alerts::Alert {
            provider: "claude".into(),
            window: "five_hour".into(),
            reset_at: (eta + Duration::hours(1)).to_rfc3339(),
            remaining_percentage: 7.,
            limit_hit_at: Some(eta),
            limit_hit_band: Some(t3ui_core::quota_forecast::LimitHitBand {
                earliest_at: eta - Duration::minutes(15),
                latest_at: Some(eta + Duration::minutes(15)),
            }),
            early_notice_used_pct: None,
        };
        let body = message(&alert).1;
        let local = eta.with_timezone(&chrono::Local).format("%H:%M");
        assert!(body.starts_with(&format!(
            "Claude 5-hour limit at about {local} at this pace ("
        )));
        assert!(body.contains('–'));
        alert.limit_hit_at = None;
        assert_eq!(message(&alert).1, "Claude 5-hour limit is 93% used.");
    }
}
