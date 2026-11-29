//! Subscription manager: connects to the endpoint, subscribes to the
//! pool-creation programs, filters raw mentions down to actual pool-creation
//! transactions, and forwards [`LaunchEvent`]s into the pipeline.
//!
//! Reconnect policy: exponential backoff with deterministic jitter, and
//! every status is plain language — the UI shows these strings verbatim
//! (user-friendly is a requirement, not a nicety).

use serde::Serialize;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::sleep;

use crate::pipeline::PipelineHandle;
use crate::provider::{ChainProvider, LogNotification, ProviderError, WsProvider};

/// Programs whose logs we watch, with human labels for the UI.
pub const RAYDIUM_PROGRAM: &str = "675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8";
pub const ORCA_PROGRAM: &str = "whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc";
pub const PUMPFUN_PROGRAM: &str = "6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P";
pub const PUMPSWAP_PROGRAM: &str = "pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA";

pub const POOL_PROGRAMS: &[(&str, &str)] = &[
    (RAYDIUM_PROGRAM, "Raydium AMM v4"),
    (ORCA_PROGRAM, "Orca Whirlpools"),
    (PUMPFUN_PROGRAM, "Pump.fun"),
    (PUMPSWAP_PROGRAM, "PumpSwap"),
];

/// Per-program log fragments that mark a pool-creation instruction. Raw
/// mentions fire for *every* transaction touching these programs (swaps
/// included), so without this filter the pipeline would drown.
const CREATION_MARKERS: &[(&str, &[&str])] = &[
    (
        "675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8",
        &["Instruction: Initialize2"],
    ),
    (
        "whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc",
        &["Instruction: InitializePool"],
    ),
    (
        "6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P",
        // Pump.fun's program upgrade renamed the launch instruction:
        // live traffic emits "Instruction: CreateV2" (Create is the legacy
        // name, kept for older program deployments). Suffix-exact matching
        // still excludes CPI noise like CreateAtaWithCloseAuthority, and
        // launch-and-buy wrappers (CreateCoinAndBuyBondingCurveV3) show up
        // through the pump.fun CreateV2 CPI they invoke. Moonshot tokens
        // enter pump.fun custody via "Instruction: Migrate" — without it
        // their entire life cycle is invisible to the listener.
        &[
            "Instruction: Create",
            "Instruction: CreateV2",
            "Instruction: Migrate",
        ],
    ),
    (
        "pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA",
        &["Instruction: CreatePool"],
    ),
];

/// A new-pool launch as detected on-chain. Evidence stays raw: signature,
/// slot, and the actual program logs, so anyone can re-verify.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct LaunchEvent {
    pub signature: String,
    pub slot: u64,
    pub program: String,
    pub program_label: String,
    pub logs: Vec<String>,
    pub detected_unix_ms: u64,
}

/// Listener state, surfaced verbatim to the UI.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum ListenerStatus {
    Connecting,
    Live { since_slot: u64 },
    Reconnecting { attempt: u32, in_secs: u64 },
    Failed { reason: String },
}

impl ListenerStatus {
    pub fn plain_text(&self) -> String {
        match self {
            ListenerStatus::Connecting => "Connecting to the Solana endpoint…".to_string(),
            ListenerStatus::Live { .. } => "Connected — watching for new pools".to_string(),
            ListenerStatus::Reconnecting { attempt, in_secs } => {
                format!("Connection dropped — reconnecting in {in_secs}s (attempt {attempt})")
            }
            ListenerStatus::Failed { reason } => format!("Listener stopped: {reason}"),
        }
    }
}

fn backoff_secs(attempt: u32) -> u64 {
    let base = 2u64.saturating_pow(attempt.min(5));
    let capped = base.min(60);
    // Deterministic jitter (no extra rand dep): spreads reconnect storms.
    let jitter = u64::from(attempt).wrapping_mul(997) % 3;
    capped + jitter
}

/// Cooldown after a 429 from the endpoint. Helius rate-limits per IP and caps
/// concurrent sessions per key; reconnecting every ~30s keeps the limiter hot
/// and extends the outage. Back off for minutes instead — the server-side
/// session/inactivity timers need time to clear either way.
const RATE_LIMIT_COOLDOWN_SECS: u64 = 300;

fn is_rate_limited(error: &ProviderError) -> bool {
    error.to_string().contains("429")
}

fn retry_secs(error: &ProviderError, attempt: u32) -> u64 {
    if is_rate_limited(error) {
        RATE_LIMIT_COOLDOWN_SECS
    } else {
        backoff_secs(attempt)
    }
}

fn is_pool_creation(program: &str, logs: &[String]) -> bool {
    let matches_marker = CREATION_MARKERS
        .iter()
        .find(|(marker_program, _)| *marker_program == program)
        .map(|(_, markers)| {
            logs.iter().any(|log| {
                // Suffix match, not substring: third-party aggregators CPI-ing
                // into the launchpad emit logs like "Instruction:
                // CreateAtaWithCloseAuthority", which would false-positive
                // the "Instruction: Create" marker if matched by substring.
                let log = log.trim_end();
                markers.iter().any(|marker| log.ends_with(marker))
            })
        })
        .unwrap_or(false);
    // Failed transactions still emit "Instruction: <X>" logs — a launch
    // that reverted created no pool, so it is not a launch.
    let transaction_failed = logs.iter().any(|log| log.contains(" failed:"));
    matches_marker && !transaction_failed
}

fn label_for(program: &str) -> &'static str {
    POOL_PROGRAMS
        .iter()
        .find(|(id, _)| id == &program)
        .map(|(_, label)| *label)
        .unwrap_or("unknown program")
}

/// A Moonshot migration is a custody transfer, not a fresh launch — the UI
/// and the dashboard filters should say so.
const MOONSHOT_MIGRATION_MARKER: &str = "Instruction: Migrate";

fn is_moonshot_migration(program: &str, logs: &[String]) -> bool {
    program == PUMPFUN_PROGRAM
        && logs
            .iter()
            .any(|log| log.trim_end().ends_with(MOONSHOT_MIGRATION_MARKER))
}

/// Convert a raw notification into a launch event, applying the
/// pool-creation filter. Public so the `sniff` example uses the exact same
/// logic as the shipped listener (one filter, not two).
pub fn to_launch_event(notification: LogNotification) -> Option<LaunchEvent> {
    if !is_pool_creation(&notification.program, &notification.logs) {
        return None;
    }
    let detected_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let program_label = if is_moonshot_migration(&notification.program, &notification.logs) {
        format!("{} (Moonshot migration)", label_for(&notification.program))
    } else {
        label_for(&notification.program).to_string()
    };
    Some(LaunchEvent {
        signature: notification.signature,
        slot: notification.slot,
        program_label,
        program: notification.program,
        logs: notification.logs,
        detected_unix_ms,
    })
}

/// Run the listen/reconnect loop; the caller spawns the returned future on
/// its async runtime (Tauri setup has no Tokio context). Runs until the app
/// shuts down. `config` is shared with the settings commands: the effective
/// websocket is rebuilt from it on EVERY connect attempt, so saving a new
/// API key applies without an app restart.
pub async fn spawn(
    config: std::sync::Arc<std::sync::Mutex<crate::config::Config>>,
    sink: PipelineHandle,
    status: tokio::sync::watch::Sender<ListenerStatus>,
) {
    {
        let program_ids: Vec<&str> = POOL_PROGRAMS.iter().map(|(id, _)| *id).collect();
        let mut attempt: u32 = 0;

        loop {
            let _ = status.send(ListenerStatus::Connecting);
            let ws_url = config
                .lock()
                .map(|c| c.effective_ws_url())
                .unwrap_or_default();
            let mut provider = match WsProvider::connect(&ws_url).await {
                Ok(provider) => provider,
                Err(error) => {
                    attempt += 1;
                    let secs = retry_secs(&error, attempt);
                    tracing::warn!(%error, attempt, secs, "connect failed");
                    let _ = status.send(ListenerStatus::Reconnecting {
                        attempt,
                        in_secs: secs,
                    });
                    sleep(Duration::from_secs(secs)).await;
                    continue;
                }
            };

            if let Err(error) = provider
                .subscribe_program_logs(&program_ids, "confirmed")
                .await
            {
                attempt += 1;
                let secs = backoff_secs(attempt);
                tracing::warn!(%error, attempt, "subscribe failed");
                let _ = status.send(ListenerStatus::Reconnecting {
                    attempt,
                    in_secs: secs,
                });
                sleep(Duration::from_secs(secs)).await;
                continue;
            }

            attempt = 0;
            tracing::info!(url = provider.url(), "subscribed to pool programs");

            loop {
                match provider.next_event().await {
                    Ok(notification) => {
                        if let Some(event) = to_launch_event(notification) {
                            let slot = event.slot;
                            let _ = status.send(ListenerStatus::Live { since_slot: slot });
                            if sink.submit(event).await.is_err() {
                                tracing::error!("pipeline closed; listener stopping");
                                let _ = status.send(ListenerStatus::Failed {
                                    reason: "internal queue closed".to_string(),
                                });
                                return;
                            }
                        }
                    }
                    Err(error) => {
                        attempt += 1;
                        let secs = backoff_secs(attempt);
                        tracing::warn!(%error, attempt, "stream error");
                        let _ = status.send(ListenerStatus::Reconnecting {
                            attempt,
                            in_secs: secs,
                        });
                        sleep(Duration::from_secs(secs)).await;
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_swaps_and_keeps_pool_creation() {
        let program = "675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8";
        let swap = LogNotification {
            signature: "sig".into(),
            slot: 1,
            program: program.into(),
            logs: vec!["Program log: Instruction: SwapBaseIn".into()],
            subscription_id: 0,
        };
        assert!(to_launch_event(swap).is_none());

        let creation = LogNotification {
            signature: "sig".into(),
            slot: 1,
            program: program.into(),
            logs: vec![
                "Program 675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8 invoke [1]".into(),
                "Program log: Instruction: Initialize2".into(),
            ],
            subscription_id: 0,
        };
        assert!(to_launch_event(creation).is_some());

        let reverted = LogNotification {
            signature: "sig".into(),
            slot: 1,
            program: program.into(),
            logs: vec![
                "Program log: Instruction: Initialize2".into(),
                "Program 675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8 failed: custom program error: 0x1".into(),
            ],
            subscription_id: 0,
        };
        assert!(to_launch_event(reverted).is_none());
    }

    #[test]
    fn create_suffix_does_not_match_longer_instruction_names() {
        // A LaunchLab-style aggregator CPI-ing into pump.fun creates token
        // accounts and logs "Instruction: CreateAtaWithCloseAuthority" —
        // that is an account-setup log on a swap tx, not a token launch.
        let pump = "6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P";
        let aggregator_tx = LogNotification {
            signature: "sig".into(),
            slot: 1,
            program: pump.into(),
            logs: vec![
                "Program log: Instruction: CreateAtaWithCloseAuthority".into(),
                "Program log: Instruction: SwapTobV3".into(),
            ],
            subscription_id: 0,
        };
        assert!(to_launch_event(aggregator_tx).is_none());

        let real_create = LogNotification {
            signature: "sig".into(),
            slot: 2,
            program: pump.into(),
            logs: vec![
                "Program 6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P invoke [1]".into(),
                "Program log: Instruction: Create".into(),
            ],
            subscription_id: 0,
        };
        assert!(to_launch_event(real_create).is_some());

        // Post-upgrade pump.fun: the launch instruction is CreateV2.
        // Without this marker the listener sees zero launches and the
        // graduation chain can never link (caught by the sniff example).
        let create_v2 = LogNotification {
            signature: "sig".into(),
            slot: 3,
            program: pump.into(),
            logs: vec![
                "Program 6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P invoke [1]".into(),
                "Program log: Instruction: CreateV2".into(),
            ],
            subscription_id: 0,
        };
        assert!(to_launch_event(create_v2).is_some());
    }

    #[test]
    fn moonshot_migration_is_a_launch_event_with_its_own_label() {
        // Moonshot tokens enter pump.fun custody through the Migrate
        // instruction, not Create/CreateV2. The listener must see them (the
        // token's whole life cycle — launch receipt, later graduation — is
        // otherwise invisible to us) and must label them as what they are:
        // a migration, not a fresh launch.
        let pump = "6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P";
        let migrate = LogNotification {
            signature: "sig".into(),
            slot: 4,
            program: pump.into(),
            logs: vec![
                "Program 6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P invoke [1]".into(),
                "Program log: Instruction: Migrate".into(),
            ],
            subscription_id: 0,
        };
        let event = to_launch_event(migrate).expect("migration is a launch event");
        assert_eq!(event.program, pump);
        assert!(event.program_label.contains("Moonshot"), "label says migration: {}", event.program_label);

        // A failed migration created no pool — same rule as every marker.
        let reverted = LogNotification {
            signature: "sig".into(),
            slot: 5,
            program: pump.into(),
            logs: vec![
                "Program log: Instruction: Migrate".into(),
                "Program 6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P failed: custom program error: 0x1".into(),
            ],
            subscription_id: 0,
        };
        assert!(to_launch_event(reverted).is_none());
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff_secs(0), 1);
        assert!((2..=5).contains(&backoff_secs(1))); // base 2 + 0..2s jitter
        assert!((8..=10).contains(&backoff_secs(3)));
        assert!(backoff_secs(100) <= 62); // capped at 60 + jitter
    }

    #[test]
    fn rate_limit_gets_long_cooldown() {
        use crate::provider::ProviderError;
        let limited = ProviderError::Protocol("transport error: HTTP error: 429 Too Many Requests".into());
        let plain = ProviderError::Protocol("connection refused".into());
        assert!(is_rate_limited(&limited));
        assert!(!is_rate_limited(&plain));
        assert_eq!(retry_secs(&limited, 50), RATE_LIMIT_COOLDOWN_SECS);
        assert!(retry_secs(&plain, 1) <= 62);
    }
}
