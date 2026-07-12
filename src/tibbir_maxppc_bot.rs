use crate::slack::SlackBot;
use chrono::{DateTime, Utc};
use chrono_tz::US::Eastern;
use std::env;
use std::time::Duration;
use tokio::time;

pub mod slack;

/*

TIBBIR maxPPC Tracker Bot

Tracks the price of TIBBIR on Base and compares it against the
maxPrincipalPerCollateralAmount configured on a LenderCommitmentGroup pool
contract.  The pool caps its lending price ratio at
min(uniswap TWAP oracle price, maxPrincipalPerCollateralAmount), so the
maxPPC value is meant to act as a circuit-breaker slightly above the live
market price.  This bot verifies that maxPPC is holding at the target
multiple (1.5x) of the current oracle price and posts a daily status
report to Slack, including the suggested new raw value to set when the
ratio has drifted out of band.

Both maxPPC and the oracle price are read in the same expanded units
(principal token raw units per 1e18 collateral token raw units), so the
multiple is computed without any decimal conversion.  Human-readable
prices are derived for display only.

Environment variables:
    SLACK_OAUTH_TOKEN     required, Slack bot token used to post messages
    SLACK_CHANNEL         optional, defaults to #webserver-alerts
    BASE_RPC_URL          optional, defaults to https://mainnet.base.org
    POOL_ADDRESS          optional, defaults to the TIBBIR pool on Base
    TIBBIR_TOKEN_ADDRESS  optional, used for the DexScreener USD quote
    TARGET_MULTIPLE       optional, defaults to 1.5
    TOLERANCE_PCT         optional, defaults to 10 (percent, each side)
    CHECK_INTERVAL_SECS   optional, defaults to 86400 (daily)

*/

const DEFAULT_POOL_ADDRESS: &str = "0x13cd7cf42ccbaca8cd97e7f09572b6ea0de1097b";
const DEFAULT_TIBBIR_TOKEN_ADDRESS: &str = "0xa4a2e2ca3fbfe21aed83471d28b6f65a233c6e00";
const DEFAULT_BASE_RPC_URL: &str = "https://mainnet.base.org";
const DEFAULT_SLACK_CHANNEL: &str = "#webserver-alerts";
const DEFAULT_TARGET_MULTIPLE: f64 = 1.5;
const DEFAULT_TOLERANCE_PCT: f64 = 10.0;

const ONE_DAY: u64 = 86400;

// keccak256 selectors for the LenderCommitmentGroup pool + ERC20 calls
const SEL_MAX_PRINCIPAL_PER_COLLATERAL: &str = "846be29e"; // maxPrincipalPerCollateralAmount()
const SEL_GET_PRINCIPAL_TOKEN: &str = "280e32fb"; // getPrincipalTokenAddress()
const SEL_GET_COLLATERAL_TOKEN: &str = "6d483fe6"; // getCollateralTokenAddress()
const SEL_POOL_ORACLE_ROUTES: &str = "6298deab"; // poolOracleRoutes(uint256)
const SEL_GET_UNISWAP_PRICE_RATIO: &str = "3bbe4275"; // getUniswapPriceRatioForPoolRoutes((address,bool,uint32,uint256,uint256)[])
const SEL_ERC20_SYMBOL: &str = "95d89b41"; // symbol()
const SEL_ERC20_DECIMALS: &str = "313ce567"; // decimals()

// mirrors IUniswapPricingLibrary.PoolRouteConfig
#[derive(Debug, Clone)]
struct PoolRoute {
    pool: String, // 0x-prefixed address
    zero_for_one: bool,
    twap_interval: u128,
    token0_decimals: u128,
    token1_decimals: u128,
}

#[derive(Debug, Clone, PartialEq)]
enum MaxPpcStatus {
    InBand,
    TooLow,  // cap is binding or close to market price
    TooHigh, // cap is too loose to act as a circuit breaker
    NotSet,  // maxPPC == 0, the pool uses the raw oracle price
}

#[derive(Debug, Clone)]
struct StatusReport {
    status: MaxPpcStatus,
    current_multiple: Option<f64>,
    suggested_max_ppc: u128,
}

#[derive(Debug, Clone)]
struct PoolSnapshot {
    max_ppc: u128,
    oracle_price_ratio: u128,
    principal_symbol: String,
    principal_decimals: u32,
    collateral_symbol: String,
    collateral_decimals: u32,
}

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();

    println!("Starting TIBBIR maxPPC tracker ...");

    let interval_secs = env_parse("CHECK_INTERVAL_SECS", ONE_DAY);
    let mut interval = time::interval(Duration::from_secs(interval_secs));

    loop {
        interval.tick().await;

        run_check().await;
    }
}

async fn run_check() {
    let rpc_url = env::var("BASE_RPC_URL").unwrap_or_else(|_| DEFAULT_BASE_RPC_URL.to_string());
    let pool_address =
        env::var("POOL_ADDRESS").unwrap_or_else(|_| DEFAULT_POOL_ADDRESS.to_string());
    let tibbir_address = env::var("TIBBIR_TOKEN_ADDRESS")
        .unwrap_or_else(|_| DEFAULT_TIBBIR_TOKEN_ADDRESS.to_string());
    let target_multiple = env_parse("TARGET_MULTIPLE", DEFAULT_TARGET_MULTIPLE);
    let tolerance_pct = env_parse("TOLERANCE_PCT", DEFAULT_TOLERANCE_PCT);

    let client = reqwest::Client::new();
    let timestamp = eastern_timestamp();

    let snapshot = match fetch_pool_snapshot(&client, &rpc_url, &pool_address).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("✗ Failed to read pool state: {}", e);
            let message = format!(
                "⚠️ TIBBIR maxPPC Tracker Failed!\nTimestamp: {}\nPool: {}\nRPC: {}\nError: {}",
                timestamp, pool_address, rpc_url, e
            );
            send_slack_message(&message).await;
            return;
        }
    };

    println!("Pool snapshot: {:?}", snapshot);

    // informational only -- the authoritative comparison uses the pool's own oracle
    let dexscreener_usd_price = fetch_dexscreener_usd_price(&client, &tibbir_address).await;

    if snapshot.oracle_price_ratio == 0 {
        let message = format!(
            "⚠️ TIBBIR maxPPC Tracker Failed!\nTimestamp: {}\nPool: {}\nError: pool oracle returned a price ratio of 0",
            timestamp, pool_address
        );
        send_slack_message(&message).await;
        return;
    }

    let report = evaluate_status(
        snapshot.max_ppc,
        snapshot.oracle_price_ratio,
        target_multiple,
        tolerance_pct,
    );

    let message = format_status_message(
        &snapshot,
        &report,
        dexscreener_usd_price,
        target_multiple,
        tolerance_pct,
        &pool_address,
        &timestamp,
    );

    println!("{}", message);

    send_slack_message(&message).await;
}

async fn fetch_pool_snapshot(
    client: &reqwest::Client,
    rpc_url: &str,
    pool_address: &str,
) -> Result<PoolSnapshot, String> {
    let max_ppc_hex = eth_call(
        client,
        rpc_url,
        pool_address,
        &format!("0x{}", SEL_MAX_PRINCIPAL_PER_COLLATERAL),
    )
    .await?;
    let max_ppc = decode_uint(&max_ppc_hex, 0)?;

    let principal_token = decode_address(
        &eth_call(
            client,
            rpc_url,
            pool_address,
            &format!("0x{}", SEL_GET_PRINCIPAL_TOKEN),
        )
        .await?,
        0,
    )?;

    let collateral_token = decode_address(
        &eth_call(
            client,
            rpc_url,
            pool_address,
            &format!("0x{}", SEL_GET_COLLATERAL_TOKEN),
        )
        .await?,
        0,
    )?;

    let principal_symbol = fetch_erc20_symbol(client, rpc_url, &principal_token).await?;
    let principal_decimals = fetch_erc20_decimals(client, rpc_url, &principal_token).await?;
    let collateral_symbol = fetch_erc20_symbol(client, rpc_url, &collateral_token).await?;
    let collateral_decimals = fetch_erc20_decimals(client, rpc_url, &collateral_token).await?;

    let routes = fetch_pool_oracle_routes(client, rpc_url, pool_address).await?;
    if routes.is_empty() {
        return Err("pool has no oracle routes configured".to_string());
    }

    // ask the pool contract itself for the live TWAP price so the value is in
    // exactly the same expanded units as maxPrincipalPerCollateralAmount
    let price_calldata = encode_price_ratio_calldata(&routes);
    let oracle_price_hex = eth_call(client, rpc_url, pool_address, &price_calldata).await?;
    let oracle_price_ratio = decode_uint(&oracle_price_hex, 0)?;

    Ok(PoolSnapshot {
        max_ppc,
        oracle_price_ratio,
        principal_symbol,
        principal_decimals: principal_decimals as u32,
        collateral_symbol,
        collateral_decimals: collateral_decimals as u32,
    })
}

async fn fetch_pool_oracle_routes(
    client: &reqwest::Client,
    rpc_url: &str,
    pool_address: &str,
) -> Result<Vec<PoolRoute>, String> {
    let mut routes = Vec::new();

    // the contract enforces 1 or 2 routes; out-of-bounds reads revert
    for i in 0..2u32 {
        let calldata = format!("0x{}{:064x}", SEL_POOL_ORACLE_ROUTES, i);
        match eth_call(client, rpc_url, pool_address, &calldata).await {
            Ok(result) => {
                if strip_hex(&result).is_empty() {
                    break;
                }
                routes.push(PoolRoute {
                    pool: decode_address(&result, 0)?,
                    zero_for_one: decode_uint(&result, 1)? != 0,
                    twap_interval: decode_uint(&result, 2)?,
                    token0_decimals: decode_uint(&result, 3)?,
                    token1_decimals: decode_uint(&result, 4)?,
                });
            }
            Err(_) => break, // reverted: no more routes
        }
    }

    Ok(routes)
}

async fn fetch_erc20_symbol(
    client: &reqwest::Client,
    rpc_url: &str,
    token: &str,
) -> Result<String, String> {
    let result = eth_call(client, rpc_url, token, &format!("0x{}", SEL_ERC20_SYMBOL)).await?;
    decode_string(&result)
}

async fn fetch_erc20_decimals(
    client: &reqwest::Client,
    rpc_url: &str,
    token: &str,
) -> Result<u128, String> {
    let result = eth_call(client, rpc_url, token, &format!("0x{}", SEL_ERC20_DECIMALS)).await?;
    decode_uint(&result, 0)
}

/// Fetch an informational USD price for the token from DexScreener,
/// using the deepest-liquidity Base pair where it is the base token.
async fn fetch_dexscreener_usd_price(client: &reqwest::Client, token: &str) -> Option<f64> {
    let url = format!("https://api.dexscreener.com/latest/dex/tokens/{}", token);

    let response = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("DexScreener request failed: {}", e);
            return None;
        }
    };

    let json: serde_json::Value = match response.json().await {
        Ok(j) => j,
        Err(e) => {
            eprintln!("DexScreener response parse failed: {}", e);
            return None;
        }
    };

    let pairs = json.get("pairs")?.as_array()?;

    let mut best_price: Option<f64> = None;
    let mut best_liquidity = -1.0_f64;

    for pair in pairs {
        if pair.get("chainId").and_then(|v| v.as_str()) != Some("base") {
            continue;
        }
        let base_token_matches = pair
            .get("baseToken")
            .and_then(|t| t.get("address"))
            .and_then(|a| a.as_str())
            .map(|a| a.eq_ignore_ascii_case(token))
            .unwrap_or(false);
        if !base_token_matches {
            continue;
        }
        let liquidity = pair
            .get("liquidity")
            .and_then(|l| l.get("usd"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let price = pair
            .get("priceUsd")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<f64>().ok());

        if let Some(price) = price {
            if liquidity > best_liquidity {
                best_liquidity = liquidity;
                best_price = Some(price);
            }
        }
    }

    best_price
}

fn evaluate_status(
    max_ppc: u128,
    oracle_price_ratio: u128,
    target_multiple: f64,
    tolerance_pct: f64,
) -> StatusReport {
    let suggested_max_ppc = suggested_max_ppc(oracle_price_ratio, target_multiple);

    if max_ppc == 0 {
        return StatusReport {
            status: MaxPpcStatus::NotSet,
            current_multiple: None,
            suggested_max_ppc,
        };
    }

    let current_multiple = max_ppc as f64 / oracle_price_ratio as f64;

    let band = target_multiple * tolerance_pct / 100.0;
    let status = if current_multiple < target_multiple - band {
        MaxPpcStatus::TooLow
    } else if current_multiple > target_multiple + band {
        MaxPpcStatus::TooHigh
    } else {
        MaxPpcStatus::InBand
    };

    StatusReport {
        status,
        current_multiple: Some(current_multiple),
        suggested_max_ppc,
    }
}

fn suggested_max_ppc(oracle_price_ratio: u128, target_multiple: f64) -> u128 {
    (oracle_price_ratio as f64 * target_multiple).round() as u128
}

/// Convert an expanded price ratio (principal raw units per 1e18 collateral
/// raw units) to a human-readable principal-per-collateral price.
fn ratio_to_human_price(ratio: u128, principal_decimals: u32, collateral_decimals: u32) -> f64 {
    ratio as f64 * 10_f64.powi(collateral_decimals as i32 - 18 - principal_decimals as i32)
}

fn format_status_message(
    snapshot: &PoolSnapshot,
    report: &StatusReport,
    dexscreener_usd_price: Option<f64>,
    target_multiple: f64,
    tolerance_pct: f64,
    pool_address: &str,
    timestamp: &str,
) -> String {
    let oracle_price_human = ratio_to_human_price(
        snapshot.oracle_price_ratio,
        snapshot.principal_decimals,
        snapshot.collateral_decimals,
    );
    let max_ppc_human = ratio_to_human_price(
        snapshot.max_ppc,
        snapshot.principal_decimals,
        snapshot.collateral_decimals,
    );

    let (headline, status_line) = match report.status {
        MaxPpcStatus::InBand => (
            "🐸 TIBBIR maxPPC Daily Status",
            "✅ maxPPC is within the target band".to_string(),
        ),
        MaxPpcStatus::TooLow => (
            "🚨 TIBBIR maxPPC Out Of Band!",
            "🚨 maxPPC is BELOW the target band — the cap is at risk of binding below market price"
                .to_string(),
        ),
        MaxPpcStatus::TooHigh => (
            "🚨 TIBBIR maxPPC Out Of Band!",
            "🚨 maxPPC is ABOVE the target band — the cap is too loose to act as a circuit breaker"
                .to_string(),
        ),
        MaxPpcStatus::NotSet => (
            "⚠️ TIBBIR maxPPC Not Set!",
            "⚠️ maxPPC is 0 (cap disabled) — the pool is using the raw oracle price".to_string(),
        ),
    };

    let multiple_line = match report.current_multiple {
        Some(m) => format!("{:.3}x of oracle price", m),
        None => "n/a (maxPPC is 0)".to_string(),
    };

    let usd_line = match dexscreener_usd_price {
        Some(p) => format!("${:.6} (DexScreener)", p),
        None => "unavailable".to_string(),
    };

    let mut message = format!(
        "{}\nTimestamp: {}\nPool: {} (Base)\nPair: {} (principal) / {} (collateral)\n{} Oracle Price (pool TWAP): {:.8} {} per {}\n{} USD Price: {}\nmaxPrincipalPerCollateralAmount (raw): {}\nmaxPPC (human): {:.8} {} per {}\nCurrent Multiple: {}\nTarget Multiple: {:.2}x (tolerance ±{}%)\nStatus: {}",
        headline,
        timestamp,
        pool_address,
        snapshot.principal_symbol,
        snapshot.collateral_symbol,
        snapshot.collateral_symbol,
        oracle_price_human,
        snapshot.principal_symbol,
        snapshot.collateral_symbol,
        snapshot.collateral_symbol,
        usd_line,
        snapshot.max_ppc,
        max_ppc_human,
        snapshot.principal_symbol,
        snapshot.collateral_symbol,
        multiple_line,
        target_multiple,
        tolerance_pct,
        status_line
    );

    if report.status != MaxPpcStatus::InBand {
        message.push_str(&format!(
            "\nSuggested maxPPC (raw, {:.2}x oracle price): {}\nAction: call setMaxPrincipalPerCollateralAmount({}) on the pool",
            target_multiple, report.suggested_max_ppc, report.suggested_max_ppc
        ));
    }

    message
}

// ---- minimal ABI encoding / decoding helpers ----

/// Build calldata for getUniswapPriceRatioForPoolRoutes(PoolRouteConfig[]).
/// PoolRouteConfig is a static tuple so array elements encode inline.
fn encode_price_ratio_calldata(routes: &[PoolRoute]) -> String {
    let mut data = format!("0x{}", SEL_GET_UNISWAP_PRICE_RATIO);
    data.push_str(&format!("{:064x}", 0x20)); // offset to array data
    data.push_str(&format!("{:064x}", routes.len()));
    for route in routes {
        data.push_str(&encode_address_word(&route.pool));
        data.push_str(&format!("{:064x}", route.zero_for_one as u128));
        data.push_str(&format!("{:064x}", route.twap_interval));
        data.push_str(&format!("{:064x}", route.token0_decimals));
        data.push_str(&format!("{:064x}", route.token1_decimals));
    }
    data
}

fn encode_address_word(address: &str) -> String {
    format!("{:0>64}", strip_hex(address).to_lowercase())
}

fn strip_hex(value: &str) -> &str {
    value.trim().trim_start_matches("0x")
}

fn hex_word(result: &str, word_index: usize) -> Result<&str, String> {
    let hex = strip_hex(result);
    let start = word_index * 64;
    let end = start + 64;
    if hex.len() < end {
        return Err(format!(
            "result too short: wanted word {} but got {} hex chars",
            word_index,
            hex.len()
        ));
    }
    Ok(&hex[start..end])
}

fn decode_uint(result: &str, word_index: usize) -> Result<u128, String> {
    let word = hex_word(result, word_index)?;
    let (high, low) = word.split_at(32);
    if u128::from_str_radix(high, 16).map_err(|e| e.to_string())? != 0 {
        return Err(format!("uint value overflows u128: {}", word));
    }
    u128::from_str_radix(low, 16).map_err(|e| e.to_string())
}

fn decode_address(result: &str, word_index: usize) -> Result<String, String> {
    let word = hex_word(result, word_index)?;
    Ok(format!("0x{}", &word[24..]))
}

fn decode_string(result: &str) -> Result<String, String> {
    let offset = decode_uint(result, 0)? as usize;
    if offset % 32 != 0 {
        return Err(format!("invalid string offset: {}", offset));
    }
    let length_word_index = offset / 32;
    let length = decode_uint(result, length_word_index)? as usize;

    let hex = strip_hex(result);
    let start = (length_word_index + 1) * 64;
    let end = start + length * 2;
    if hex.len() < end {
        return Err("result too short for string data".to_string());
    }

    let bytes = (start..end)
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect::<Result<Vec<u8>, String>>()?;

    String::from_utf8(bytes).map_err(|e| e.to_string())
}

async fn eth_call(
    client: &reqwest::Client,
    rpc_url: &str,
    to: &str,
    data: &str,
) -> Result<String, String> {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "eth_call",
        "params": [{"to": to, "data": data}, "latest"]
    });

    let response = client
        .post(rpc_url)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("rpc request failed: {}", e))?;

    let json: serde_json::Value = response
        .json()
        .await
        .map_err(|e| format!("rpc response parse failed: {}", e))?;

    if let Some(error) = json.get("error") {
        return Err(format!("rpc error: {}", error));
    }

    json.get("result")
        .and_then(|r| r.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("rpc response missing result: {}", json))
}

fn env_parse<T: std::str::FromStr>(name: &str, default: T) -> T {
    env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn eastern_timestamp() -> String {
    let now_utc: DateTime<Utc> = Utc::now();
    let now_ny = now_utc.with_timezone(&Eastern);
    now_ny.format("%Y-%m-%d %H:%M:%S %Z").to_string()
}

async fn send_slack_message(message: &str) {
    println!("sending slack message ");

    let token = match env::var("SLACK_OAUTH_TOKEN") {
        Ok(t) => t,
        Err(_) => {
            eprintln!("SLACK_OAUTH_TOKEN environment variable not set, skipping Slack notification");
            return;
        }
    };

    let channel = env::var("SLACK_CHANNEL").unwrap_or_else(|_| DEFAULT_SLACK_CHANNEL.to_string());

    let bot = SlackBot::new(token);

    match bot.send_message(&channel, message).await {
        Ok(_) => println!("Slack message sent successfully"),
        Err(e) => eprintln!("Failed to send Slack message: {}", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot() -> PoolSnapshot {
        PoolSnapshot {
            max_ppc: 210_000,
            oracle_price_ratio: 140_000,
            principal_symbol: "USDC".to_string(),
            principal_decimals: 6,
            collateral_symbol: "TIBBIR".to_string(),
            collateral_decimals: 18,
        }
    }

    #[test]
    fn test_evaluate_status_in_band() {
        let report = evaluate_status(210_000, 140_000, 1.5, 10.0);
        assert_eq!(report.status, MaxPpcStatus::InBand);
        assert!((report.current_multiple.unwrap() - 1.5).abs() < 1e-9);
        assert_eq!(report.suggested_max_ppc, 210_000);
    }

    #[test]
    fn test_evaluate_status_too_low() {
        // 1.2x is below the 1.35x lower band edge for target 1.5 / 10% tolerance
        let report = evaluate_status(168_000, 140_000, 1.5, 10.0);
        assert_eq!(report.status, MaxPpcStatus::TooLow);
    }

    #[test]
    fn test_evaluate_status_too_high() {
        // 2.0x is above the 1.65x upper band edge
        let report = evaluate_status(280_000, 140_000, 1.5, 10.0);
        assert_eq!(report.status, MaxPpcStatus::TooHigh);
    }

    #[test]
    fn test_evaluate_status_not_set() {
        let report = evaluate_status(0, 140_000, 1.5, 10.0);
        assert_eq!(report.status, MaxPpcStatus::NotSet);
        assert_eq!(report.current_multiple, None);
        assert_eq!(report.suggested_max_ppc, 210_000);
    }

    #[test]
    fn test_ratio_to_human_price_usdc_principal() {
        // 140000 raw USDC (6 decimals) per 1e18 raw TIBBIR (18 decimals) = 0.14 USDC per TIBBIR
        let price = ratio_to_human_price(140_000, 6, 18);
        assert!((price - 0.14).abs() < 1e-12);
    }

    #[test]
    fn test_ratio_to_human_price_18_decimal_principal() {
        // 5e13 raw WETH per 1e18 raw collateral = 0.00005 WETH per collateral token
        let price = ratio_to_human_price(50_000_000_000_000, 18, 18);
        assert!((price - 0.00005).abs() < 1e-15);
    }

    #[test]
    fn test_decode_uint() {
        let result = "0x0000000000000000000000000000000000000000000000000000000000022330";
        assert_eq!(decode_uint(result, 0).unwrap(), 140_080);
    }

    #[test]
    fn test_decode_address() {
        let result = "0x000000000000000000000000a4a2e2ca3fbfe21aed83471d28b6f65a233c6e00";
        assert_eq!(
            decode_address(result, 0).unwrap(),
            "0xa4a2e2ca3fbfe21aed83471d28b6f65a233c6e00"
        );
    }

    #[test]
    fn test_decode_string() {
        // offset 0x20, length 6, "TIBBIR"
        let result = "0x0000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000654494242495200000000000000000000000000000000000000000000000000000";
        // trim to exact word boundaries: 3 words of data
        let result = &result[..2 + 64 * 3];
        assert_eq!(decode_string(result).unwrap(), "TIBBIR");
    }

    #[test]
    fn test_encode_price_ratio_calldata() {
        let routes = vec![PoolRoute {
            pool: "0x0C3b466104545efa096b8f944c1e524E1d0D4888".to_string(),
            zero_for_one: true,
            twap_interval: 5,
            token0_decimals: 18,
            token1_decimals: 18,
        }];

        let calldata = encode_price_ratio_calldata(&routes);

        let expected = format!(
            "0x{}{}{}{}{}{}{}{}",
            SEL_GET_UNISWAP_PRICE_RATIO,
            format!("{:064x}", 0x20),
            format!("{:064x}", 1),
            format!("{:0>64}", "0c3b466104545efa096b8f944c1e524e1d0d4888"),
            format!("{:064x}", 1),
            format!("{:064x}", 5),
            format!("{:064x}", 18),
            format!("{:064x}", 18)
        );

        assert_eq!(calldata, expected);
        // selector + 3 head/length words + 5 words per route
        assert_eq!(calldata.len(), 2 + 8 + 64 * (2 + 5));
    }

    #[test]
    fn test_format_status_message_in_band() {
        let snapshot = sample_snapshot();
        let report = evaluate_status(snapshot.max_ppc, snapshot.oracle_price_ratio, 1.5, 10.0);

        let message = format_status_message(
            &snapshot,
            &report,
            Some(0.1412),
            1.5,
            10.0,
            DEFAULT_POOL_ADDRESS,
            "2026-07-12 09:00:00 EDT",
        );

        assert!(message.contains("🐸 TIBBIR maxPPC Daily Status"));
        assert!(message.contains("Pair: USDC (principal) / TIBBIR (collateral)"));
        assert!(message.contains("0.14000000 USDC per TIBBIR"));
        assert!(message.contains("maxPrincipalPerCollateralAmount (raw): 210000"));
        assert!(message.contains("1.500x of oracle price"));
        assert!(message.contains("✅ maxPPC is within the target band"));
        assert!(!message.contains("Suggested maxPPC"));
    }

    #[test]
    fn test_format_status_message_out_of_band_suggests_new_value() {
        let snapshot = PoolSnapshot {
            max_ppc: 280_000,
            ..sample_snapshot()
        };
        let report = evaluate_status(snapshot.max_ppc, snapshot.oracle_price_ratio, 1.5, 10.0);

        let message = format_status_message(
            &snapshot,
            &report,
            None,
            1.5,
            10.0,
            DEFAULT_POOL_ADDRESS,
            "2026-07-12 09:00:00 EDT",
        );

        assert!(message.contains("🚨 TIBBIR maxPPC Out Of Band!"));
        assert!(message.contains("USD Price: unavailable"));
        assert!(message.contains("Suggested maxPPC (raw, 1.50x oracle price): 210000"));
        assert!(message.contains("setMaxPrincipalPerCollateralAmount(210000)"));
    }
}
