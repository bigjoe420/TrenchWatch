//! The risk engine: pure functions over fetched state (docs/ARCHITECTURE.md
//! §3). No network access, no ambient clock — every verdict is reproducible
//! from its receipts, and every signal that cannot be assessed says so
//! explicitly instead of pretending (no black-box scores, no silent gaps).

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::provider::MintAccount;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalKind {
    MintFreezeAuthority,
    LpBurnOrLock,
    DevFreshFunding,
    DevRepeatLauncher,
    HolderConcentration,
    ThinLiquidity,
}

impl SignalKind {
    pub fn field_guide_anchor(self) -> &'static str {
        match self {
            SignalKind::MintFreezeAuthority => "docs/FIELD_GUIDE.md#s1-mint--freeze-authority",
            SignalKind::LpBurnOrLock => "docs/FIELD_GUIDE.md#s2-lp-tokens-not-burned-or-locked",
            SignalKind::DevFreshFunding => {
                "docs/FIELD_GUIDE.md#s3-fresh-or-mixer-funded-dev-wallet"
            }
            SignalKind::DevRepeatLauncher => {
                "docs/FIELD_GUIDE.md#s4-dev-with-a-history-of-launches"
            }
            SignalKind::HolderConcentration => "docs/FIELD_GUIDE.md#s5-holder-concentration",
            SignalKind::ThinLiquidity => "docs/FIELD_GUIDE.md#s6-thin-liquidity",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Warn,
    Critical,
}

/// One signal's verdict with its full receipt. This is the only output the
/// engine produces — an aggregated score is *derived* from these, never
/// stored without them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskFlag {
    pub signal: SignalKind,
    pub severity: Severity,
    /// Plain language, readable by someone who has never used Solana.
    pub explanation: String,
    /// The on-chain data the explanation rests on.
    pub evidence: serde_json::Value,
    pub field_guide_ref: String,
    pub slot: u64,
    pub observed_unix_ms: u64,
}

/// Honest record of a signal we deliberately did not assess.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotAssessed {
    pub signal: SignalKind,
    pub reason: String,
}

/// Signals whose inputs need wallet-history or pool-state enrichment that
/// ships in the Helius phase — recorded so the UI can say *why* there is no
/// verdict rather than leaving a hole.
pub fn deferred_signals() -> Vec<NotAssessed> {
    vec![
        NotAssessed {
            signal: SignalKind::LpBurnOrLock,
            reason: "pool-state parsing ships with the enrichment phase — \
                     not yet verifiable from public-RPC data alone"
                .to_string(),
        },
        NotAssessed {
            signal: SignalKind::DevFreshFunding,
            reason: "dev-wallet funding history requires wallet-history \
                     enrichment — planned, not yet wired"
                .to_string(),
        },
        NotAssessed {
            signal: SignalKind::ThinLiquidity,
            reason: "pool balances require pool-state parsing — planned, not \
                     yet wired"
                .to_string(),
        },
    ]
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HolderSnapshot {
    pub address: String,
    pub amount_raw: u64,
}

/// Everything the live signals need, fetched once per launch. `mint` is the
/// decoded mint account when the built-in parser can read it; `None` means
/// the account exists (or existed) but uses a layout we cannot decode — the
/// mint-dependent signals then report not-assessed instead of going silent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalysisInput {
    pub mint_address: String,
    pub mint: Option<MintAccount>,
    pub holders: Vec<HolderSnapshot>,
    /// The signer that paid for the creation tx (the deployer), when the
    /// parsed tx identifies one. Drives the local reputation signal (S4).
    pub dev_wallet: Option<String>,
}

/// One previous launch attributed to a dev wallet — the local reputation
/// record. Derived from stored receipts, never from a third-party score.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PriorLaunch {
    pub signature: String,
    pub slot: u64,
    pub mint: Option<String>,
    pub worst_severity: Severity,
}

impl From<&LaunchAnalysis> for PriorLaunch {
    fn from(analysis: &LaunchAnalysis) -> Self {
        PriorLaunch {
            signature: analysis.signature.clone(),
            slot: analysis.slot,
            mint: analysis.mint.clone(),
            worst_severity: analysis.max_severity().unwrap_or(Severity::Info),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AnalysisContext<'a> {
    pub signature: &'a str,
    pub slot: u64,
    pub observed_unix_ms: u64,
}

/// Launchpads whose programs legitimately hold mint/freeze authority over
/// their tokens (bonding-curve custody). Authority held by a *launchpad
/// program* is a design property; authority held by a *wallet* is a risk.
pub const LAUNCHPAD_PROGRAMS: &[(&str, &str)] = &[
    ("6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P", "Pump.fun"),
    ("pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA", "PumpSwap"),
];

pub const TOP10_WARN_PCT: f64 = 50.0;
pub const TOP10_CRITICAL_PCT: f64 = 80.0;

fn launchpad_name(authority: &str) -> Option<&'static str> {
    LAUNCHPAD_PROGRAMS
        .iter()
        .find(|(program, _)| program == &authority)
        .map(|(_, name)| *name)
}

fn assess_authorities(input: &AnalysisInput, context: &AnalysisContext<'_>) -> Option<RiskFlag> {
    let Some(mint) = &input.mint else {
        return None; // enrich records the not_assessed reason
    };
    let mint_authority = mint.mint_authority.as_deref();
    let freeze_authority = mint.freeze_authority.as_deref();

    let mint_launchpad = mint_authority.and_then(launchpad_name);
    let freeze_launchpad = freeze_authority.and_then(launchpad_name);

    let (explanation, severity) = match (
        mint_authority,
        mint_launchpad,
        freeze_authority,
        freeze_launchpad,
    ) {
        (None, _, None, _) => return None, // both revoked — the good case
        (Some(_), Some(name), None, _) => (
            format!(
                "Mint authority is held by the {name} program, not a person. \
                 That is the standard custody model for {name} tokens: the program \
                 can mint per its rules, but no individual wallet can print supply. \
                 Freeze authority is revoked."
            ),
            Severity::Info,
        ),
        (None, _, Some(_), Some(name)) => (
            format!(
                "Freeze authority is held by the {name} program. The program can \
                 freeze token accounts until graduation; no individual wallet holds \
                 it. Mint authority is revoked."
            ),
            Severity::Info,
        ),
        (Some(_), Some(name), Some(_), Some(_)) => (
            format!(
                "Both authorities sit with the {name} program — standard launchpad \
                 custody, no individual wallet controls this token."
            ),
            Severity::Info,
        ),
        (Some(authority), None, None, _) => (
            format!(
                "Mint authority is NOT revoked — wallet {authority} can print an \
                 unlimited number of new tokens at any time, diluting every holder. \
                 Freeze authority is revoked."
            ),
            Severity::Critical,
        ),
        (None, _, Some(authority), None) => (
            format!(
                "Freeze authority is NOT revoked — wallet {authority} can freeze \
                 anyone's token accounts at will, blocking them from selling. Mint \
                 authority is revoked."
            ),
            Severity::Critical,
        ),
        (Some(_), _, Some(_), _) => (
            "Both mint AND freeze authorities are active wallets — the deployer can \
             print supply and freeze holders. This is the highest-risk authority \
             configuration."
                .to_string(),
            Severity::Critical,
        ),
    };

    Some(RiskFlag {
        signal: SignalKind::MintFreezeAuthority,
        severity,
        explanation,
        evidence: json!({
            "mint": input.mint_address,
            "mint_authority": mint_authority,
            "freeze_authority": freeze_authority,
            "launchpad_custody": mint_launchpad.or(freeze_launchpad),
            "supply_ui": mint.supply_raw as f64 / 10f64.powi(i32::from(mint.decimals)),
        }),
        field_guide_ref: SignalKind::MintFreezeAuthority
            .field_guide_anchor()
            .to_string(),
        slot: context.slot,
        observed_unix_ms: context.observed_unix_ms,
    })
}

fn assess_concentration(input: &AnalysisInput, context: &AnalysisContext<'_>) -> Option<RiskFlag> {
    let Some(mint) = &input.mint else {
        return None; // enrich records the not_assessed reason
    };
    if input.holders.is_empty() || mint.supply_raw == 0 {
        return None; // enrich records the not_assessed reason
    }
    let total: f64 = input
        .holders
        .iter()
        .map(|holder| holder.amount_raw as f64)
        .sum();
    let top10: f64 = input
        .holders
        .iter()
        .take(10)
        .map(|holder| holder.amount_raw as f64)
        .sum();
    let top10_pct = (top10 / mint.supply_raw as f64) * 100.0;
    let largest_pct = total.max(1.0) / mint.supply_raw as f64 * 100.0;

    if top10_pct <= TOP10_WARN_PCT {
        return None;
    }
    let severity = if top10_pct >= TOP10_CRITICAL_PCT {
        Severity::Critical
    } else {
        Severity::Warn
    };
    Some(RiskFlag {
        signal: SignalKind::HolderConcentration,
        severity,
        explanation: format!(
            "The {count} largest token accounts hold {top10_pct:.1}% of the total \
             supply. When a few wallets control most of a token, they can crash the \
             price by selling together. Note: this count can include the pool and \
             lockup accounts — check the holder list below before concluding.",
            count = input.holders.len().min(10),
        ),
        evidence: json!({
            "mint": input.mint_address,
            "top10_pct": top10_pct,
            "largest_account_pct_of_supply": largest_pct,
            "largest_accounts": input.holders.iter().take(10).map(|holder| json!({
                "address": holder.address,
                "pct_of_supply": holder.amount_raw as f64 / mint.supply_raw as f64 * 100.0,
            })).collect::<Vec<_>>(),
        }),
        field_guide_ref: SignalKind::HolderConcentration
            .field_guide_anchor()
            .to_string(),
        slot: context.slot,
        observed_unix_ms: context.observed_unix_ms,
    })
}

/// A token's move from its launchpad to a real DEX pool, as observed
/// on-chain. For a Pump.fun token this is the "graduation": the migration
/// transaction that burns the bonding curve and creates the PumpSwap pool —
/// which is why we can detect it with certainty (the PumpSwap pool creation
/// *is* the migration, same transaction, same mint).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Graduation {
    /// Signature of the migration/pool-creation transaction — the receipt.
    pub signature: String,
    pub slot: u64,
    /// Human label of the DEX the token graduated to (e.g. "PumpSwap").
    pub venue_label: String,
    pub detected_unix_ms: u64,
}

/// The engine's output for one launch: every flag we could assess, every
/// signal we could not (with reasons), and nothing else.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchAnalysis {
    pub signature: String,
    pub slot: u64,
    pub mint: Option<String>,
    pub flags: Vec<RiskFlag>,
    pub not_assessed: Vec<NotAssessed>,
    pub assessed_at_unix_ms: u64,
    /// The wallet that paid for the creation tx, when identified. Lets the UI
    /// and future analyses link a dev wallet's launches together.
    #[serde(default)]
    pub dev_wallet: Option<String>,
    /// Set once this token is seen graduating to a DEX pool. Stays `None`
    /// for launches that have not graduated (yet) while we were watching.
    /// `skip_serializing_if` keeps the canonical bytes of older records
    /// identical after this schema addition — the store's CRC verification
    /// (store.rs) depends on that stability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graduation: Option<Graduation>,
}

impl LaunchAnalysis {
    pub fn max_severity(&self) -> Option<Severity> {
        self.flags.iter().map(|flag| flag.severity).max()
    }

    /// One-line, plain-language summary for the table row and alerts.
    /// Never says "safe" — only what was and was not found.
    pub fn verdict_text(&self) -> String {
        if self.flags.is_empty() {
            let pending = self.not_assessed.len();
            return format!(
                "No risk flags found as of slot {} — not a guarantee of safety. \
                 {pending} signal(s) not yet assessed.",
                self.slot
            );
        }
        let criticals = self
            .flags
            .iter()
            .filter(|flag| flag.severity == Severity::Critical)
            .count();
        let warnings = self
            .flags
            .iter()
            .filter(|flag| flag.severity == Severity::Warn)
            .count();
        let infos = self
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
            parts.push(format!("{infos} info"));
        }
        format!(
            "{} raised as of slot {} — open the evidence for details.",
            parts.join(", "),
            self.slot
        )
    }
}

/// Local reputation check: what does this tool's own record of the wallet's
/// previous launches say? Derived from stored receipts only — no third-party
/// score is consulted.
fn assess_dev_history(
    wallet: &str,
    history: &[PriorLaunch],
    context: &AnalysisContext<'_>,
) -> Option<RiskFlag> {
    let prior_criticals = history
        .iter()
        .filter(|prior| prior.worst_severity == Severity::Critical)
        .count();
    let (severity, explanation) = if prior_criticals > 0 {
        (
            Severity::Warn,
            format!(
                "Wallet {wallet} has launched {count} token(s) before in this \
                 tool's records, and {prior_criticals} of them raised critical \
                 flags. A pattern of flagged launches is riskier than any single \
                 launch suggests — treat the deployer's history as part of this \
                 token's risk.",
                count = history.len(),
            ),
        )
    } else {
        (
            Severity::Info,
            format!(
                "Wallet {wallet} has launched {count} token(s) before in this tool's \
                 records; none were flagged critical. Known history is not proof \
                 of good intent, but there is no repeat-offender pattern here.",
                count = history.len(),
            ),
        )
    };
    Some(RiskFlag {
        signal: SignalKind::DevRepeatLauncher,
        severity,
        explanation,
        evidence: json!({
            "wallet": wallet,
            "prior_launches": history,
        }),
        field_guide_ref: SignalKind::DevRepeatLauncher
            .field_guide_anchor()
            .to_string(),
        slot: context.slot,
        observed_unix_ms: context.observed_unix_ms,
    })
}

/// Assess everything that can be assessed from `input` plus the wallet's
/// local launch history. Signals whose data is missing here are expected to
/// arrive already-present in `extra_not_assessed` (the deferred-signals
/// list) or are added here.
pub fn assess_with_history(
    input: Option<&AnalysisInput>,
    context: &AnalysisContext<'_>,
    history: &[PriorLaunch],
    extra_not_assessed: Vec<NotAssessed>,
) -> LaunchAnalysis {
    let mut flags = Vec::new();
    let mut not_assessed = deferred_signals();

    match input {
        Some(input) => {
            match &input.mint {
                Some(_) => {
                    if let Some(flag) = assess_authorities(input, context) {
                        flags.push(flag);
                    }
                    if input.holders.is_empty() {
                        not_assessed.push(NotAssessed {
                            signal: SignalKind::HolderConcentration,
                            reason: "endpoint returned no token accounts for this mint"
                                .to_string(),
                        });
                    } else if let Some(flag) = assess_concentration(input, context) {
                        flags.push(flag);
                    }
                }
                None => {
                    // The mint account could not be decoded (layout newer
                    // than the built-in parser, or the account is gone): say
                    // exactly that instead of pretending to have assessed.
                    not_assessed.push(NotAssessed {
                        signal: SignalKind::MintFreezeAuthority,
                        reason: "mint account could not be decoded — mint and \
                                 freeze authorities unknown"
                            .to_string(),
                    });
                    not_assessed.push(NotAssessed {
                        signal: SignalKind::HolderConcentration,
                        reason: "mint supply undecodable, so holder \
                                 concentration cannot be computed"
                            .to_string(),
                    });
                }
            }
        }
        None => {
            not_assessed.push(NotAssessed {
                signal: SignalKind::MintFreezeAuthority,
                reason: "could not identify the token mint from the creation \
                        transaction (tx may be pruned or parsing failed)"
                    .to_string(),
            });
            not_assessed.push(NotAssessed {
                signal: SignalKind::HolderConcentration,
                reason: "mint unknown, so holder distribution could not be fetched".to_string(),
            });
        }
    }

    // S4 is live: the wallet's prior launches come from our own store.
    not_assessed.retain(|entry| entry.signal != SignalKind::DevRepeatLauncher);
    match input.and_then(|input| input.dev_wallet.as_deref()) {
        None => not_assessed.push(NotAssessed {
            signal: SignalKind::DevRepeatLauncher,
            reason: "creation tx did not identify a signer wallet — launch \
                     history cannot be attached"
                .to_string(),
        }),
        Some(_wallet) if history.is_empty() => not_assessed.push(NotAssessed {
            signal: SignalKind::DevRepeatLauncher,
            reason: "first-seen wallet — no local launch history for it yet".to_string(),
        }),
        Some(wallet) => {
            if let Some(flag) = assess_dev_history(wallet, history, context) {
                flags.push(flag);
            }
        }
    }

    not_assessed.extend(extra_not_assessed);
    // One entry per signal: a caller-supplied reason is more specific than
    // the generic ones pushed above, so it wins on collision.
    let mut deduped: Vec<NotAssessed> = Vec::with_capacity(not_assessed.len());
    for entry in not_assessed {
        deduped.retain(|kept| kept.signal != entry.signal);
        deduped.push(entry);
    }
    let not_assessed = deduped;

    LaunchAnalysis {
        signature: context.signature.to_string(),
        slot: context.slot,
        mint: input.map(|input| input.mint_address.clone()),
        flags,
        not_assessed,
        assessed_at_unix_ms: context.observed_unix_ms,
        dev_wallet: input.and_then(|input| input.dev_wallet.clone()),
        graduation: None,
    }
}

/// Convenience wrapper for callers without wallet history (e.g. one-shot
/// CLI analysis): treats every wallet as first-seen.
pub fn assess(
    input: Option<&AnalysisInput>,
    context: &AnalysisContext<'_>,
    extra_not_assessed: Vec<NotAssessed>,
) -> LaunchAnalysis {
    assess_with_history(input, context, &[], extra_not_assessed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mint_with(mint_authority: Option<&str>, freeze_authority: Option<&str>) -> MintAccount {
        MintAccount {
            supply_raw: 1_000_000_000_000,
            decimals: 6,
            mint_authority: mint_authority.map(str::to_string),
            freeze_authority: freeze_authority.map(str::to_string),
        }
    }

    fn context() -> AnalysisContext<'static> {
        AnalysisContext {
            signature: "testsig",
            slot: 100,
            observed_unix_ms: 1_700_000_000_000,
        }
    }

    fn input(mint: MintAccount, holders: Vec<HolderSnapshot>) -> AnalysisInput {
        AnalysisInput {
            mint_address: "mint111".to_string(),
            mint: Some(mint),
            holders,
            dev_wallet: None,
        }
    }

    fn input_from_wallet(mint: MintAccount, wallet: &str) -> AnalysisInput {
        AnalysisInput {
            dev_wallet: Some(wallet.to_string()),
            ..input(mint, vec![holder(10)])
        }
    }

    fn prior(worst_severity: Severity) -> PriorLaunch {
        PriorLaunch {
            signature: "priorsig".to_string(),
            slot: 99,
            mint: Some("priormint".to_string()),
            worst_severity,
        }
    }

    fn holder(amount: u64) -> HolderSnapshot {
        HolderSnapshot {
            address: "holder111".to_string(),
            amount_raw: amount,
        }
    }

    #[test]
    fn revoked_authorities_raise_no_flag() {
        let input = input(mint_with(None, None), vec![holder(10)]);
        let analysis = assess(Some(&input), &context(), vec![]);
        assert!(analysis
            .flags
            .iter()
            .all(|flag| flag.signal != SignalKind::MintFreezeAuthority));
        assert!(analysis.verdict_text().contains("No risk flags found"));
    }

    #[test]
    fn wallet_mint_authority_is_critical_with_receipt() {
        let input = input(mint_with(Some("BadWallet111"), None), vec![holder(10)]);
        let analysis = assess(Some(&input), &context(), vec![]);
        let flag = analysis
            .flags
            .iter()
            .find(|flag| flag.signal == SignalKind::MintFreezeAuthority)
            .expect("authority flag");
        assert_eq!(flag.severity, Severity::Critical);
        assert!(flag.explanation.contains("BadWallet111"));
        assert_eq!(
            flag.evidence["mint_authority"],
            serde_json::json!("BadWallet111")
        );
        assert!(flag.field_guide_ref.contains("FIELD_GUIDE"));
    }

    #[test]
    fn launchpad_custody_is_info_not_critical() {
        let input = input(
            mint_with(Some("6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P"), None),
            vec![holder(10)],
        );
        let analysis = assess(Some(&input), &context(), vec![]);
        let flag = analysis
            .flags
            .iter()
            .find(|flag| flag.signal == SignalKind::MintFreezeAuthority)
            .expect("authority flag");
        assert_eq!(flag.severity, Severity::Info);
        assert!(flag.explanation.contains("Pump.fun"));
    }

    #[test]
    fn concentrated_supply_raises_warn_and_critical() {
        // 70% across the top 10 -> Warn band (50-80%).
        let warn_holders: Vec<HolderSnapshot> = (0..10)
            .map(|index| HolderSnapshot {
                address: format!("holder{index}"),
                amount_raw: 70_000_000_000, // 7% each -> 70%
            })
            .collect();
        let analysis = assess(
            Some(&input(mint_with(None, None), warn_holders)),
            &context(),
            vec![],
        );
        let flag = analysis
            .flags
            .iter()
            .find(|flag| flag.signal == SignalKind::HolderConcentration)
            .expect("warn concentration flag");
        assert_eq!(flag.severity, Severity::Warn);
        assert!(flag.explanation.contains("70.0%"));
        assert_eq!(flag.evidence["top10_pct"], serde_json::json!(70.0));

        // 90% across the top 10 -> Critical band (>= 80%).
        let critical_holders: Vec<HolderSnapshot> = (0..10)
            .map(|index| HolderSnapshot {
                address: format!("holder{index}"),
                amount_raw: 90_000_000_000, // 9% each -> 90%
            })
            .collect();
        let analysis = assess(
            Some(&input(mint_with(None, None), critical_holders)),
            &context(),
            vec![],
        );
        let flag = analysis
            .flags
            .iter()
            .find(|flag| flag.signal == SignalKind::HolderConcentration)
            .expect("critical concentration flag");
        assert_eq!(flag.severity, Severity::Critical);
    }

    #[test]
    fn dispersed_supply_raises_no_flag() {
        let holders: Vec<HolderSnapshot> = (0..20)
            .map(|index| HolderSnapshot {
                address: format!("holder{index}"),
                amount_raw: 1_000_000_000, // 0.1% each
            })
            .collect();
        let input = input(mint_with(None, None), holders);
        let analysis = assess(Some(&input), &context(), vec![]);
        assert!(analysis
            .flags
            .iter()
            .all(|flag| flag.signal != SignalKind::HolderConcentration));
    }

    #[test]
    fn missing_input_reports_not_assessed_not_silence() {
        let analysis = assess(None, &context(), vec![]);
        assert!(analysis.flags.is_empty());
        let reasons: Vec<SignalKind> = analysis.not_assessed.iter().map(|n| n.signal).collect();
        assert!(reasons.contains(&SignalKind::MintFreezeAuthority));
        assert!(reasons.contains(&SignalKind::HolderConcentration));
        // deferred signals are recorded too, with reasons
        assert!(reasons.contains(&SignalKind::LpBurnOrLock));
        assert!(reasons.contains(&SignalKind::DevFreshFunding));
        assert!(reasons.contains(&SignalKind::DevRepeatLauncher));
        assert!(reasons.contains(&SignalKind::ThinLiquidity));
        assert!(analysis.verdict_text().contains("not yet assessed"));
    }

    #[test]
    fn verdict_text_never_claims_safe() {
        let input = input(mint_with(None, None), vec![holder(10)]);
        let analysis = assess(Some(&input), &context(), vec![]);
        let text = analysis.verdict_text();
        assert!(
            !text.to_lowercase().contains("safe")
                || text.to_lowercase().contains("not a guarantee")
        );
    }

    #[test]
    fn repeat_wallet_with_flagged_history_warns() {
        let input = input_from_wallet(mint_with(None, None), "RepeatDev111");
        let history = vec![prior(Severity::Critical), prior(Severity::Info)];
        let analysis = assess_with_history(Some(&input), &context(), &history, vec![]);
        let flag = analysis
            .flags
            .iter()
            .find(|flag| flag.signal == SignalKind::DevRepeatLauncher)
            .expect("dev history flag");
        assert_eq!(flag.severity, Severity::Warn);
        assert!(flag.explanation.contains("RepeatDev111"));
        assert_eq!(flag.evidence["wallet"], serde_json::json!("RepeatDev111"));
        assert_eq!(
            flag.evidence["prior_launches"].as_array().map(Vec::len),
            Some(2)
        );
        // an assessed signal must not also sit in the not-assessed list
        assert!(analysis
            .not_assessed
            .iter()
            .all(|entry| entry.signal != SignalKind::DevRepeatLauncher));
        assert_eq!(analysis.dev_wallet.as_deref(), Some("RepeatDev111"));
    }

    #[test]
    fn clean_history_is_info_not_silence() {
        let input = input_from_wallet(mint_with(None, None), "KnownDev111");
        let history = vec![prior(Severity::Warn), prior(Severity::Info)];
        let analysis = assess_with_history(Some(&input), &context(), &history, vec![]);
        let flag = analysis
            .flags
            .iter()
            .find(|flag| flag.signal == SignalKind::DevRepeatLauncher)
            .expect("dev history flag");
        assert_eq!(flag.severity, Severity::Info);
        assert!(flag.explanation.contains("not proof of good intent"));
    }

    #[test]
    fn first_seen_wallet_reports_not_assessed() {
        let input = input_from_wallet(mint_with(None, None), "NewDev111");
        let analysis = assess_with_history(Some(&input), &context(), &[], vec![]);
        assert!(analysis
            .flags
            .iter()
            .all(|flag| flag.signal != SignalKind::DevRepeatLauncher));
        let entry = analysis
            .not_assessed
            .iter()
            .find(|entry| entry.signal == SignalKind::DevRepeatLauncher)
            .expect("first-seen not-assessed entry");
        assert!(entry.reason.contains("first-seen"));
    }

    #[test]
    fn undecodable_mint_still_assesses_wallet_history_and_keeps_receipts() {
        // The mint account exists on-chain but uses a layout we cannot
        // decode (e.g. Token-2022 extensions on an exotic program): the two
        // mint-dependent signals must say so explicitly while everything
        // else — mint address, deployer, wallet reputation — still lands.
        let input = AnalysisInput {
            mint_address: "mint111".to_string(),
            mint: None,
            holders: vec![holder(10)],
            dev_wallet: Some("RepeatDev111".to_string()),
        };
        let history = vec![prior(Severity::Critical)];
        let analysis = assess_with_history(Some(&input), &context(), &history, vec![]);
        let skipped: Vec<SignalKind> = analysis.not_assessed.iter().map(|n| n.signal).collect();
        assert!(skipped.contains(&SignalKind::MintFreezeAuthority));
        assert!(skipped.contains(&SignalKind::HolderConcentration));
        let flag = analysis
            .flags
            .iter()
            .find(|flag| flag.signal == SignalKind::DevRepeatLauncher)
            .expect("dev history flag");
        assert_eq!(flag.severity, Severity::Warn);
        assert_eq!(analysis.mint.as_deref(), Some("mint111"));
        assert_eq!(analysis.dev_wallet.as_deref(), Some("RepeatDev111"));
    }
}
