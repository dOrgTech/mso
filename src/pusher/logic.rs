use alloy::primitives::{utils::parse_ether, Address, U256};

/// Converts asset USD price and ETH USD price to asset/ETH ratio in 1e18 wei.
/// Returns None if inputs are non-finite or <= 0, or if parsing fails.
pub fn to_eth_wei(asset_usd: f64, eth_usd: f64) -> Option<U256> {
    if !asset_usd.is_finite() || asset_usd <= 0.0 || !eth_usd.is_finite() || eth_usd <= 0.0 {
        return None;
    }
    let ratio = asset_usd / eth_usd;
    if !ratio.is_finite() || ratio <= 0.0 {
        return None;
    }
    parse_ether(&format!("{:.18}", ratio)).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OnChain {
    pub enabled: bool,
    pub price: U256,
    pub updated_at: u64,
}

/// Checks if an asset price push is due based on on-chain status, deviation, and heartbeat.
pub fn is_due(
    on: &OnChain,
    new_price: U256,
    now_secs: u64,
    deviation_bps: u64,
    heartbeat_secs: u64,
) -> bool {
    if on.price == U256::ZERO {
        return true;
    }
    let diff = if new_price > on.price {
        new_price - on.price
    } else {
        on.price - new_price
    };
    if diff * U256::from(10_000) >= on.price * U256::from(deviation_bps) {
        return true;
    }
    if now_secs.saturating_sub(on.updated_at) >= heartbeat_secs {
        return true;
    }
    false
}

/// Selects assets due for pushing.
/// Skips assets if disabled, stale (price is None), or if ETH price is missing/stale.
pub fn select_pushes(
    assets: &[(Address, Option<f64>, OnChain)],
    eth_usd: Option<f64>,
    now_secs: u64,
    deviation_bps: u64,
    heartbeat_secs: u64,
) -> Vec<(Address, U256)> {
    let eth = match eth_usd {
        Some(e) => e,
        None => return Vec::new(),
    };
    let mut due = Vec::new();
    for (token, price_opt, on) in assets {
        if !on.enabled {
            continue;
        }
        let price = match price_opt {
            Some(p) => *p,
            None => continue,
        };
        let new_wei = match to_eth_wei(price, eth) {
            Some(w) => w,
            None => continue,
        };
        if is_due(on, new_wei, now_secs, deviation_bps, heartbeat_secs) {
            due.push((*token, new_wei));
        }
    }
    due
}

/// EIP-1559 fee pair in wei.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fees {
    pub max_fee: u128,
    pub priority_fee: u128,
}

/// Outcome of [`plan_send`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendPlan {
    /// Send with this nonce and these fees. `replaces` is true when the send
    /// replaces our own unmined transaction at the same nonce.
    Send {
        nonce: u64,
        fees: Fees,
        replaces: bool,
    },
    /// The fees needed exceed the configured cap: send nothing.
    CapExceeded { nonce: u64, fees: Fees },
}

/// `prev * 120 / 100 + 1`, saturating. Always at least a 10% bump (geth's minimum).
fn bump(prev: u128) -> u128 {
    (prev.saturating_mul(120) / 100).saturating_add(1)
}

/// Picks nonce and fees for a push.
///
/// `last_sent` is the nonce and fees of the last transaction this process sent;
/// `latest` and `pending` are the wallet's transaction counts at those block tags.
/// Only our own unmined transaction (`last_sent.nonce == latest`) is replaced. In
/// every other case the pending count is used, so a transaction sent by another
/// holder of the key is never replaced. `cap_max_fee` bounds `max_fee`.
pub fn plan_send(
    last_sent: Option<(u64, Fees)>,
    latest: u64,
    pending: u64,
    estimate: Fees,
    cap_max_fee: u128,
) -> SendPlan {
    let (nonce, fees, replaces) = match last_sent {
        Some((n, prev)) if n == latest => {
            let priority_fee = estimate.priority_fee.max(bump(prev.priority_fee));
            let max_fee = estimate.max_fee.max(bump(prev.max_fee)).max(priority_fee);
            (
                latest,
                Fees {
                    max_fee,
                    priority_fee,
                },
                true,
            )
        }
        _ => (pending, estimate, false),
    };
    if fees.max_fee > cap_max_fee {
        SendPlan::CapExceeded { nonce, fees }
    } else {
        SendPlan::Send {
            nonce,
            fees,
            replaces,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::str::FromStr;

    #[test]
    fn to_eth_wei_converts() {
        // (100_000.0, 2_500.0) -> 40e18
        let wbtc = to_eth_wei(100_000.0, 2_500.0).expect("conversion succeeds");
        assert_eq!(wbtc, U256::from(40) * U256::from(10).pow(U256::from(18)));

        // (1.0, 2_500.0) -> 4e14
        let usdt = to_eth_wei(1.0, 2_500.0).expect("conversion succeeds");
        assert_eq!(usdt, U256::from(400_000_000_000_000u64));
    }

    #[test]
    fn to_eth_wei_rejects_bad_inputs() {
        assert_eq!(to_eth_wei(100.0, 0.0), None);
        assert_eq!(to_eth_wei(100.0, -1.0), None);
        assert_eq!(to_eth_wei(100.0, f64::NAN), None);
        assert_eq!(to_eth_wei(100.0, f64::INFINITY), None);
        assert_eq!(to_eth_wei(0.0, 2500.0), None);
        assert_eq!(to_eth_wei(-10.0, 2500.0), None);
        assert_eq!(to_eth_wei(f64::NAN, 2500.0), None);
        assert_eq!(to_eth_wei(f64::INFINITY, 2500.0), None);
    }

    #[test]
    fn is_due_on_deviation() {
        let one_ether = U256::from(10).pow(U256::from(18));
        let on = OnChain {
            enabled: true,
            price: one_ether,
            updated_at: 1000,
        };
        // 50 bps = 0.5%
        // new = 1.005e18 -> diff = 0.005e18 -> exactly 50 bps -> true
        let price_50bps = one_ether + (one_ether * U256::from(50) / U256::from(10_000));
        assert!(is_due(&on, price_50bps, 1010, 50, 300));

        // new = 1.004e18 -> 40 bps -> false
        let price_40bps = one_ether + (one_ether * U256::from(40) / U256::from(10_000));
        assert!(!is_due(&on, price_40bps, 1010, 50, 300));
    }

    #[test]
    fn is_due_on_heartbeat() {
        let one_ether = U256::from(10).pow(U256::from(18));
        let on = OnChain {
            enabled: true,
            price: one_ether,
            updated_at: 1000,
        };
        // same price, now - updated_at == 300 -> true
        assert!(is_due(&on, one_ether, 1300, 50, 300));
        // same price, now - updated_at == 299 -> false
        assert!(!is_due(&on, one_ether, 1299, 50, 300));
    }

    #[test]
    fn is_due_when_never_pushed() {
        let on = OnChain {
            enabled: true,
            price: U256::ZERO,
            updated_at: 0,
        };
        assert!(is_due(&on, U256::from(1000), 100, 50, 300));
    }

    #[test]
    fn select_pushes_skips_all_when_eth_stale() {
        let addr = Address::from_str("0x29f2D40B0605204364af54EC677bD022dA425d03").unwrap();
        let on = OnChain {
            enabled: true,
            price: U256::ZERO,
            updated_at: 0,
        };
        let assets = vec![(addr, Some(100_000.0), on)];
        let res = select_pushes(&assets, None, 100, 50, 300);
        assert!(res.is_empty());
    }

    #[test]
    fn select_pushes_skips_disabled_assets() {
        let addr = Address::from_str("0x29f2D40B0605204364af54EC677bD022dA425d03").unwrap();
        let on = OnChain {
            enabled: false,
            price: U256::ZERO,
            updated_at: 0,
        };
        let assets = vec![(addr, Some(100_000.0), on)];
        let res = select_pushes(&assets, Some(2500.0), 100, 50, 300);
        assert!(res.is_empty());
    }

    #[test]
    fn select_pushes_skips_stale_asset() {
        let addr1 = Address::from_str("0x29f2D40B0605204364af54EC677bD022dA425d03").unwrap();
        let addr2 = Address::from_str("0xf8Fb3713D459D7C1018BD0A49D19b4C44290EBE5").unwrap();
        let on1 = OnChain {
            enabled: true,
            price: U256::ZERO,
            updated_at: 0,
        };
        let on2 = OnChain {
            enabled: true,
            price: U256::ZERO,
            updated_at: 0,
        };
        let assets = vec![(addr1, None, on1), (addr2, Some(20.0), on2)];
        let res = select_pushes(&assets, Some(2500.0), 100, 50, 300);
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].0, addr2);
    }

    #[test]
    fn pusher_config_validates() {
        // Good section
        let valid_toml = r#"
        [[assets]]
        symbol = "ETH/USD"
        source = "fixed"
        id = "2500"

        [[assets]]
        symbol = "BTC/USD"
        source = "fixed"
        id = "100000"

        [pusher]
        contract = "0x0000000000000000000000000000000000000001"
        eth_symbol = "ETH/USD"
        tick_secs = 10
        deviation_bps = 50
        heartbeat_secs = 300
        low_balance_wei = "50000000000000000"
        assets = [
          { symbol = "BTC/USD", token = "0x29f2D40B0605204364af54EC677bD022dA425d03" }
        ]
        "#;
        assert!(Config::parse(valid_toml).is_ok());

        // Bad contract address
        let bad_contract = valid_toml.replace(
            "contract = \"0x0000000000000000000000000000000000000001\"",
            "contract = \"0xinvalid\"",
        );
        assert!(Config::parse(&bad_contract).is_err());

        // Unknown eth symbol
        let bad_eth_symbol = valid_toml.replace("eth_symbol = \"ETH/USD\"", "eth_symbol = \"UNKNOWN/USD\"");
        assert!(Config::parse(&bad_eth_symbol).is_err());

        // Unknown asset symbol
        let bad_asset_symbol = valid_toml.replace("symbol = \"BTC/USD\", token", "symbol = \"UNKNOWN/USD\", token");
        assert!(Config::parse(&bad_asset_symbol).is_err());

        // Heartbeat 0
        let bad_heartbeat = valid_toml.replace("heartbeat_secs = 300", "heartbeat_secs = 0");
        assert!(Config::parse(&bad_heartbeat).is_err());

        // Deviation > 10000
        let bad_deviation = valid_toml.replace("deviation_bps = 50", "deviation_bps = 10001");
        assert!(Config::parse(&bad_deviation).is_err());
    }

    const GWEI: u128 = 1_000_000_000;
    const CAP: u128 = 50 * GWEI;

    fn fees(max_fee: u128, priority_fee: u128) -> Fees {
        Fees {
            max_fee,
            priority_fee,
        }
    }

    #[test]
    fn plan_replaces_own_unmined_tx_with_bump() {
        let prev = fees(10 * GWEI, 2 * GWEI);
        let est = fees(5 * GWEI, GWEI);
        match plan_send(Some((7, prev)), 7, 8, est, CAP) {
            SendPlan::Send {
                nonce,
                fees: f,
                replaces,
            } => {
                assert_eq!(nonce, 7);
                assert!(replaces);
                assert!(f.max_fee * 100 >= prev.max_fee * 110);
                assert!(f.priority_fee * 100 >= prev.priority_fee * 110);
                assert!(f.max_fee >= f.priority_fee);
            }
            other => panic!("unexpected plan {other:?}"),
        }
    }

    #[test]
    fn plan_bump_never_below_estimate() {
        let prev = fees(10 * GWEI, 2 * GWEI);
        let est = fees(30 * GWEI, 5 * GWEI);
        assert_eq!(
            plan_send(Some((7, prev)), 7, 8, est, CAP),
            SendPlan::Send {
                nonce: 7,
                fees: est,
                replaces: true
            }
        );
    }

    #[test]
    fn plan_tiny_fees_still_bump() {
        // 1 wei: 1 * 120 / 100 + 1 = 2, still strictly higher.
        let plan = plan_send(Some((3, fees(1, 1))), 3, 4, fees(0, 0), CAP);
        assert_eq!(
            plan,
            SendPlan::Send {
                nonce: 3,
                fees: fees(2, 2),
                replaces: true
            }
        );
    }

    #[test]
    fn plan_keeps_max_fee_above_priority() {
        let plan = plan_send(
            Some((3, fees(GWEI, GWEI))),
            3,
            4,
            fees(GWEI, 40 * GWEI),
            CAP,
        );
        match plan {
            SendPlan::Send { fees: f, .. } => assert!(f.max_fee >= f.priority_fee),
            other => panic!("unexpected plan {other:?}"),
        }
    }

    #[test]
    fn plan_nothing_of_ours_pending_uses_pending_nonce_and_estimate() {
        let est = fees(8 * GWEI, GWEI);
        // First send of the process.
        assert_eq!(
            plan_send(None, 5, 5, est, CAP),
            SendPlan::Send {
                nonce: 5,
                fees: est,
                replaces: false
            }
        );
        // Our last tx was mined (latest advanced past its nonce).
        assert_eq!(
            plan_send(Some((4, fees(20 * GWEI, 2 * GWEI))), 5, 5, est, CAP),
            SendPlan::Send {
                nonce: 5,
                fees: est,
                replaces: false
            }
        );
    }

    #[test]
    fn plan_never_takes_foreign_pending_nonce() {
        // Another sender holds nonce 5 (latest = 5, pending = 6); our last tx was nonce 3.
        let est = fees(8 * GWEI, GWEI);
        assert_eq!(
            plan_send(Some((3, fees(20 * GWEI, 2 * GWEI))), 5, 6, est, CAP),
            SendPlan::Send {
                nonce: 6,
                fees: est,
                replaces: false
            }
        );
        assert_eq!(
            plan_send(None, 5, 6, est, CAP),
            SendPlan::Send {
                nonce: 6,
                fees: est,
                replaces: false
            }
        );
    }

    #[test]
    fn plan_refuses_when_cap_exceeded() {
        let prev = fees(45 * GWEI, 2 * GWEI);
        assert!(matches!(
            plan_send(Some((7, prev)), 7, 8, fees(GWEI, GWEI), CAP),
            SendPlan::CapExceeded { nonce: 7, .. }
        ));
        // A fresh send whose estimate is above the cap is refused too.
        assert!(matches!(
            plan_send(None, 1, 1, fees(60 * GWEI, GWEI), CAP),
            SendPlan::CapExceeded { nonce: 1, .. }
        ));
        // Exactly at the cap is allowed.
        assert!(matches!(
            plan_send(None, 1, 1, fees(CAP, GWEI), CAP),
            SendPlan::Send { .. }
        ));
    }

    #[test]
    fn pusher_fee_cap_config_validates() {
        let base = r#"
        [[assets]]
        symbol = "ETH/USD"
        source = "fixed"
        id = "2500"

        [[assets]]
        symbol = "BTC/USD"
        source = "fixed"
        id = "100000"

        [pusher]
        contract = "0x0000000000000000000000000000000000000001"
        eth_symbol = "ETH/USD"
        tick_secs = 10
        deviation_bps = 50
        heartbeat_secs = 300
        low_balance_wei = "50000000000000000"
        assets = [
          { symbol = "BTC/USD", token = "0x29f2D40B0605204364af54EC677bD022dA425d03" }
        ]
        "#;
        let cfg = Config::parse(base).unwrap();
        let p = cfg.pusher.unwrap();
        assert_eq!(p.max_fee_per_gas_gwei, 50);
        assert_eq!(p.receipt_timeout_secs, 120);

        let set = |extra: &str| base.replace("tick_secs = 10", &format!("tick_secs = 10\n{extra}"));
        assert_eq!(
            Config::parse(&set("max_fee_per_gas_gwei = 7"))
                .unwrap()
                .pusher
                .unwrap()
                .max_fee_per_gas_gwei,
            7
        );
        assert!(Config::parse(&set("max_fee_per_gas_gwei = 0")).is_err());
        assert!(Config::parse(&set("receipt_timeout_secs = 0")).is_err());
    }
}
