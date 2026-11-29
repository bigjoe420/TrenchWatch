//! Alert fan-out: after the analysis stage persists a launch's verdict,
//! fire a desktop notification and/or a Discord webhook when the worst
//! severity meets the configured threshold (M5).
//!
//! Receipts discipline applies here too: the alert text is derived from the
//! same flag explanations the dashboard shows — never a bare score, never a
//! paraphrase that could drift from the evidence.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;
use tauri::AppHandle;
use tauri_plugin_notification::NotificationExt;

use crate::config::AlertConfig;
use crate::risk::{Graduation, LaunchAnalysis, Severity};

/// The *shared* app config (same `Arc<Mutex<Config>>` the wizard/settings
/// commands update live and persist to `config.toml`). The alert engine
/// reads `config.alerts` on every notify — holding a startup-time clone
/// here silently blinds the stage to wizard-saved webhooks on a first run
/// (config is empty at launch, the wizard fills it in, and the clone never
/// sees the update: no error, just no alerts).
pub type SharedAlertConfig = std::sync::Arc<Mutex<crate::config::Config>>;

const DEDUPE_CAP: usize = 10_000;

/// Webhook avatar — the repo emblem, served from the repo itself so the
/// alerts post with the TrenchWatch mark in every channel.
const DISCORD_AVATAR_URL: &str =
    "https://raw.githubusercontent.com/bigjoe420/TrenchWatch/main/assets/discord-avatar.png";

pub struct Alerts {
    config: SharedAlertConfig,
    app: AppHandle,
    http: reqwest::Client,
    /// Signatures already alerted on, so a re-assessment never double-fires.
    fired: Mutex<HashSet<String>>,
}

impl Alerts {
    pub fn new(config: SharedAlertConfig, app: AppHandle) -> Self {
        Self {
            config,
            app,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .expect("alert http client"),
            fired: Mutex::new(HashSet::new()),
        }
    }

    /// Evaluate one analysis and fire every configured channel that qualifies.
    pub async fn notify(&self, analysis: &LaunchAnalysis) {
        let config = match self.config.lock() {
            Ok(shared) => shared.alerts.clone(),
            Err(_) => return,
        };
        if !should_alert(analysis, &config) {
            return;
        }
        if !self.mark_fired(&analysis.signature) {
            return; // already alerted for this signature
        }
        tracing::info!(signature = %analysis.signature, "alert fired");

        if config.desktop_notifications {
            self.desktop(analysis);
        }
        if !config.discord_webhook_url.is_empty() {
            // Flag alerts prefer the dedicated critical webhook when one is
            // configured; otherwise they fall back to the main webhook.
            let webhook = if config.discord_critical_webhook_url.is_empty() {
                &config.discord_webhook_url
            } else {
                &config.discord_critical_webhook_url
            };
            self.discord(analysis, webhook).await;
        }
    }

    fn mark_fired(&self, signature: &str) -> bool {
        let mut fired = match self.fired.lock() {
            Ok(fired) => fired,
            Err(_) => return false,
        };
        if !fired.insert(signature.to_string()) {
            return false;
        }
        if fired.len() > DEDUPE_CAP {
            fired.clear(); // crude but bounded; re-firing after 10k is acceptable
        }
        true
    }

    fn desktop(&self, analysis: &LaunchAnalysis) {
        let worst = worst_severity(analysis).unwrap_or(Severity::Info);
        let mint = analysis
            .mint
            .as_deref()
            .map(short)
            .unwrap_or_else(|| "unknown mint".to_string());
        let title = format!("{} — {}", severity_word(worst), mint);
        let body = analysis
            .flags
            .iter()
            .max_by_key(|flag| flag.severity)
            .map(|flag| flag.explanation.clone())
            .unwrap_or_else(|| format!("No risk flags found as of slot {}.", analysis.slot));

        let result = self
            .app
            .notification()
            .builder()
            .title(&title)
            .body(truncate(&body, 220))
            .show();
        if let Err(error) = result {
            tracing::warn!(%error, "desktop notification failed");
        }
    }

    async fn discord(&self, analysis: &LaunchAnalysis, webhook: &str) {
        let payload = discord_payload(analysis);
        let result = self.http.post(webhook).json(&payload).send().await;
        match result {
            Ok(response) if response.status().is_success() => {}
            Ok(response) => {
                tracing::warn!(status = %response.status(), "discord webhook rejected alert");
            }
            Err(error) => {
                tracing::warn!(%error, "discord webhook unreachable");
            }
        }
    }

    /// A launch graduated from its launchpad to a real DEX pool. Fires when
    /// enabled in settings, independent of the risk threshold — a graduation
    /// is a lifecycle event, not a verdict.
    pub async fn notify_graduation(&self, analysis: &LaunchAnalysis) {
        let config = match self.config.lock() {
            Ok(shared) => shared.alerts.clone(),
            Err(_) => return,
        };
        if !config.graduation_alerts {
            return;
        }
        let Some(graduation) = &analysis.graduation else {
            return;
        };
        if !self.mark_fired(&format!("grad:{}", graduation.signature)) {
            return; // one alert per migration transaction
        }
        tracing::info!(signature = %graduation.signature, "graduation alert fired");

        if config.desktop_notifications {
            self.desktop_graduation(analysis, graduation);
        }
        if !config.discord_webhook_url.is_empty() {
            self.discord_graduation(analysis, graduation, &config.discord_webhook_url)
                .await;
        }
    }

    fn desktop_graduation(&self, analysis: &LaunchAnalysis, graduation: &Graduation) {
        let mint = analysis
            .mint
            .as_deref()
            .map(short)
            .unwrap_or_else(|| "unknown mint".to_string());
        let venue = &graduation.venue_label;
        let title = format!("Graduated to {venue} — {mint}");
        let body = format!(
            "Bonding-curve phase ended; liquidity moved to a {venue} pool at slot {slot}. \
             At birth: {verdict}.",
            slot = graduation.slot,
            verdict = birth_verdict_text(analysis),
        );
        let result = self
            .app
            .notification()
            .builder()
            .title(&title)
            .body(&body)
            .show();
        if let Err(error) = result {
            tracing::warn!(%error, "desktop graduation notification failed");
        }
    }

    async fn discord_graduation(
        &self,
        analysis: &LaunchAnalysis,
        graduation: &Graduation,
        webhook: &str,
    ) {
        let payload = graduation_payload(analysis, graduation);
        let result = self.http.post(webhook).json(&payload).send().await;
        match result {
            Ok(response) if response.status().is_success() => {}
            Ok(response) => {
                tracing::warn!(status = %response.status(), "discord webhook rejected graduation alert");
            }
            Err(error) => {
                tracing::warn!(%error, "discord webhook unreachable for graduation alert");
            }
        }
    }
}

/// Pure gate: alerts fire only when the worst flag severity reaches the
/// configured threshold. No flags → no alert, whatever the threshold.
pub fn should_alert(analysis: &LaunchAnalysis, config: &AlertConfig) -> bool {
    match worst_severity(analysis) {
        Some(severity) => severity >= config.min_severity,
        None => false,
    }
}

pub fn worst_severity(analysis: &LaunchAnalysis) -> Option<Severity> {
    analysis.flags.iter().map(|flag| flag.severity).max()
}

/// `abcdef…wxyz` display form for base58 addresses (ASCII-safe slicing).
fn short(address: &str) -> String {
    if address.len() > 12 {
        format!("{}…{}", &address[..6], &address[address.len() - 4..])
    } else {
        address.to_string()
    }
}

fn severity_word(severity: Severity) -> &'static str {
    match severity {
        Severity::Critical => "CRITICAL launch flagged",
        Severity::Warn => "Warning on new launch",
        Severity::Info => "Note on new launch",
    }
}

/// Discord renders `<>`, `&`, and markdown — escape so receipt text arrives
/// verbatim instead of turning into invisible links or formatting.
pub fn escape_discord(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let cut: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{cut}…")
}

fn discord_payload(analysis: &LaunchAnalysis) -> serde_json::Value {
    let worst = worst_severity(analysis).unwrap_or(Severity::Info);
    let color = match worst {
        Severity::Critical => 0xff4d6d,
        Severity::Warn => 0xffa100,
        Severity::Info => 0x22d3ee,
    };
    let headline = analysis
        .flags
        .iter()
        .max_by_key(|flag| flag.severity)
        .map(|flag| escape_discord(&flag.explanation))
        .unwrap_or_else(|| format!("No risk flags found as of slot {}.", analysis.slot));
    let pending = analysis.not_assessed.len();

    json!({
        "username": "TrenchWatch",
        "avatar_url": DISCORD_AVATAR_URL,
        "embeds": [{
            "title": format!("{} — slot {}", severity_word(worst), analysis.slot),
            "description": headline,
            "color": color,
            "fields": [
                {"name": "token mint", "value": escape_discord(analysis.mint.as_deref().unwrap_or("not identified")), "inline": true},
                {"name": "not yet assessed", "value": format!("{pending} signal(s)"), "inline": true},
                {"name": "signature", "value": escape_discord(&analysis.signature)},
            ],
            "footer": {"text": "Verdict derived from on-chain receipts — never a bare score."}
        }]
    })
}

/// Graduation embed: a lifecycle announcement, not a risk verdict — the
/// receipt is the migration transaction that created the DEX pool. The
/// launch-time verdict rides along because we watched this token from
/// birth: graduation with baggage reads differently than a clean one.
fn graduation_payload(analysis: &LaunchAnalysis, graduation: &Graduation) -> serde_json::Value {
    let mint = analysis.mint.as_deref().unwrap_or("not identified");
    let birth_verdict = birth_verdict_text(analysis);
    json!({
        "username": "TrenchWatch",
        "avatar_url": DISCORD_AVATAR_URL,
        "embeds": [{
            "title": format!("🎓 Graduated to {} — slot {}", graduation.venue_label, graduation.slot),
            "description": escape_discord(&format!(
                "A token TrenchWatch tracked from its Pump.fun launch just graduated: \
                 the bonding curve ended and its liquidity moved to a {venue} pool. \
                 Centralized-exchange listings are not visible on-chain and are not tracked.",
                venue = graduation.venue_label,
            )),
            "color": 0x22d3ee,
            "fields": [
                {"name": "token mint", "value": escape_discord(mint), "inline": true},
                {"name": "at birth", "value": escape_discord(&birth_verdict), "inline": true},
                {"name": "launched at slot", "value": analysis.slot.to_string(), "inline": true},
                {"name": "launched", "value": escape_discord(&analysis.signature)},
                {"name": "migration transaction", "value": escape_discord(&graduation.signature)},
            ],
            "footer": {"text": "Graduation detected on-chain: the pool-creation transaction IS the migration — same mint, same receipt."}
        }]
    })
}

/// One-line verdict recap from the launch analysis: counts by severity, or
/// an explicit "no flags found" — never the word "safe".
fn birth_verdict_text(analysis: &LaunchAnalysis) -> String {
    if analysis.flags.is_empty() {
        let pending = analysis.not_assessed.len();
        return format!("no flags found at launch ({pending} signal(s) unassessed)");
    }
    let criticals = analysis
        .flags
        .iter()
        .filter(|flag| flag.severity == Severity::Critical)
        .count();
    let warnings = analysis
        .flags
        .iter()
        .filter(|flag| flag.severity == Severity::Warn)
        .count();
    let infos = analysis
        .flags
        .iter()
        .filter(|flag| flag.severity == Severity::Info)
        .count();
    let mut parts = Vec::new();
    if criticals > 0 {
        parts.push(format!("{criticals} critical"));
    }
    if warnings > 0 {
        parts.push(format!("{warnings} warning"));
    }
    if infos > 0 {
        parts.push(format!("{infos} note"));
    }
    format!("flagged at birth: {}", parts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::MintAccount;
    use crate::risk::{AnalysisContext, AnalysisInput, HolderSnapshot};

    fn analysis_with(severity: Severity) -> LaunchAnalysis {
        let input = AnalysisInput {
            mint_address: "mint111".to_string(),
            mint: Some(MintAccount {
                supply_raw: 1_000_000_000_000,
                decimals: 6,
                mint_authority: Some("auth".to_string()),
                freeze_authority: None,
            }),
            holders: vec![HolderSnapshot {
                address: "holder".to_string(),
                amount_raw: 500_000,
            }],
            dev_wallet: Some("auth".to_string()),
        };
        let context = AnalysisContext {
            signature: "sig",
            slot: 42,
            observed_unix_ms: 1_700_000_000_000,
        };
        let mut analysis = crate::risk::assess(Some(&input), &context, vec![]);
        analysis.flags[0].severity = severity;
        analysis
    }

    #[test]
    fn critical_triggers_at_critical_threshold() {
        let analysis = analysis_with(Severity::Critical);
        let mut config = AlertConfig::default();
        assert!(should_alert(&analysis, &config));
        config.min_severity = Severity::Info;
        assert!(should_alert(&analysis, &config));
    }

    #[test]
    fn threshold_excludes_lower_severities() {
        let analysis = analysis_with(Severity::Warn);
        let config = AlertConfig::default(); // critical only
        assert!(!should_alert(&analysis, &config));
    }

    #[test]
    fn no_flags_never_alerts() {
        let context = AnalysisContext {
            signature: "sig",
            slot: 42,
            observed_unix_ms: 1_700_000_000_000,
        };
        let analysis = crate::risk::assess(None, &context, vec![]);
        let config = AlertConfig::default();
        assert!(!should_alert(&analysis, &config));
    }

    #[test]
    fn discord_escapes_markup_and_builds_receipt_fields() {
        assert_eq!(escape_discord("<a>&b"), "&lt;a&gt;&amp;b");
        // A signature laced with Discord markup proves payload-level escaping.
        let mut analysis = analysis_with(Severity::Critical);
        analysis.signature = "<sig>&".to_string();
        let payload = discord_payload(&analysis);
        let text = payload.to_string();
        assert!(text.contains("&lt;sig&gt;&amp;"), "payload must be escaped");
        assert!(text.contains("token mint"));
        assert!(text.contains("on-chain receipts"));
    }

    #[test]
    fn graduation_payload_carries_both_receipts() {
        let mut analysis = analysis_with(Severity::Critical);
        analysis.signature = "launch-sig".to_string();
        analysis.mint = Some("<mint>&".to_string());
        analysis.graduation = Some(crate::risk::Graduation {
            signature: "migration-sig".to_string(),
            slot: 43,
            venue_label: "PumpSwap".to_string(),
            detected_unix_ms: 1_700_000_001_000,
        });
        let payload = graduation_payload(&analysis, analysis.graduation.as_ref().unwrap());
        let text = payload.to_string();
        assert!(text.contains("&lt;mint&gt;&amp;"), "mint must be escaped");
        assert!(text.contains("migration-sig"));
        assert!(text.contains("launch-sig"));
        assert!(text.contains("Graduated to PumpSwap"));
        assert!(text.contains("flagged at birth"), "embed must carry the launch verdict");
    }

    #[test]
    fn birth_verdict_never_says_safe() {
        let no_flags = crate::risk::assess(
            None,
            &AnalysisContext {
                signature: "sig",
                slot: 1,
                observed_unix_ms: 1,
            },
            vec![],
        );
        assert!(birth_verdict_text(&no_flags).contains("no flags found at launch"));
        assert!(!birth_verdict_text(&no_flags).contains("safe"));
    }
}
