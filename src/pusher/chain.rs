use std::str::FromStr;
use std::time::Duration;
use tracing::{error, info, warn};

use alloy::network::EthereumWallet;
use alloy::primitives::{Address, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use reqwest::Url;

use super::logic::{plan_send, select_pushes, Fees, OnChain, SendPlan};
use crate::config::Pusher;
use crate::feed::{now_ms, FeedCoordinator};

/// The last transaction this process broadcast, kept so an unmined one can be replaced.
struct LastSent {
    nonce: u64,
    fees: Fees,
    gas_limit: u64,
    hash: B256,
    tokens: Vec<Address>,
    prices: Vec<U256>,
}

fn gwei(wei: u128) -> String {
    format!("{wei} wei ({:.6} gwei)", wei as f64 / 1e9)
}

sol! {
    #[sol(rpc)]
    interface IStagingMockOracle {
        function testModeEnabled(address) external view returns (bool);
        function manualPrices(address) external view returns (uint256);
        function updatedAt(address) external view returns (uint256);
        function setAssetPrices(address[] assets, uint256[] prices) external;
    }
}

pub async fn run(coord: FeedCoordinator, cfg: &'static Pusher) {
    let rpc_url = match std::env::var("MSO_PUSHER_RPC_URL") {
        Ok(u) => u,
        Err(_) => {
            error!("MSO_PUSHER_RPC_URL must be set when [pusher] is configured");
            return;
        }
    };
    let private_key = match std::env::var("MSO_PUSHER_PRIVATE_KEY") {
        Ok(k) => k,
        Err(_) => {
            error!("MSO_PUSHER_PRIVATE_KEY must be set when [pusher] is configured");
            return;
        }
    };

    let signer = match private_key.trim().parse::<PrivateKeySigner>() {
        Ok(s) => s,
        Err(e) => {
            error!("failed to parse MSO_PUSHER_PRIVATE_KEY: {e}");
            return;
        }
    };
    let wallet_addr = signer.address();
    let wallet = EthereumWallet::from(signer);

    let url = match rpc_url.parse::<Url>() {
        Ok(u) => u,
        Err(e) => {
            error!("invalid MSO_PUSHER_RPC_URL '{rpc_url}': {e}");
            return;
        }
    };

    let contract_addr = match Address::from_str(&cfg.contract) {
        Ok(a) => a,
        Err(e) => {
            error!("invalid pusher contract address '{}': {e}", cfg.contract);
            return;
        }
    };

    let low_balance_wei = cfg
        .low_balance_wei
        .trim()
        .parse::<U256>()
        .unwrap_or(U256::ZERO);

    // Re-read the pending nonce before every send instead of caching it locally.
    // The cached manager increments even when a send fails, so one failure (or a
    // transaction from another holder of this key) leaves every later push with a
    // gapped nonce, which RPCs reject outright for EIP-7702 delegated accounts.
    let provider = ProviderBuilder::new()
        .disable_recommended_fillers()
        .with_gas_estimation()
        .with_simple_nonce_management()
        .fetch_chain_id()
        .wallet(wallet)
        .connect_http(url);

    let oracle = IStagingMockOracle::new(contract_addr, &provider);
    info!(
        "Pusher started: wallet={wallet_addr}, contract={contract_addr}, tick={}s, deviation={}bps, heartbeat={}s",
        cfg.tick_secs, cfg.deviation_bps, cfg.heartbeat_secs
    );

    // Initial balance check
    match provider.get_balance(wallet_addr).await {
        Ok(bal) => {
            info!("Pusher wallet initial balance: {bal} wei");
            if bal < low_balance_wei {
                error!("Pusher wallet balance {bal} wei is below threshold {low_balance_wei} wei!");
            }
        }
        Err(e) => warn!("Failed to query initial pusher balance: {e}"),
    }

    let mut interval = tokio::time::interval(Duration::from_secs(cfg.tick_secs));
    // After a long receipt wait, do not fire the missed ticks back to back.
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_push_time: Option<u64> = None;
    let mut last_sent: Option<LastSent> = None;
    let receipt_timeout = Duration::from_secs(cfg.receipt_timeout_secs);
    let cap_max_fee = (cfg.max_fee_per_gas_gwei as u128).saturating_mul(1_000_000_000);

    loop {
        interval.tick().await;

        let now_s = (now_ms() / 1000) as u64;

        // 1. Read on-chain status for each asset in cfg.assets
        let mut onchain_assets: Vec<(Address, Option<f64>, OnChain)> = Vec::new();
        let mut any_enabled = false;

        for asset_cfg in &cfg.assets {
            let token_addr = match Address::from_str(&asset_cfg.token) {
                Ok(a) => a,
                Err(_) => continue,
            };

            let enabled = match oracle.testModeEnabled(token_addr).call().await {
                Ok(res) => res,
                Err(e) => {
                    error!("RPC error calling testModeEnabled for {}: {e}", asset_cfg.symbol);
                    continue;
                }
            };

            if enabled {
                any_enabled = true;
            }

            let price = match oracle.manualPrices(token_addr).call().await {
                Ok(p) => p,
                Err(e) => {
                    error!("RPC error calling manualPrices for {}: {e}", asset_cfg.symbol);
                    continue;
                }
            };

            let updated_at = match oracle.updatedAt(token_addr).call().await {
                Ok(t) => t.to::<u64>(),
                Err(e) => {
                    error!("RPC error calling updatedAt for {}: {e}", asset_cfg.symbol);
                    continue;
                }
            };

            // Read price from MSO feed
            let mso_price = if coord.is_stale(&asset_cfg.symbol, now_ms()) {
                None
            } else {
                coord.l1_cache.get(&asset_cfg.symbol).map(|e| e.price)
            };

            onchain_assets.push((
                token_addr,
                mso_price,
                OnChain {
                    enabled,
                    price,
                    updated_at,
                },
            ));
        }

        // Check heartbeat alert if some asset is enabled but no push for longer than heartbeat_secs
        if any_enabled {
            if let Some(last_push) = last_push_time {
                if now_s.saturating_sub(last_push) > cfg.heartbeat_secs {
                    error!(
                        "Pusher heartbeat alert: no successful push for {}s (> heartbeat {}s) with active assets!",
                        now_s.saturating_sub(last_push),
                        cfg.heartbeat_secs
                    );
                }
            }
        }

        // 2. Read ETH price from MSO feed
        let eth_price = if coord.is_stale(&cfg.eth_symbol, now_ms()) {
            None
        } else {
            coord.l1_cache.get(&cfg.eth_symbol).map(|e| e.price)
        };

        // 3. Select pushes
        let pushes = select_pushes(
            &onchain_assets,
            eth_price,
            now_s,
            cfg.deviation_bps,
            cfg.heartbeat_secs,
        );

        // Forget our last transaction only once it is known to be mined (latest nonce
        // moved past it) or gone from the node. An RPC error keeps it and skips the
        // tick, so a transient failure never stops a stuck tx from being replaced.
        // It is re-sent on its own (nothing due) only while it is next in line.
        let mut stuck_now = false;
        if let Some(last) = &last_sent {
            match provider.get_transaction_count(wallet_addr).latest().await {
                Ok(latest) if latest > last.nonce => last_sent = None,
                Ok(latest) if latest == last.nonce => {
                    match provider.get_transaction_by_hash(last.hash).await {
                        Ok(Some(_)) => stuck_now = true,
                        Ok(None) => last_sent = None,
                        Err(e) => {
                            warn!("Failed to look up last pusher tx: {e}");
                            continue;
                        }
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    warn!("Failed to read latest nonce: {e}");
                    continue;
                }
            }
        }

        let (tokens, prices): (Vec<Address>, Vec<U256>) = if pushes.is_empty() {
            match &last_sent {
                // Our tx is stuck and nothing is due: re-send what it carried.
                Some(last) if stuck_now => (last.tokens.clone(), last.prices.clone()),
                _ => continue,
            }
        } else {
            pushes.into_iter().unzip()
        };

        let latest = match provider.get_transaction_count(wallet_addr).latest().await {
            Ok(n) => n,
            Err(e) => {
                error!("Failed to read latest nonce: {e}");
                continue;
            }
        };
        let pending = match provider.get_transaction_count(wallet_addr).pending().await {
            Ok(n) => n,
            Err(e) => {
                error!("Failed to read pending nonce: {e}");
                continue;
            }
        };
        let estimate = match provider.estimate_eip1559_fees().await {
            Ok(e) => Fees {
                max_fee: e.max_fee_per_gas,
                priority_fee: e.max_priority_fee_per_gas,
            },
            Err(e) => {
                error!("Failed to estimate fees: {e}");
                continue;
            }
        };

        let prev = last_sent.as_ref().map(|l| (l.nonce, l.fees));
        let (nonce, fees, replaces) = match plan_send(prev, latest, pending, estimate, cap_max_fee)
        {
            SendPlan::Send {
                nonce,
                fees,
                replaces,
            } => (nonce, fees, replaces),
            SendPlan::CapExceeded { nonce, fees } => {
                error!(
                    "Pusher tx at nonce {nonce} is stuck at the fee cap: needs max_fee {} > cap {}; not sending",
                    gwei(fees.max_fee),
                    gwei(cap_max_fee)
                );
                continue;
            }
        };

        info!(
            "Pushing {} asset prices: tokens={:?}, prices={:?}, nonce={nonce}, max_fee={}, priority_fee={}",
            tokens.len(),
            tokens,
            prices,
            gwei(fees.max_fee),
            gwei(fees.priority_fee)
        );

        let call = oracle.setAssetPrices(tokens.clone(), prices.clone());
        let mut gas_limit = match call.estimate_gas().await {
            Ok(g) => g,
            Err(e) => {
                error!("Failed to estimate gas for setAssetPrices: {e}");
                continue;
            }
        };
        if replaces {
            // The replaced tx may have changed state the estimate now sees (e.g.
            // a storage slot already written), so never go below its gas limit.
            if let Some(old) = &last_sent {
                gas_limit = gas_limit.max(old.gas_limit);
            }
        }
        let call = call
            .gas(gas_limit)
            .nonce(nonce)
            .max_fee_per_gas(fees.max_fee)
            .max_priority_fee_per_gas(fees.priority_fee);

        let sent = match tokio::time::timeout(receipt_timeout, call.send()).await {
            Ok(r) => r,
            Err(_) => {
                error!("Timed out sending setAssetPrices at nonce {nonce}");
                continue;
            }
        };
        let pending_tx = match sent {
            Ok(p) => p,
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("replacement transaction underpriced") {
                    // Record the attempted fees so the next bump starts above them.
                    if let Some(last) = last_sent.as_mut() {
                        last.fees = fees;
                    }
                    error!("Replacement at nonce {nonce} underpriced, will bump further: {e}");
                } else if msg.contains("nonce too low") || msg.contains("already known") {
                    warn!("Push at nonce {nonce} not sent ({e}); the earlier tx is mined or known");
                } else {
                    error!("Failed to send setAssetPrices transaction: {e}");
                }
                continue;
            }
        };
        let tx_hash = *pending_tx.tx_hash();
        if replaces {
            if let Some(old) = &last_sent {
                info!(
                    "Replaced stuck push at nonce {nonce}: max_fee {} -> {}, priority_fee {} -> {}, old tx {:?} -> new tx {tx_hash:?}",
                    gwei(old.fees.max_fee),
                    gwei(fees.max_fee),
                    gwei(old.fees.priority_fee),
                    gwei(fees.priority_fee),
                    old.hash
                );
            }
        }
        last_sent = Some(LastSent {
            nonce,
            fees,
            gas_limit,
            hash: tx_hash,
            tokens: tokens.clone(),
            prices: prices.clone(),
        });

        match tokio::time::timeout(receipt_timeout, pending_tx.get_receipt()).await {
            Ok(Ok(receipt)) => {
                if receipt.status() {
                    info!(
                        "Pushed {} prices successfully: tx_hash={tx_hash:?}",
                        tokens.len()
                    );
                    last_push_time = Some(now_s);
                } else {
                    error!(
                        "Price push transaction reverted! tx_hash={tx_hash:?}, tokens={:?}, prices={:?}",
                        tokens, prices
                    );
                }
            }
            Ok(Err(e)) => {
                error!("Failed to confirm setAssetPrices transaction: {e}");
            }
            Err(_) => {
                error!(
                    "Timed out after {}s waiting for setAssetPrices receipt (nonce {nonce}); the next tick will replace it",
                    cfg.receipt_timeout_secs
                );
            }
        }

        // Check wallet balance after each push attempt
        match provider.get_balance(wallet_addr).await {
            Ok(bal) => {
                if bal < low_balance_wei {
                    error!(
                        "Pusher wallet balance {bal} wei is below threshold {low_balance_wei} wei! Please fund {wallet_addr}"
                    );
                }
            }
            Err(e) => warn!("Failed to query pusher balance: {e}"),
        }
    }
}
