# Teller Loan Health Monitor

A Rust-based monitoring bot that tracks loan health across multiple blockchain networks by querying TellerV2 subgraphs and sending Slack alerts for overdue loans.

## Overview

This bot periodically queries GraphQL endpoints (The Graph subgraphs) to identify loans that have passed their due dates. When overdue loans are detected, it sends alerts to a configured Slack channel with relevant loan details.

## How It Works

1. **Hourly Polling**: The bot runs on a 1-hour interval, cycling through configured GraphQL endpoints
2. **Overdue Detection**: For each endpoint, it queries for accepted bids where:
   - `nextDueDate` is less than the current timestamp (past due)
   - `nextDueDate` is within the last 24 hours (recently overdue)
3. **Deduplication**: Alerted bid IDs are persisted to `alerted_bids.txt` to prevent duplicate notifications
4. **Slack Alerts**: When new overdue loans are found, detailed alerts are sent to `#webserver-alerts`

## Monitored Networks

The bot monitors TellerV2 subgraphs on:
- Ethereum Mainnet (chain ID: 1)
- Base (chain ID: 8453)
- Arbitrum (chain ID: 42161)
- Polygon (chain ID: 137)

## Configuration

### Environment Variables

Copy `.env.template` to `.env` and configure:

```bash
SLACK_OAUTH_TOKEN=       # Slack bot OAuth token for sending alerts
THEGRAPH_AUTH_TOKEN=     # The Graph API authentication token
```

### Endpoint Configuration

Endpoints are configured in `src/endpoints.ron`:

```ron
(
    endpoints: [
        (
            name: "TheGraph TellerV2 Mainnet",
            url: "https://gateway.thegraph.com/api/subgraphs/id/...",
            auth_key: Some("THEGRAPH_AUTH_TOKEN"),
            chain_id: 1
        ),
        // ... more endpoints
    ]
)
```

Each endpoint specifies:
- `name`: Human-readable identifier
- `url`: GraphQL endpoint URL
- `auth_key`: Optional environment variable name containing the auth token
- `chain_id`: Blockchain network identifier

## Alert Format

When an overdue loan is detected, Slack receives:

```
🚨 Overdue Loan Alert!
Timestamp: 2024-01-15 10:30:00 EST
Chain ID: 1
Bid ID: 12345
Borrower: 0x...
Principal: 1000000000000000000
Next Due Date: 1705312800
Status: Accepted
```

Endpoint failures also trigger alerts:

```
⚠️ GraphQL Endpoint Failed!
Timestamp: 2024-01-15 10:30:00 EST
Endpoint: TheGraph TellerV2 Mainnet https://...
Error: ...
```

## TIBBIR maxPPC Tracker

A second binary, `tibbir_maxppc_bot`, tracks the price of TIBBIR on Base and checks the
`maxPrincipalPerCollateralAmount` (maxPPC) configured on the TIBBIR LenderCommitmentGroup
pool contract ([`0x13cd7cf42ccbaca8cd97e7f09572b6ea0de1097b`](https://basescan.org/address/0x13cd7cf42ccbaca8cd97e7f09572b6ea0de1097b)).

The pool caps its lending price ratio at `min(uniswap TWAP oracle price, maxPPC)`, so
maxPPC should sit at a target multiple (1.5x) of the live market price to act as an
oracle circuit breaker. Once a day the bot:

1. Reads `maxPrincipalPerCollateralAmount`, the principal/collateral token config, and
   the `poolOracleRoutes` from the pool contract
2. Asks the pool contract for its live Uniswap TWAP price ratio — this is in exactly the
   same expanded units as maxPPC, so no decimal conversion is needed for the comparison
3. Fetches an informational TIBBIR USD price from DexScreener
4. Posts a status report to Slack: ✅ when maxPPC is within the tolerance band around
   1.5x the oracle price, 🚨 when it has drifted out of band (including the suggested new
   raw value to pass to `setMaxPrincipalPerCollateralAmount`)

### Environment Variables

```bash
SLACK_OAUTH_TOKEN=       # required, Slack bot token used to post messages
SLACK_CHANNEL=           # optional, defaults to #webserver-alerts
BASE_RPC_URL=            # optional, defaults to https://mainnet.base.org
POOL_ADDRESS=            # optional, defaults to the TIBBIR pool above
TIBBIR_TOKEN_ADDRESS=    # optional, used for the DexScreener USD quote
TARGET_MULTIPLE=         # optional, defaults to 1.5
TOLERANCE_PCT=           # optional, defaults to 10 (percent, each side)
CHECK_INTERVAL_SECS=     # optional, defaults to 86400 (daily)
```

### Running

```bash
# locally
cargo run --release --bin tibbir_maxppc_bot

# docker
docker build -t tibbir-maxppc-bot --target tibbir_maxppc_runtime .
docker run --env-file .env tibbir-maxppc-bot
```

### Status Report Format

```
🐸 TIBBIR maxPPC Daily Status
Timestamp: 2026-07-12 09:00:00 EDT
Pool: 0x13cd7cf42ccbaca8cd97e7f09572b6ea0de1097b (Base)
Pair: USDC (principal) / TIBBIR (collateral)
TIBBIR Oracle Price (pool TWAP): 0.14000000 USDC per TIBBIR
TIBBIR USD Price: $0.141200 (DexScreener)
maxPrincipalPerCollateralAmount (raw): 210000
maxPPC (human): 0.21000000 USDC per TIBBIR
Current Multiple: 1.500x of oracle price
Target Multiple: 1.50x (tolerance ±10%)
Status: ✅ maxPPC is within the target band
```

## Building & Running

### Local Development

```bash
# Install dependencies and build
cargo build --release

# Run the bot
cargo run --release
```

### Docker

```bash
# Build the image
docker build -t loan-health-bot .

# Run the container
docker run --env-file .env loan-health-bot
```

## Project Structure

```
├── src/
│   ├── health_bot.rs    # Main bot logic and monitoring loop
│   ├── slack.rs         # Slack API integration
│   └── endpoints.ron    # Endpoint configuration
├── Cargo.toml           # Rust dependencies
├── Dockerfile           # Container build configuration
└── .env.template        # Environment variable template
```

## Dependencies

- `reqwest` - HTTP client for GraphQL queries
- `tokio` - Async runtime
- `serde` / `serde_json` - JSON serialization
- `ron` - Rusty Object Notation for configuration
- `chrono` / `chrono-tz` - Timestamp handling with timezone support
- `dotenvy` - Environment variable loading
