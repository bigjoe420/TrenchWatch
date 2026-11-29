//! Fetch-and-assess glue: turns a raw [`LaunchEvent`] into a
//! [`LaunchAnalysis`] by pulling the few read-only facts the engine needs
//! (creation tx → mint → mint account + largest holders).
//!
//! All network access lives here (and in `provider`) — `risk` stays pure.

use serde_json::Value;

use crate::listener::LaunchEvent;
use crate::provider::ChainProvider;
use crate::risk::{self, AnalysisInput, HolderSnapshot, LaunchAnalysis, NotAssessed, PriorLaunch};

/// One analysis pass plus whether the provider still looks healthy
/// (persistent transport errors mean the next pass should reconnect first).
pub struct EnrichmentOutcome {
    pub analysis: LaunchAnalysis,
    pub provider_ok: bool,
}

/// Identify the token mint a pool-creation transaction concerns: the first
/// token balance that appears in `postTokenBalances` without a matching
/// `preTokenBalances` entry. Falls back to any non-WSOL mint the tx touched
/// in either direction — a graduation migration moves the token between the
/// bonding curve and the new pool vault inside the one tx, so the mint is
/// never "new" there.
/// The SPL wrapped-SOL mint. Pool creation always moves WSOL (rent, seed
/// liquidity), so it shows up as a "new" balance in the creation tx — it
/// is never the token being launched.
const WRAPPED_SOL_MINT: &str = "So11111111111111111111111111111111111111112";

fn balance_mints<'a>(transaction: &'a Value, key: &str) -> Vec<&'a str> {
    transaction
        .get("meta")
        .and_then(|meta| meta.get(key))
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.get("mint").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default()
}

fn extract_new_mint(transaction: &Value) -> Option<String> {
    let post_mints: Vec<&str> = balance_mints(transaction, "postTokenBalances");
    let pre_mints: Vec<&str> = balance_mints(transaction, "preTokenBalances");
    post_mints
        .iter()
        .copied()
        .find(|mint| !pre_mints.contains(mint) && **mint != *WRAPPED_SOL_MINT)
        .map(str::to_string)
}

/// Post-only mint first (a true launch); otherwise the first non-WSOL mint
/// the transaction touched — for migration txs that is the graduating token.
fn identify_token_mint(transaction: &Value) -> Option<String> {
    extract_new_mint(transaction).or_else(|| {
        let post = balance_mints(transaction, "postTokenBalances");
        let pre = balance_mints(transaction, "preTokenBalances");
        post.iter()
            .chain(pre.iter())
            .copied()
            .find(|mint| **mint != *WRAPPED_SOL_MINT)
            .map(str::to_string)
    })
}

/// Identify the wallet that paid for the creation tx (the deployer): the
/// account key the parsed tx marks as a signer. jsonParsed txs list keys as
/// objects (`{pubkey, signer: true}`); the plain-string fallback covers
/// other encodings, where the fee payer — always a signer — is first.
fn extract_signer(transaction: &Value) -> Option<String> {
    let keys = transaction
        .get("transaction")?
        .get("message")?
        .get("accountKeys")?
        .as_array()?;
    for key in keys {
        if key.get("signer").and_then(Value::as_bool).unwrap_or(false) {
            return key
                .get("pubkey")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
    }
    keys.first().and_then(Value::as_str).map(str::to_string)
}

pub async fn analyze_launch(
    provider: &mut impl ChainProvider,
    event: &LaunchEvent,
    now_unix_ms: u64,
    wallet_history: &(dyn Fn(&str) -> Vec<PriorLaunch> + Sync),
) -> EnrichmentOutcome {
    let context = risk::AnalysisContext {
        signature: &event.signature,
        slot: event.slot,
        observed_unix_ms: now_unix_ms,
    };

    let tx = match provider.get_parsed_transaction(&event.signature).await {
        Ok(tx) => tx,
        Err(error) => {
            tracing::warn!(%error, signature = %event.signature, "getTransaction failed");
            let analysis = risk::assess(
                None,
                &context,
                vec![NotAssessed {
                    signal: risk::SignalKind::HolderConcentration,
                    reason: format!("endpoint error while reading the creation transaction: {error}"),
                }],
            );
            return EnrichmentOutcome {
                analysis,
                provider_ok: false,
            };
        }
    };

    let Some(tx) = tx else {
        return EnrichmentOutcome {
            analysis: risk::assess(None, &context, vec![]),
            provider_ok: true,
        };
    };

    let signer = extract_signer(&tx);

    let Some(mint_address) = identify_token_mint(&tx) else {
        return EnrichmentOutcome {
            analysis: risk::assess(None, &context, vec![]),
            provider_ok: true,
        };
    };

    // An unreadable mint account (layout newer than the built-in parser,
    // account pruned, transient endpoint failure) downgrades the two
    // mint-dependent signals to not-assessed — it never discards the rest
    // of the analysis, and it is not a transport failure.
    let mint = match provider.get_mint(&mint_address).await {
        Ok(mint) => mint,
        Err(error) => {
            tracing::warn!(%error, %mint_address, "getAccountInfo(mint) unreadable; partial analysis");
            None
        }
    };

    let holders = provider
        .get_holders(&mint_address)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|holder| HolderSnapshot {
            address: holder.address,
            amount_raw: holder.amount_raw,
        })
        .collect::<Vec<_>>();

    // Local reputation: everything this wallet launched before, per our own
    // stored receipts — no third-party score involved.
    let history = signer.as_deref().map(wallet_history).unwrap_or_default();

    let input = AnalysisInput {
        mint_address,
        mint,
        holders,
        dev_wallet: signer,
    };
    EnrichmentOutcome {
        analysis: risk::assess_with_history(Some(&input), &context, &history, vec![]),
        provider_ok: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finds_mint_that_appears_post_only() {
        let tx = json!({
            "meta": {
                "preTokenBalances": [
                    { "mint": "SoMeOldMint111", "uiTokenAmount": {} }
                ],
                "postTokenBalances": [
                    { "mint": "SoMeOldMint111", "uiTokenAmount": {} },
                    { "mint": "NewMint111", "uiTokenAmount": {} }
                ]
            }
        });
        assert_eq!(extract_new_mint(&tx).as_deref(), Some("NewMint111"));
    }

    #[test]
    fn wrapped_sol_is_never_the_launched_mint() {
        // Pools are always seeded with WSOL; a creation tx where WSOL is the
        // only "new" balance has no discoverable token mint.
        let tx = json!({
            "meta": {
                "preTokenBalances": [],
                "postTokenBalances": [
                    { "mint": WRAPPED_SOL_MINT, "uiTokenAmount": {} }
                ]
            }
        });
        assert!(extract_new_mint(&tx).is_none());
    }

    #[test]
    fn no_mint_when_nothing_new() {
        let tx = json!({
            "meta": {
                "preTokenBalances": [{ "mint": "SameMint111", "uiTokenAmount": {} }],
                "postTokenBalances": [{ "mint": "SameMint111", "uiTokenAmount": {} }]
            }
        });
        assert!(extract_new_mint(&tx).is_none());
    }

    #[test]
    fn signer_is_the_flagged_key_in_parsed_form() {
        let tx = json!({
            "transaction": {
                "message": {
                    "accountKeys": [
                        { "pubkey": "DeployerWallet111", "signer": true, "writable": true },
                        { "pubkey": "LaunchpadProgram111", "signer": false, "writable": true },
                        { "pubkey": "MintAccount111", "signer": false, "writable": false }
                    ]
                }
            }
        });
        assert_eq!(extract_signer(&tx).as_deref(), Some("DeployerWallet111"));
    }

    #[test]
    fn signer_falls_back_to_first_key_in_string_form() {
        let tx = json!({
            "transaction": {
                "message": {
                    "accountKeys": ["DeployerWallet111", "Other111"]
                }
            }
        });
        assert_eq!(extract_signer(&tx).as_deref(), Some("DeployerWallet111"));
    }

    #[test]
    fn no_signer_without_transaction_body() {
        let tx = json!({ "meta": {} });
        assert!(extract_signer(&tx).is_none());
    }

    #[test]
    fn identify_prefers_the_mint_that_appears_post_only() {
        let tx = json!({
            "meta": {
                "preTokenBalances": [
                    { "mint": "SoMeOldMint111", "uiTokenAmount": {} }
                ],
                "postTokenBalances": [
                    { "mint": "SoMeOldMint111", "uiTokenAmount": {} },
                    { "mint": "NewMint111", "uiTokenAmount": {} }
                ]
            }
        });
        assert_eq!(identify_token_mint(&tx).as_deref(), Some("NewMint111"));
    }

    #[test]
    fn identify_finds_the_token_in_a_graduation_migration_tx() {
        // A PumpSwap pool creation that migrates an existing pump.fun token
        // moves the bonding curve's balance into the new pool vault inside
        // the one transaction: the mint shows up in BOTH pre and post
        // balances, so there is no "new" mint — but the pool's token is
        // still discoverable. Without this the graduation chain can never
        // link (pool side carries no mint).
        let token = "PumpToken111";
        let tx = json!({
            "meta": {
                "preTokenBalances": [
                    { "mint": WRAPPED_SOL_MINT, "uiTokenAmount": {} },
                    { "mint": token, "uiTokenAmount": {} }
                ],
                "postTokenBalances": [
                    { "mint": WRAPPED_SOL_MINT, "uiTokenAmount": {} },
                    { "mint": token, "uiTokenAmount": {} }
                ]
            }
        });
        assert_eq!(identify_token_mint(&tx).as_deref(), Some(token));
    }

    #[test]
    fn identify_returns_none_when_only_wsol_moves() {
        let tx = json!({
            "meta": {
                "preTokenBalances": [],
                "postTokenBalances": [
                    { "mint": WRAPPED_SOL_MINT, "uiTokenAmount": {} }
                ]
            }
        });
        assert!(identify_token_mint(&tx).is_none());
    }

    struct StubProvider {
        tx: Option<serde_json::Value>,
        mint_fails: bool,
    }

    #[async_trait::async_trait]
    impl crate::provider::ChainProvider for StubProvider {
        async fn next_event(&mut self) -> Result<crate::provider::LogNotification, crate::provider::ProviderError> {
            unimplemented!("analysis never reads the stream")
        }
        async fn subscribe_program_logs(
            &mut self,
            _programs: &[&str],
            _commitment: &str,
        ) -> Result<(), crate::provider::ProviderError> {
            Ok(())
        }
        async fn get_mint(
            &mut self,
            _mint: &str,
        ) -> Result<Option<crate::provider::MintAccount>, crate::provider::ProviderError> {
            if self.mint_fails {
                return Err(crate::provider::ProviderError::Protocol(
                    "mint account data is 395 bytes; expected at least 82 (SPL token layout)".into(),
                ));
            }
            unimplemented!("only the failure path is exercised")
        }
        async fn get_holders(
            &mut self,
            _mint: &str,
        ) -> Result<Vec<crate::provider::HolderAmount>, crate::provider::ProviderError> {
            Ok(vec![])
        }
        async fn get_parsed_transaction(
            &mut self,
            _signature: &str,
        ) -> Result<Option<serde_json::Value>, crate::provider::ProviderError> {
            Ok(self.tx.clone())
        }
    }

    #[tokio::test]
    async fn undecodable_mint_account_still_yields_a_partial_analysis() {
        // A Token-2022 mint the decoder cannot read (or any parse failure)
        // must degrade to a partial verdict: keep the mint address, the
        // deployer, and the wallet-history signal; say why the two
        // mint-dependent signals have no verdict. It is NOT a transport
        // failure — the socket stays healthy.
        let mut provider = StubProvider {
            mint_fails: true,
            tx: Some(json!({
                "transaction": { "message": { "accountKeys": [
                    { "pubkey": "DeployerWallet111", "signer": true }
                ] } },
                "meta": {
                    "preTokenBalances": [],
                    "postTokenBalances": [
                        { "mint": "NewMint111", "uiTokenAmount": {} }
                    ]
                }
            })),
        };
        let event = crate::listener::LaunchEvent {
            signature: "sig111".to_string(),
            slot: 7,
            program: crate::listener::PUMPFUN_PROGRAM.to_string(),
            program_label: "Pump.fun".to_string(),
            logs: vec![],
            detected_unix_ms: 1_700_000_000_000,
        };
        let outcome =
            analyze_launch(&mut provider, &event, 1_700_000_000_000, &|_| vec![]).await;
        assert!(outcome.provider_ok, "parse failure is not a broken socket");
        let analysis = outcome.analysis;
        assert_eq!(analysis.mint.as_deref(), Some("NewMint111"));
        assert_eq!(analysis.dev_wallet.as_deref(), Some("DeployerWallet111"));
        let skipped: Vec<crate::risk::SignalKind> =
            analysis.not_assessed.iter().map(|entry| entry.signal).collect();
        assert!(skipped.contains(&crate::risk::SignalKind::MintFreezeAuthority));
        assert!(skipped.contains(&crate::risk::SignalKind::HolderConcentration));
    }
}
