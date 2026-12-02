//! tx-sender — Cosmos tx builder and submitter for slay3r testnet.
//!
//! Derives a deterministic deployer secp256k1 key using the same seed as
//! `default_genesis()` in `app/slay3rd/src/main.rs`, constructs Cosmos proto-
//! encoded transactions (MsgStoreCode, MsgInstantiateContract, MsgExecuteContract),
//! signs them, and submits via BroadcastTx gRPC.
//!
//! Also queries state via Cosmos query paths (bank balances, auth account info,
//! CosmWasm SmartContractState) using tonic raw gRPC calls.
//!
//! # Deterministic deployer key
//!
//! Both tx-sender and `default_genesis()` derive the deployer key identically:
//!   1. Compute SHA256("junoclaw-deployer-v1") → 32 bytes
//!   2. Use those bytes as a secp256k1 signing key (cosmrs::crypto::secp256k1)
//!
//! # Usage
//!
//!   tx-sender balance [--grpc 127.0.0.1:9090] [--address juno1...]
//!   tx-sender store-code [--grpc 127.0.0.1:9090] --wasm path/to/contract.wasm [--sequence N]
//!   tx-sender instantiate [--grpc 127.0.0.1:9090] --code-id 1 [--label root] [--msg '{...}'] [--sequence N]
//!   tx-sender execute [--grpc 127.0.0.1:9090] --contract juno1... --msg '{...}' [--sequence N]
//!   tx-sender migrate [--grpc 127.0.0.1:9090] --contract juno1... --code-id N [--msg '{}'] [--sequence N]
//!   tx-sender query [--grpc 127.0.0.1:9090] --contract juno1... [--msg '{}']

use cosmrs::{
    tx::{self, Fee, SignDoc, SignerInfo},
    AccountId, Coin,
};
use prost::Message;
use sha2::{Digest, Sha256};
use tonic::{
    codec::ProstCodec,
    transport::Channel,
    Request,
};

// Use layer-proto types which are compiled with prost 0.13 (workspace version),
// compatible with tonic 0.12 ProstCodec.
use layer_proto::cosmos::auth::v1beta1::{BaseAccount, QueryAccountRequest, QueryAccountResponse};
use layer_proto::cosmos::bank::v1beta1::{
    MsgSend, QueryAllBalancesRequest, QueryAllBalancesResponse,
};
use layer_proto::cosmos::base::v1beta1::Coin as ProtoCoin;
use layer_proto::cosmos::tx::v1beta1::{
    service_client::ServiceClient as TxServiceClient, BroadcastTxRequest, GetTxRequest,
    SimulateRequest,
};
use layer_proto::cosmwasm::wasm::v1::{
    MsgExecuteContract, MsgInstantiateContract, MsgMigrateContract, MsgStoreCode,
    QueryCodeRequest, QueryCodeResponse,
    QueryContractsByCodeRequest, QueryContractsByCodeResponse,
    QuerySmartContractStateRequest, QuerySmartContractStateResponse,
};
use layer_proto::layer::lightclient::v1::{
    query_client::QueryClient as LightClientQueryClient, QueryBlockRequest,
};

/// Chain constants — must match the running testnet.
/// Default chain id; override with TX_SENDER_CHAIN_ID (e.g. "junoclaw-g1").
const CHAIN_ID: &str = "junoclaw-1";

fn chain_id() -> String {
    std::env::var("TX_SENDER_CHAIN_ID").unwrap_or_else(|_| CHAIN_ID.to_string())
}
/// Fixed account number used by the Layer chain (matches FIXED_ACCOUNT_NUMBER in layer_cosmos).
const FIXED_ACCOUNT_NUMBER: u64 = 17;
/// Bech32 prefix for the Layer chain.
const BECH32_PREFIX: &str = "jclaw";
/// Gas limit for StoreCode (WASM upload needs generous gas).
// Must stay under the block gas cap (DEFAULT_BLOCK_GAS = 100_000_000) or the tx is
// rejected with ExceedsRemainingBlockGas before execution. The dominant cost is
// tx_byte_gas = tx_len * GAS_COST_TX_BYTE(10): a 4.4MB wasm tx needs ~44M gas just
// for its bytes. 90M covers up to ~9MB txs while leaving headroom under the cap.
const GAS_LIMIT: u64 = 90_000_000;
/// Fee amount in ujclaw.
const FEE_AMOUNT: u128 = 100_000;
/// Fee denomination.
const FEE_DENOM: &str = "ujclaw";

// Type URLs for CosmWasm messages — used to construct cosmrs::Any from raw proto bytes.
const TYPE_URL_MSG_STORE_CODE: &str = "/cosmwasm.wasm.v1.MsgStoreCode";
const TYPE_URL_MSG_INSTANTIATE_CONTRACT: &str = "/cosmwasm.wasm.v1.MsgInstantiateContract";
const TYPE_URL_MSG_EXECUTE_CONTRACT: &str = "/cosmwasm.wasm.v1.MsgExecuteContract";
const TYPE_URL_MSG_MIGRATE_CONTRACT: &str = "/cosmwasm.wasm.v1.MsgMigrateContract";
const TYPE_URL_MSG_SEND: &str = "/cosmos.bank.v1beta1.MsgSend";

// ---------------------------------------------------------------------------
// CLI argument parsing (manual — no clap to avoid proc-macro2 version conflict)
// ---------------------------------------------------------------------------

fn print_usage() {
    eprintln!("Usage: tx-sender <subcommand> [flags]");
    eprintln!();
    eprintln!("Subcommands:");
    eprintln!("  balance     Query bank balance for deployer or given address");
    eprintln!("  store-code  Upload WASM bytecode (MsgStoreCode)");
    eprintln!("  instantiate Instantiate a contract (MsgInstantiateContract)");
    eprintln!("  execute     Execute a contract (MsgExecuteContract)");
    eprintln!("  migrate     Migrate a contract to a new code id (MsgMigrateContract)");
    eprintln!("  send        Send tokens (MsgSend bank transfer)");
    eprintln!("  simulate    Dry-run a MsgSend via cosmos.tx.v1beta1.Service/Simulate");
    eprintln!("  get-tx      Query a committed tx by hash (cosmos.tx.v1beta1.Service/GetTx)");
    eprintln!("  block       Query a finalized block (layer.lightclient.v1.Query/Block), print sha256 fingerprints");
    eprintln!("  broadcast   Broadcast a pre-signed raw tx (hex TxRaw bytes, e.g. from hybrid-sign)");
    eprintln!("  query       Query contract state (SmartContractState)");
    eprintln!("  contracts-by-code  List contract addresses for a code id");
    eprintln!("  code-info   Query CodeInfo for a code id");
    eprintln!("  respell     Re-encode a bech32 address under another HRP (--address <addr> --hrp <hrp>)");
    eprintln!("  era         Print juno|jclaw for the chain's bech32 era (--contract <addr>)");
    eprintln!();
    eprintln!("Common flags:");
    eprintln!("  --grpc <host:port>   gRPC server address (default: 127.0.0.1:9090)");
    eprintln!();
    eprintln!("store-code flags:");
    eprintln!("  --wasm <path>        Path to WASM file (required)");
    eprintln!("  --sequence <N>       Account sequence (default: auto-queried)");
    eprintln!();
    eprintln!("instantiate flags:");
    eprintln!("  --code-id <N>        Code ID to instantiate (required)");
    eprintln!("  --label <str>        Contract label (default: test-contract)");
    eprintln!("  --msg <json>         JSON instantiate message (default: auto gov_address)");
    eprintln!("  --admin <addr>       Contract admin (default: deployer; \"none\" = immutable)");
    eprintln!("  --sequence <N>       Account sequence (default: auto-queried)");
    eprintln!();
    eprintln!("execute flags:");
    eprintln!("  --contract <addr>    Contract address (required)");
    eprintln!("  --msg <json>         JSON execute message (required)");
    eprintln!("  --amount <N>         Attach funds to the execute (optional)");
    eprintln!("  --denom <denom>      Denom for attached funds (default: ujclaw)");
    eprintln!("  --sequence <N>       Account sequence (default: auto-queried)");
    eprintln!();
    eprintln!("migrate flags:");
    eprintln!("  --contract <addr>    Contract address (required)");
    eprintln!("  --code-id <N>        New code ID (required)");
    eprintln!("  --msg <json>         JSON migrate message (default: {{}})");
    eprintln!("  --sequence <N>       Account sequence (default: auto-queried)");
    eprintln!();
    eprintln!("send flags:");
    eprintln!("  --to <addr>          Recipient address (required)");
    eprintln!("  --amount <N>         Amount to send (required)");
    eprintln!("  --denom <str>        Denom (default: ujclaw)");
    eprintln!("  --sequence <N>       Account sequence (default: auto-queried)");
    eprintln!();
    eprintln!("simulate flags:");
    eprintln!("  --to <addr>          Recipient address (required)");
    eprintln!("  --amount <N>         Amount to send (required)");
    eprintln!("  --denom <str>        Denom (default: ujclaw)");
    eprintln!("  --sequence <N>       Account sequence (default: auto-queried)");
    eprintln!();
    eprintln!("get-tx flags:");
    eprintln!("  --hash <hex>         Tx hash (sha256 of tx_bytes, with or without 0x)");
    eprintln!("  --wait <secs>        Poll every 500ms until committed (default: single query)");
    eprintln!();
    eprintln!("bench flags:");
    eprintln!("  --kind <kind>        bank | bud1 | bud2 | bud3 | bud5 (required)");
    eprintln!("  --count <N>          Number of paced txs (default: 100)");
    eprintln!("  --contract <addr>    Bud contract address (required for bud* kinds)");
    eprintln!("  --to <addr>          Recipient for bank kind (default: deployer)");
    eprintln!("  --amount <N>         Amount per bank send (default: 1)");
    eprintln!();
    eprintln!("broadcast flags:");
    eprintln!("  --tx-hex <hex>       Hex-encoded TxRaw bytes");
    eprintln!("  --tx-file <path>     File containing hex-encoded TxRaw bytes (preferred for large txs)");
    eprintln!();
    eprintln!("query flags:");
    eprintln!("  --contract <addr>    Contract address (required)");
    eprintln!("  --msg <json>         JSON query message (default: {{}})");
    eprintln!();
    eprintln!("contracts-by-code flags:");
    eprintln!("  --code-id <N>        Code ID to list contracts for (required)");
    eprintln!();
    eprintln!("code-info flags:");
    eprintln!("  --code-id <N>        Code ID to query (required)");
    eprintln!();
    eprintln!("balance flags:");
    eprintln!("  --address <addr>     Address to query (default: deployer address)");
    eprintln!();
    eprintln!("block flags:");
    eprintln!("  --height <N>         Finalized height to query (required)");
    eprintln!("  --dump               Also print raw proposal/certificate/payload hex");
    eprintln!("                       (feeds verify-cert --cert/--message for T11)");
    eprintln!();
    eprintln!("derive-address flags:");
    eprintln!("  --pubkey <hex>       33-byte compressed secp256k1 pubkey (required)");
    eprintln!("                       Prints the juno1 account address for that key");
    eprintln!("                       (operator onboarding: cw4 member derivation)");
}

struct Args {
    subcommand: String,
    grpc: String,
    wasm: Option<String>,
    sequence: Option<u64>,
    code_id: Option<u64>,
    label: String,
    msg: String,
    admin: Option<String>,
    contract: Option<String>,
    address: Option<String>,
    to: Option<String>,
    amount: Option<String>,
    denom: String,
    hash: Option<String>,
    tx_hex: Option<String>,
    wait: Option<u64>,
    kind: Option<String>,
    count: Option<u64>,
    height: Option<u64>,
    pubkey: Option<String>,
    accounts: Option<u64>,
    rates: Option<String>,
    window_secs: Option<u64>,
    hrp: Option<String>,
    dump: bool,
}

fn parse_args() -> Result<Args, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        print_usage();
        std::process::exit(0);
    }

    let subcommand = args[0].clone();
    let mut grpc = "127.0.0.1:9090".to_string();
    let mut wasm: Option<String> = None;
    let mut sequence: Option<u64> = None;
    let mut code_id: Option<u64> = None;
    let mut label = "test-contract".to_string();
    let mut msg = String::new();
    let mut admin: Option<String> = None;
    let mut contract: Option<String> = None;
    let mut address: Option<String> = None;
    let mut to: Option<String> = None;
    let mut amount: Option<String> = None;
    let mut denom = "ujclaw".to_string();
    let mut hash: Option<String> = None;
    let mut tx_hex: Option<String> = None;
    let mut pubkey: Option<String> = None;
    let mut wait: Option<u64> = None;
    let mut kind: Option<String> = None;
    let mut count: Option<u64> = None;
    let mut height: Option<u64> = None;
    let mut hrp: Option<String> = None;
    let mut accounts: Option<u64> = None;
    let mut rates: Option<String> = None;
    let mut window_secs: Option<u64> = None;
    let mut dump = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--grpc" => {
                i += 1;
                grpc = args.get(i).ok_or("--grpc requires a value")?.clone();
            }
            "--wasm" => {
                i += 1;
                wasm = Some(args.get(i).ok_or("--wasm requires a value")?.clone());
            }
            "--sequence" => {
                i += 1;
                let s = args.get(i).ok_or("--sequence requires a value")?;
                sequence = Some(s.parse().map_err(|_| format!("invalid sequence: {}", s))?);
            }
            "--code-id" => {
                i += 1;
                let s = args.get(i).ok_or("--code-id requires a value")?;
                code_id = Some(s.parse().map_err(|_| format!("invalid code-id: {}", s))?);
            }
            "--label" => {
                i += 1;
                label = args.get(i).ok_or("--label requires a value")?.clone();
            }
            "--msg" => {
                i += 1;
                msg = args.get(i).ok_or("--msg requires a value")?.clone();
            }
            "--msg-file" => {
                i += 1;
                let path = args.get(i).ok_or("--msg-file requires a value")?;
                msg = std::fs::read_to_string(path)
                    .map_err(|e| format!("failed to read --msg-file {}: {}", path, e))?
                    .trim()
                    .to_string();
            }
            "--admin" => {
                i += 1;
                admin = Some(args.get(i).ok_or("--admin requires a value")?.clone());
            }
            "--contract" => {
                i += 1;
                contract = Some(args.get(i).ok_or("--contract requires a value")?.clone());
            }
            "--address" => {
                i += 1;
                address = Some(args.get(i).ok_or("--address requires a value")?.clone());
            }
            "--hrp" => {
                i += 1;
                hrp = Some(args.get(i).ok_or("--hrp requires a value")?.clone());
            }
            "--to" => {
                i += 1;
                to = Some(args.get(i).ok_or("--to requires a value")?.clone());
            }
            "--amount" => {
                i += 1;
                amount = Some(args.get(i).ok_or("--amount requires a value")?.clone());
            }
            "--denom" => {
                i += 1;
                denom = args.get(i).ok_or("--denom requires a value")?.clone();
            }
            "--hash" => {
                i += 1;
                hash = Some(args.get(i).ok_or("--hash requires a value")?.clone());
            }
            "--pubkey" => {
                i += 1;
                pubkey = Some(args.get(i).ok_or("--pubkey requires a value")?.clone());
            }
            "--tx-hex" => {
                i += 1;
                tx_hex = Some(args.get(i).ok_or("--tx-hex requires a value")?.clone());
            }
            "--tx-file" => {
                i += 1;
                let path = args.get(i).ok_or("--tx-file requires a value")?;
                tx_hex = Some(
                    std::fs::read_to_string(path)
                        .map_err(|e| format!("failed to read --tx-file {}: {}", path, e))?
                        .trim()
                        .to_string(),
                );
            }
            "--wait" => {
                i += 1;
                let s = args.get(i).ok_or("--wait requires a value")?;
                wait = Some(s.parse().map_err(|_| format!("invalid --wait: {}", s))?);
            }
            "--kind" => {
                i += 1;
                kind = Some(args.get(i).ok_or("--kind requires a value")?.clone());
            }
            "--count" => {
                i += 1;
                let s = args.get(i).ok_or("--count requires a value")?;
                count = Some(s.parse().map_err(|_| format!("invalid --count: {}", s))?);
            }
            "--height" => {
                i += 1;
                let s = args.get(i).ok_or("--height requires a value")?;
                height = Some(s.parse().map_err(|_| format!("invalid --height: {}", s))?);
            }
            "--accounts" => {
                i += 1;
                let s = args.get(i).ok_or("--accounts requires a value")?;
                accounts = Some(s.parse().map_err(|_| format!("invalid --accounts: {}", s))?);
            }
            "--rates" => {
                i += 1;
                rates = Some(args.get(i).ok_or("--rates requires a value")?.clone());
            }
            "--window-secs" => {
                i += 1;
                let s = args.get(i).ok_or("--window-secs requires a value")?;
                window_secs =
                    Some(s.parse().map_err(|_| format!("invalid --window-secs: {}", s))?);
            }
            "--dump" => {
                dump = true;
            }
            flag => {
                return Err(format!("unknown flag: {}", flag));
            }
        }
        i += 1;
    }

    Ok(Args {
        subcommand,
        grpc,
        wasm,
        sequence,
        height,
        code_id,
        label,
        msg,
        admin,
        contract,
        address,
        to,
        amount,
        denom,
        hash,
        tx_hex,
        wait,
        kind,
        count,
        pubkey,
        accounts,
        rates,
        window_secs,
        hrp,
        dump,
    })
}

// ---------------------------------------------------------------------------
// Key derivation
// ---------------------------------------------------------------------------

/// Derive the deterministic deployer secp256k1 signing key.
///
/// Uses the same seed as `default_genesis()` in `app/slay3rd/src/main.rs`:
/// SHA256("junoclaw-deployer-v1")[0..32]
///
/// Devnet only: setting `TX_SENDER_KEY_SEED=<label>` derives the key from
/// SHA256(<label>) instead, so test actors (agent owner, requester,
/// operators) can sign from the same tool.
///
/// `TX_SENDER_KEY_HEX=<64-hex>` takes precedence: the value is the raw
/// secp256k1 private key (e.g. a governance PEM scalar), not a KDF seed —
/// feeding a raw key into TX_SENDER_KEY_SEED derives a *different* address.
fn deployer_key() -> cosmrs::crypto::secp256k1::SigningKey {
    if let Ok(hex_key) = std::env::var("TX_SENDER_KEY_HEX") {
        let bytes = hex::decode(hex_key.trim().trim_start_matches("0x"))
            .expect("TX_SENDER_KEY_HEX: valid hex");
        return cosmrs::crypto::secp256k1::SigningKey::from_slice(&bytes)
            .expect("TX_SENDER_KEY_HEX: valid secp256k1 key");
    }
    let label = std::env::var("TX_SENDER_KEY_SEED")
        .unwrap_or_else(|_| "junoclaw-deployer-v1".to_string());
    let seed = Sha256::digest(label.as_bytes());
    cosmrs::crypto::secp256k1::SigningKey::from_slice(&seed[..32])
        .expect("valid secp256k1 key from SHA256 seed")
}

/// Derive the deployer bech32 address from the signing key.
fn deployer_address() -> AccountId {
    deployer_key()
        .public_key()
        .account_id(BECH32_PREFIX)
        .expect("valid bech32 address")
}

/// Cosmos-style account derivation from a submitted compressed pubkey:
/// bech32(prefix, RIPEMD160(SHA256(pubkey))[:20]). Used to turn operator
/// onboarding pubkey submissions into cw4 member addresses without the
/// private key ever leaving their box.
fn cmd_derive_address(pubkey_hex: &str) -> Result<(), Box<dyn std::error::Error>> {
    let bytes = hex::decode(pubkey_hex.trim().trim_start_matches("0x"))?;
    if bytes.len() != 33 || (bytes[0] != 0x02 && bytes[0] != 0x03) {
        return Err(
            "expected 33-byte compressed secp256k1 pubkey (02/03 prefix)".into(),
        );
    }
    let sha = Sha256::digest(&bytes);
    let ripemd = ripemd::Ripemd160::digest(sha);
    let addr = AccountId::new(BECH32_PREFIX, &ripemd[..])?;
    println!("{}", addr);
    Ok(())
}

// ---------------------------------------------------------------------------
// Transaction signing
// ---------------------------------------------------------------------------

/// Build and sign a Cosmos tx containing one message.
///
/// The message bytes are pre-encoded proto (layer-proto types) wrapped in cosmrs::Any.
/// The transaction is signed with the deterministic deployer key.
/// Returns the raw serialized tx bytes ready for BroadcastTx.
fn sign_tx(msg: cosmrs::Any, sequence: u64) -> Vec<u8> {
    sign_tx_with_key(&deployer_key(), msg, sequence)
}

/// Same as sign_tx but with an explicit signer — load-gate worker accounts
/// sign their own txs rather than everything flowing through the deployer.
fn sign_tx_with_key(
    key: &cosmrs::crypto::secp256k1::SigningKey,
    msg: cosmrs::Any,
    sequence: u64,
) -> Vec<u8> {
    let chain_id = chain_id().parse().expect("valid chain id");
    let key = key.clone();
    let pub_key = key.public_key();

    let fee_coin = Coin {
        amount: FEE_AMOUNT,
        denom: FEE_DENOM.parse().unwrap(),
    };

    let tx_body = tx::Body::new(vec![msg], "", 0u16);
    let signer_info = SignerInfo::single_direct(Some(pub_key), sequence);
    let auth_info = signer_info.auth_info(Fee::from_amount_and_gas(fee_coin, GAS_LIMIT));

    let sign_doc = SignDoc::new(&tx_body, &auth_info, &chain_id, FIXED_ACCOUNT_NUMBER)
        .expect("valid sign doc");
    let tx_signed = sign_doc.sign(&key).expect("signing succeeded");
    tx_signed.to_bytes().expect("tx serialization")
}

// ---------------------------------------------------------------------------
// gRPC channel creation
// ---------------------------------------------------------------------------

async fn connect(grpc_addr: &str) -> Result<Channel, Box<dyn std::error::Error>> {
    // Bare "host:port" stays plaintext (local node / seat gRPC). A full
    // "https://host:port" URI enables TLS for public gateways such as
    // api.junoclaw.xyz:443.
    let uri = if grpc_addr.starts_with("http://") || grpc_addr.starts_with("https://") {
        grpc_addr.to_string()
    } else {
        format!("http://{}", grpc_addr)
    };
    let mut endpoint = Channel::from_shared(uri)?;
    if endpoint.uri().scheme_str() == Some("https") {
        endpoint = endpoint
            .tls_config(tonic::transport::ClientTlsConfig::new().with_native_roots())?;
    }
    let channel = endpoint.connect().await?;
    Ok(channel)
}

// ---------------------------------------------------------------------------
// Account sequence query
// ---------------------------------------------------------------------------

/// Query the account sequence number for `address` via cosmos.auth.v1beta1.Query/Account.
///
/// Returns 0 if the account is not found (not yet on-chain).
async fn query_account_sequence(
    grpc_addr: &str,
    address: &str,
) -> Result<u64, Box<dyn std::error::Error>> {
    let req = QueryAccountRequest {
        address: address.to_string(),
    };

    let channel = connect(grpc_addr).await?;
    let mut grpc_client: tonic::client::Grpc<Channel> = tonic::client::Grpc::new(channel);
    grpc_client.ready().await.map_err(|e| {
        format!("gRPC channel not ready: {}", e)
    })?;

    let path: http::uri::PathAndQuery = "/cosmos.auth.v1beta1.Query/Account"
        .parse()
        .expect("valid path");
    let codec: ProstCodec<QueryAccountRequest, QueryAccountResponse> = ProstCodec::default();
    let response = grpc_client.unary(Request::new(req), path, codec).await?;

    let account_response = response.into_inner();
    if let Some(account_any) = account_response.account {
        match BaseAccount::decode(&account_any.value[..]) {
            Ok(base_account) => {
                println!(
                    "Account found: address={}, sequence={}",
                    base_account.address, base_account.sequence
                );
                Ok(base_account.sequence)
            }
            Err(e) => {
                println!(
                    "Warning: could not decode BaseAccount: {} — using sequence=0",
                    e
                );
                Ok(0)
            }
        }
    } else {
        println!("Account not found on-chain — using sequence=0");
        Ok(0)
    }
}

// ---------------------------------------------------------------------------
// Subcommand: broadcast — submit a pre-signed raw tx (e.g. from hybrid-sign)
// ---------------------------------------------------------------------------

fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    let s = s.strip_prefix("0x").unwrap_or(s);
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

async fn cmd_broadcast(
    grpc_addr: &str,
    tx_hex: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let tx_bytes = decode_hex(tx_hex).map_err(|e| format!("invalid tx hex: {}", e))?;
    println!("Raw tx size: {} bytes", tx_bytes.len());
    let hash = tx_hash_hex(&tx_bytes);
    println!("txhash: {}", hash);

    let channel = connect(grpc_addr).await?;
    let mut client = TxServiceClient::new(channel)
        .max_decoding_message_size(10 * 1024 * 1024)
        .max_encoding_message_size(10 * 1024 * 1024);

    let response = client
        .broadcast_tx(BroadcastTxRequest {
            tx_bytes,
            mode: 1, // BROADCAST_MODE_SYNC
        })
        .await?;

    let tx_response = response.into_inner().tx_response;
    if let Some(ref resp) = tx_response {
        println!(
            "BroadcastTx response: code={}, log={}",
            resp.code, resp.raw_log
        );
        if resp.code == 0 {
            println!("TX submitted — query with: tx-sender get-tx --hash {}", hash);
        } else {
            println!("Warning: tx returned non-zero code — check node logs");
        }
    } else {
        println!("TX submitted (no response body)");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Subcommand: store-code
// ---------------------------------------------------------------------------

async fn cmd_store_code(
    grpc_addr: &str,
    wasm_path: &str,
    explicit_sequence: Option<u64>,
) -> Result<(), Box<dyn std::error::Error>> {
    let wasm_bytes = std::fs::read(wasm_path)?;
    println!("WASM bytecode size: {} bytes", wasm_bytes.len());

    let sender = deployer_address().to_string();
    println!("Deployer address: {}", sender);

    let sequence = match explicit_sequence {
        Some(seq) => {
            println!("Using explicit sequence: {}", seq);
            seq
        }
        None => query_account_sequence(grpc_addr, &sender).await?,
    };
    println!("Account sequence: {}", sequence);

    // Build MsgStoreCode using layer-proto types (prost 0.13 compatible)
    let msg_store_code = MsgStoreCode {
        sender: sender.clone(),
        wasm_byte_code: wasm_bytes,
    };
    // Encode proto bytes and wrap in cosmrs::Any for signing
    let proto_bytes = msg_store_code.encode_to_vec();
    let cosmrs_any = cosmrs::Any {
        type_url: TYPE_URL_MSG_STORE_CODE.to_string(),
        value: proto_bytes,
    };

    let tx_bytes = sign_tx(cosmrs_any, sequence);
    println!("Signed tx size: {} bytes", tx_bytes.len());
    println!("txhash: {}", tx_hash_hex(&tx_bytes));

    let channel = connect(grpc_addr).await?;
    let mut client = TxServiceClient::new(channel)
        .max_decoding_message_size(10 * 1024 * 1024)
        .max_encoding_message_size(10 * 1024 * 1024);

    let response = client
        .broadcast_tx(BroadcastTxRequest {
            tx_bytes,
            mode: 1, // BROADCAST_MODE_SYNC
        })
        .await?;

    let tx_response = response.into_inner().tx_response;
    if let Some(ref resp) = tx_response {
        println!(
            "BroadcastTx response: code={}, log={}",
            resp.code, resp.raw_log
        );
        if resp.code == 0 {
            println!("StoreCode TX submitted successfully");
        } else {
            println!("Warning: tx returned non-zero code — check node logs");
        }
    } else {
        println!("StoreCode TX submitted (no response body)");
    }
    // code_id is assigned by the chain (genesis may already hold code 1 —
    // the root contract). Resolve it via `code-info`/`contracts-by-code`
    // or the store tx's events rather than assuming.
    println!("Confirm code_id via: tx-sender get-tx --hash <hash> (events)");

    Ok(())
}

// ---------------------------------------------------------------------------
// Subcommand: instantiate
// ---------------------------------------------------------------------------

async fn cmd_instantiate(
    grpc_addr: &str,
    code_id: u64,
    label: &str,
    msg_json: &str,
    admin: Option<String>,
    explicit_sequence: Option<u64>,
) -> Result<(), Box<dyn std::error::Error>> {
    let sender = deployer_address().to_string();
    println!("Deployer address: {}", sender);

    let sequence = match explicit_sequence {
        Some(seq) => {
            println!("Using explicit sequence: {}", seq);
            seq
        }
        None => query_account_sequence(grpc_addr, &sender).await?,
    };
    println!("Account sequence: {}", sequence);

    // --admin <addr> sets a custom admin (e.g. the DAO core for
    // DAO-governed contracts); "none"/"" leaves the contract immutable;
    // absent defaults to the deployer (previous behaviour).
    let admin = match admin.as_deref() {
        Some("none") | Some("") => String::new(),
        Some(a) => a.to_string(),
        None => sender.clone(),
    };
    let msg = MsgInstantiateContract {
        sender: sender.clone(),
        admin,
        code_id,
        label: label.to_string(),
        msg: msg_json.as_bytes().to_vec(),
        funds: vec![],
    };
    let proto_bytes = msg.encode_to_vec();
    let cosmrs_any = cosmrs::Any {
        type_url: TYPE_URL_MSG_INSTANTIATE_CONTRACT.to_string(),
        value: proto_bytes,
    };

    let tx_bytes = sign_tx(cosmrs_any, sequence);
    println!("Signed tx size: {} bytes", tx_bytes.len());
    println!("txhash: {}", tx_hash_hex(&tx_bytes));

    let channel = connect(grpc_addr).await?;
    let mut client = TxServiceClient::new(channel)
        .max_decoding_message_size(10 * 1024 * 1024)
        .max_encoding_message_size(10 * 1024 * 1024);

    let response = client
        .broadcast_tx(BroadcastTxRequest {
            tx_bytes,
            mode: 1, // BROADCAST_MODE_SYNC
        })
        .await?;

    let tx_response = response.into_inner().tx_response;
    if let Some(ref resp) = tx_response {
        println!(
            "BroadcastTx response: code={}, log={}",
            resp.code, resp.raw_log
        );
        if resp.code == 0 {
            println!("InstantiateContract TX submitted successfully");
            println!("contract_address=<check node logs or query ContractsByCode>");
        } else {
            println!("Warning: tx returned non-zero code — check node logs");
        }
    } else {
        println!("InstantiateContract TX submitted (no response body)");
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Subcommand: execute
// ---------------------------------------------------------------------------

async fn cmd_execute(
    grpc_addr: &str,
    contract: &str,
    msg_json: &str,
    funds: Option<(String, String)>,
    explicit_sequence: Option<u64>,
) -> Result<(), Box<dyn std::error::Error>> {
    let sender = deployer_address().to_string();
    println!("Deployer address: {}", sender);

    let sequence = match explicit_sequence {
        Some(seq) => {
            println!("Using explicit sequence: {}", seq);
            seq
        }
        None => query_account_sequence(grpc_addr, &sender).await?,
    };
    println!("Account sequence: {}", sequence);

    let msg = MsgExecuteContract {
        sender: sender.clone(),
        contract: contract.to_string(),
        msg: msg_json.as_bytes().to_vec(),
        funds: funds
            .map(|(amount, denom)| vec![ProtoCoin { denom, amount }])
            .unwrap_or_default(),
    };
    let proto_bytes = msg.encode_to_vec();
    let cosmrs_any = cosmrs::Any {
        type_url: TYPE_URL_MSG_EXECUTE_CONTRACT.to_string(),
        value: proto_bytes,
    };

    let tx_bytes = sign_tx(cosmrs_any, sequence);
    println!("Signed tx size: {} bytes", tx_bytes.len());
    println!("txhash: {}", tx_hash_hex(&tx_bytes));

    let channel = connect(grpc_addr).await?;
    let mut client = TxServiceClient::new(channel)
        .max_decoding_message_size(10 * 1024 * 1024)
        .max_encoding_message_size(10 * 1024 * 1024);

    let response = client
        .broadcast_tx(BroadcastTxRequest {
            tx_bytes,
            mode: 1, // BROADCAST_MODE_SYNC
        })
        .await?;

    let tx_response = response.into_inner().tx_response;
    if let Some(ref resp) = tx_response {
        println!(
            "BroadcastTx response: code={}, log={}",
            resp.code, resp.raw_log
        );
        if resp.code == 0 {
            println!("ExecuteContract TX submitted successfully");
        } else {
            println!("Warning: tx returned non-zero code — check node logs");
        }
    } else {
        println!("ExecuteContract TX submitted (no response body)");
    }

    Ok(())
}

async fn cmd_migrate(
    grpc_addr: &str,
    contract: &str,
    code_id: u64,
    msg_json: &str,
    explicit_sequence: Option<u64>,
) -> Result<(), Box<dyn std::error::Error>> {
    let sender = deployer_address().to_string();
    println!("Deployer address: {}", sender);

    let sequence = match explicit_sequence {
        Some(seq) => {
            println!("Using explicit sequence: {}", seq);
            seq
        }
        None => query_account_sequence(grpc_addr, &sender).await?,
    };
    println!("Account sequence: {}", sequence);

    let msg = MsgMigrateContract {
        sender: sender.clone(),
        contract: contract.to_string(),
        code_id,
        msg: msg_json.as_bytes().to_vec(),
    };
    let proto_bytes = msg.encode_to_vec();
    let cosmrs_any = cosmrs::Any {
        type_url: TYPE_URL_MSG_MIGRATE_CONTRACT.to_string(),
        value: proto_bytes,
    };

    let tx_bytes = sign_tx(cosmrs_any, sequence);
    println!("Signed tx size: {} bytes", tx_bytes.len());
    println!("txhash: {}", tx_hash_hex(&tx_bytes));

    let channel = connect(grpc_addr).await?;
    let mut client = TxServiceClient::new(channel)
        .max_decoding_message_size(10 * 1024 * 1024)
        .max_encoding_message_size(10 * 1024 * 1024);

    let response = client
        .broadcast_tx(BroadcastTxRequest {
            tx_bytes,
            mode: 1, // BROADCAST_MODE_SYNC
        })
        .await?;

    let tx_response = response.into_inner().tx_response;
    if let Some(ref resp) = tx_response {
        println!(
            "BroadcastTx response: code={}, log={}",
            resp.code, resp.raw_log
        );
        if resp.code == 0 {
            println!("MigrateContract TX submitted successfully");
        } else {
            println!("Warning: tx returned non-zero code — check node logs");
        }
    } else {
        println!("MigrateContract TX submitted (no response body)");
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Subcommand: send (MsgSend bank transfer)
// ---------------------------------------------------------------------------

async fn cmd_send(
    grpc_addr: &str,
    to: &str,
    amount: u128,
    denom: &str,
    explicit_sequence: Option<u64>,
) -> Result<(), Box<dyn std::error::Error>> {
    let sender = deployer_address().to_string();
    println!("Deployer address: {}", sender);

    let sequence = match explicit_sequence {
        Some(seq) => {
            println!("Using explicit sequence: {}", seq);
            seq
        }
        None => query_account_sequence(grpc_addr, &sender).await?,
    };
    println!("Account sequence: {}", sequence);

    let msg = MsgSend {
        from_address: sender.clone(),
        to_address: to.to_string(),
        amount: vec![ProtoCoin {
            denom: denom.to_string(),
            amount: amount.to_string(),
        }],
    };
    let proto_bytes = msg.encode_to_vec();
    let cosmrs_any = cosmrs::Any {
        type_url: TYPE_URL_MSG_SEND.to_string(),
        value: proto_bytes,
    };

    let tx_bytes = sign_tx(cosmrs_any, sequence);
    println!("Signed tx size: {} bytes", tx_bytes.len());
    println!("txhash: {}", tx_hash_hex(&tx_bytes));

    let channel = connect(grpc_addr).await?;
    let mut client = TxServiceClient::new(channel)
        .max_decoding_message_size(10 * 1024 * 1024)
        .max_encoding_message_size(10 * 1024 * 1024);

    let response = client
        .broadcast_tx(BroadcastTxRequest {
            tx_bytes,
            mode: 1, // BROADCAST_MODE_SYNC
        })
        .await?;

    let tx_response = response.into_inner().tx_response;
    if let Some(ref resp) = tx_response {
        println!(
            "BroadcastTx response: code={}, log={}",
            resp.code, resp.raw_log
        );
        if resp.code == 0 {
            println!("Send TX submitted successfully: {} {} -> {}", amount, denom, to);
        } else {
            println!("Warning: tx returned non-zero code — check node logs");
        }
    } else {
        println!("Send TX submitted (no response body)");
    }

    Ok(())
}

/// CometBFT txhash convention: uppercase hex of sha256(tx_bytes).
fn tx_hash_hex(tx_bytes: &[u8]) -> String {
    hex::encode_upper(Sha256::digest(tx_bytes))
}

// ---------------------------------------------------------------------------
// Subcommand: bench (C7 — paced load, prints "kind,height,txhash" per commit)
// ---------------------------------------------------------------------------

/// MAYO compact-pk sizes accepted by jclaw-credential `ExecuteMsg::Bud`:
/// MAYO-1 = 1420, MAYO-2 = 4912, MAYO-3 = 2986, MAYO-5 = 5554 bytes.
fn bud_pk_len(kind: &str) -> Option<usize> {
    match kind {
        "bud1" => Some(1420),
        "bud2" => Some(4912),
        "bud3" => Some(2986),
        "bud5" => Some(5554),
        _ => None,
    }
}

/// Fresh valid bech32 member address for a bench bud child, unique per
/// (start_seq, index) so re-running the bench does not collide with
/// previously registered members.
fn bench_child_addr(seed_seq: u64, i: u64) -> String {
    let digest = Sha256::digest(format!("junoclaw-bench-child-{seed_seq}-{i}").as_bytes());
    AccountId::new(BECH32_PREFIX, &digest[..20])
        .expect("valid bech32 child address")
        .to_string()
}

/// Send `count` txs of `kind`, waiting for each to commit before sending the
/// next (check_tx rejects future sequences, so pacing is required anyway).
/// Each committed tx prints a `kind,height,txhash` CSV line — join with the
/// node's `exec_ms` finalize log for the C7 p99 measurement.
async fn cmd_bench(
    grpc_addr: &str,
    kind: &str,
    count: u64,
    contract: Option<String>,
    to: Option<String>,
    amount: u128,
) -> Result<(), Box<dyn std::error::Error>> {
    let sender = deployer_address().to_string();
    let mut sequence = query_account_sequence(grpc_addr, &sender).await?;
    eprintln!("bench kind={kind} count={count} sender={sender} start_seq={sequence}");

    let channel = connect(grpc_addr).await?;
    let mut client = TxServiceClient::new(channel)
        .max_decoding_message_size(10 * 1024 * 1024)
        .max_encoding_message_size(10 * 1024 * 1024);

    for i in 0..count {
        let any = if kind == "bank" {
            let msg = MsgSend {
                from_address: sender.clone(),
                to_address: to.clone().unwrap_or_else(|| sender.clone()),
                amount: vec![ProtoCoin {
                    denom: "ujclaw".to_string(),
                    amount: amount.to_string(),
                }],
            };
            cosmrs::Any {
                type_url: TYPE_URL_MSG_SEND.to_string(),
                value: msg.encode_to_vec(),
            }
        } else if let Some(pk_len) = bud_pk_len(kind) {
            let contract = contract
                .clone()
                .ok_or("--contract is required for bud* kinds")?;
            // serde encodes Vec<u8> as a JSON array of bytes.
            let pk_json = format!(
                "[{}]",
                std::iter::repeat_n("0", pk_len).collect::<Vec<_>>().join(",")
            );
            let msg_json = format!(
                r#"{{"bud":{{"parent":"{sender}","child":"{}","child_weight":1,"mayo_pk":{pk_json}}}}}"#,
                bench_child_addr(sequence, i)
            );
            let msg = MsgExecuteContract {
                sender: sender.clone(),
                contract,
                msg: msg_json.into_bytes(),
                funds: vec![],
            };
            cosmrs::Any {
                type_url: TYPE_URL_MSG_EXECUTE_CONTRACT.to_string(),
                value: msg.encode_to_vec(),
            }
        } else {
            return Err(
                format!("unknown bench kind {kind} (bank|bud1|bud2|bud3|bud5)").into(),
            );
        };

        let tx_bytes = sign_tx(any, sequence);
        let txhash = tx_hash_hex(&tx_bytes);

        let resp = client
            .broadcast_tx(BroadcastTxRequest {
                tx_bytes,
                mode: 1, // BROADCAST_MODE_SYNC
            })
            .await?
            .into_inner()
            .tx_response
            .ok_or("broadcast returned no tx_response")?;
        if resp.code != 0 {
            return Err(format!(
                "bench tx {i} rejected at check_tx: code={} log={}",
                resp.code, resp.raw_log
            )
            .into());
        }

        // Poll until committed (also confirms the sequence advanced).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let height = loop {
            match client
                .get_tx(GetTxRequest {
                    hash: txhash.clone(),
                })
                .await
            {
                Ok(r) => {
                    let resp = r
                        .into_inner()
                        .tx_response
                        .ok_or("get_tx returned no tx_response")?;
                    if resp.code != 0 {
                        return Err(format!(
                            "bench tx {i} failed on commit: code={} log={}",
                            resp.code, resp.raw_log
                        )
                        .into());
                    }
                    break resp.height;
                }
                Err(s) if s.code() == tonic::Code::NotFound => {
                    if std::time::Instant::now() >= deadline {
                        return Err(format!("bench tx {i} {txhash} not committed after 30s").into());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                }
                Err(s) => return Err(s.into()),
            }
        };
        println!("{kind},{height},{txhash}");
        sequence += 1;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Subcommand: bench-load — the RC22 load-gate harness
// ---------------------------------------------------------------------------
//
// Answers the chain's load-gate question repeatably: at what offered TPS
// does inclusion degrade, and does admission shed load gracefully rather
// than collapse finality? check_tx rejects future sequences, so one account
// can only ever have ONE tx in flight — real offered load requires many
// parallel funded accounts, each serially self-paced.
//
// Phases:
//   1. FUND   — K deterministic child keys (sha256-derived, reproducible
//               across runs) each receive a funding amount from the deployer,
//               sent serially with commit-wait.
//   2. RAMP   — for each rate in --rates, K workers run for --window-secs,
//               each self-sending 1 ujclaw at rate/K with commit-wait
//               pacing. Worker stats: offered, committed, rejected,
//               timed-out, per-tx send-to-commit latency.
//   3. REPORT — per-step machine-parseable line plus the verdict: the
//               highest rate step holding >=95% inclusion, the load gate.

/// Deterministic child key for load worker `i` — sha256 derivation exactly
/// like the deployer key, so a harness run is reproducible and accounts
/// accumulate funds across runs instead of being recreated.
fn load_child_key(i: u64) -> cosmrs::crypto::secp256k1::SigningKey {
    let seed = Sha256::digest(format!("junoclaw-loadgate-child-{i}").as_bytes());
    cosmrs::crypto::secp256k1::SigningKey::from_slice(&seed[..32])
        .expect("valid secp256k1 key from SHA256 seed")
}

fn load_child_addr(i: u64) -> String {
    load_child_key(i)
        .public_key()
        .account_id(BECH32_PREFIX)
        .expect("valid bech32 child address")
        .to_string()
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64) * p).ceil() as usize;
    sorted[idx.min(sorted.len()) - 1]
}

struct WorkerStats {
    offered: u64,
    committed: u64,
    rejected: u64,
    timed_out: u64,
    latencies: Vec<f64>,
}

/// One load worker: serially self-send at `interval` pacing for the window,
/// commit-waiting each tx. Returns its stats when the window closes.
async fn load_worker(
    channel: Channel,
    key_bytes: [u8; 32],
    address: String,
    mut sequence: u64,
    interval: std::time::Duration,
    window: std::time::Duration,
) -> WorkerStats {
    let mut stats = WorkerStats {
        offered: 0,
        committed: 0,
        rejected: 0,
        timed_out: 0,
        latencies: Vec::new(),
    };
    let mut client = TxServiceClient::new(channel)
        .max_decoding_message_size(10 * 1024 * 1024)
        .max_encoding_message_size(10 * 1024 * 1024);
    let deadline = std::time::Instant::now() + window;

    while std::time::Instant::now() < deadline {
        let send_start = std::time::Instant::now();
        let msg = MsgSend {
            from_address: address.clone(),
            to_address: address.clone(),
            amount: vec![ProtoCoin {
                denom: "ujclaw".to_string(),
                amount: "1".to_string(),
            }],
        };
        let any = cosmrs::Any {
            type_url: TYPE_URL_MSG_SEND.to_string(),
            value: msg.encode_to_vec(),
        };
        // The cosmrs signer is not Send — construct and drop it inside this
        // synchronous scope so nothing non-Send is held across an await.
        let tx_bytes = {
            let key = cosmrs::crypto::secp256k1::SigningKey::from_slice(&key_bytes)
                .expect("valid worker key");
            sign_tx_with_key(&key, any, sequence)
        };
        let txhash = tx_hash_hex(&tx_bytes);
        stats.offered += 1;

        let resp = match client
            .broadcast_tx(BroadcastTxRequest {
                tx_bytes,
                mode: 1,
            })
            .await
        {
            Ok(r) => r.into_inner().tx_response,
            Err(_) => {
                stats.rejected += 1;
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                continue;
            }
        };
        let Some(resp) = resp else {
            stats.rejected += 1;
            continue;
        };
        if resp.code != 0 {
            // Admission rejection — the shed-load signal itself.
            stats.rejected += 1;
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            continue;
        }

        // Commit-wait with a 20s ceiling — beyond that the tx is counted
        // timed out rather than blocking the worker forever.
        let commit_deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let committed = loop {
            match client.get_tx(GetTxRequest { hash: txhash.clone() }).await {
                Ok(r) => break r.into_inner().tx_response.is_some(),
                Err(s) if s.code() == tonic::Code::NotFound => {
                    if std::time::Instant::now() >= commit_deadline {
                        break false;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                Err(_) => break false,
            }
        };
        if committed {
            stats.committed += 1;
            stats
                .latencies
                .push(send_start.elapsed().as_secs_f64() * 1000.0);
        } else {
            stats.timed_out += 1;
        }
        // Either way the sequence may or may not have advanced — pessimistic
        // increment: if the tx never landed, later check_tx rejections capture
        // the drift cost in the rejected counter; if it did land we are in sync.
        sequence += 1;

        // Pace to the target interval: if the commit-wait consumed the whole
        // interval the worker is saturated and the offered rate sags below
        // target — exactly the gate signal the harness measures.
        let elapsed = send_start.elapsed();
        if elapsed < interval {
            tokio::time::sleep(interval - elapsed).await;
        }
    }
    stats
}

async fn cmd_bench_load(
    grpc_addr: &str,
    accounts: u64,
    rates_csv: &str,
    window_secs: u64,
    fund_amount: u128,
) -> Result<(), Box<dyn std::error::Error>> {
    let rates: Vec<f64> = rates_csv
        .split(',')
        .map(|s| {
            s.trim()
                .parse::<f64>()
                .map_err(|_| format!("invalid rate in --rates: {s}"))
        })
        .collect::<Result<_, _>>()?;
    if rates.is_empty() || accounts == 0 {
        return Err("--rates must be non-empty and --accounts > 0".into());
    }

    eprintln!(
        "load-gate: accounts={accounts} rates={rates_csv} window={window_secs}s fund={fund_amount}"
    );

    // ---- phase 1: fund the children (serial, commit-waiting) ----
    let deployer = deployer_address().to_string();
    let mut deployer_seq = query_account_sequence(grpc_addr, &deployer).await?;
    let channel = connect(grpc_addr).await?;
    {
        let mut client = TxServiceClient::new(channel.clone())
            .max_decoding_message_size(10 * 1024 * 1024)
            .max_encoding_message_size(10 * 1024 * 1024);
        for i in 0..accounts {
            let msg = MsgSend {
                from_address: deployer.clone(),
                to_address: load_child_addr(i),
                amount: vec![ProtoCoin {
                    denom: "ujclaw".to_string(),
                    amount: fund_amount.to_string(),
                }],
            };
            let any = cosmrs::Any {
                type_url: TYPE_URL_MSG_SEND.to_string(),
                value: msg.encode_to_vec(),
            };
            let tx_bytes = sign_tx(any, deployer_seq);
            let txhash = tx_hash_hex(&tx_bytes);
            let resp = client
                .broadcast_tx(BroadcastTxRequest {
                    tx_bytes,
                    mode: 1,
                })
                .await?
                .into_inner()
                .tx_response
                .ok_or("fund broadcast: no tx_response")?;
            if resp.code != 0 {
                return Err(format!(
                    "fund tx for child {i} rejected: code={} log={}",
                    resp.code, resp.raw_log
                )
                .into());
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                match client.get_tx(GetTxRequest { hash: txhash.clone() }).await {
                    Ok(_) => break,
                    Err(s) if s.code() == tonic::Code::NotFound => {
                        if std::time::Instant::now() >= deadline {
                            return Err(format!("fund tx for child {i} not committed in 30s").into());
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    }
                    Err(s) => return Err(s.into()),
                }
            }
            deployer_seq += 1;
            eprintln!("load-gate: funded child {i} ({})", load_child_addr(i));
        }
    }

    // ---- phase 2+3: ramp + report ----
    let window = std::time::Duration::from_secs(window_secs);
    let mut best_gate: f64 = 0.0;
    for rate in &rates {
        let per_worker = rate / accounts as f64;
        let interval = std::time::Duration::from_secs_f64(1.0 / per_worker);

        // Resolve worker sequences fresh at each step — rejects/timeouts in
        // the previous step may have drifted them.
        let mut handles = Vec::new();
        for i in 0..accounts {
            let addr = load_child_addr(i);
            let seq = match query_account_sequence(grpc_addr, &addr).await {
                Ok(s) => s,
                Err(_) => 0,
            };
            // The child key IS its sha256 seed — derive the bytes directly
            // (same derivation as load_child_key) rather than extracting.
            let key_bytes: [u8; 32] =
                Sha256::digest(format!("junoclaw-loadgate-child-{i}").as_bytes()).into();
            let ch = channel.clone();
            handles.push(tokio::spawn(load_worker(ch, key_bytes, addr, seq, interval, window)));
        }

        let mut offered = 0u64;
        let mut committed = 0u64;
        let mut rejected = 0u64;
        let mut timed_out = 0u64;
        let mut latencies: Vec<f64> = Vec::new();
        for h in handles {
            let s = h.await?;
            offered += s.offered;
            committed += s.committed;
            rejected += s.rejected;
            timed_out += s.timed_out;
            latencies.extend(s.latencies);
        }
        latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

        let inclusion = if offered > 0 {
            committed as f64 / offered as f64 * 100.0
        } else {
            0.0
        };
        let achieved = committed as f64 / window_secs as f64;
        println!(
            "STEP rate={rate:.0} offered={offered} committed={committed} rejected={rejected} \
             timeouts={timed_out} inclusion={inclusion:.1}% achieved_tps={achieved:.1} \
             p50ms={:.0} p95ms={:.0} p99ms={:.0} maxms={:.0}",
            percentile(&latencies, 0.50),
            percentile(&latencies, 0.95),
            percentile(&latencies, 0.99),
            latencies.last().copied().unwrap_or(0.0),
        );
        if inclusion >= 95.0 {
            best_gate = best_gate.max(*rate);
        }
    }
    println!(
        "LOAD-GATE verdict: sustained inclusion >=95% up to {best_gate:.0} tx/s offered \
         (accounts={accounts}, window={window_secs}s)"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Subcommand: simulate — dry-run a MsgSend (cosmos.tx.v1beta1.Service/Simulate)
// ---------------------------------------------------------------------------

/// Builds the exact same signed MsgSend as `send` but submits it to
/// `Service/Simulate` instead of `BroadcastTx`. Reports gas_info + result;
/// nothing is committed and the mempool is untouched, so this is safe to
/// hammer against a live node.
async fn cmd_simulate(
    grpc_addr: &str,
    to: &str,
    amount: u128,
    denom: &str,
    explicit_sequence: Option<u64>,
) -> Result<(), Box<dyn std::error::Error>> {
    let sender = deployer_address().to_string();
    println!("Deployer address: {}", sender);

    let sequence = match explicit_sequence {
        Some(seq) => {
            println!("Using explicit sequence: {}", seq);
            seq
        }
        None => query_account_sequence(grpc_addr, &sender).await?,
    };
    println!("Account sequence: {}", sequence);

    let msg = MsgSend {
        from_address: sender.clone(),
        to_address: to.to_string(),
        amount: vec![ProtoCoin {
            denom: denom.to_string(),
            amount: amount.to_string(),
        }],
    };
    let proto_bytes = msg.encode_to_vec();
    let cosmrs_any = cosmrs::Any {
        type_url: TYPE_URL_MSG_SEND.to_string(),
        value: proto_bytes,
    };

    let tx_bytes = sign_tx(cosmrs_any, sequence);
    println!("Signed tx size: {} bytes", tx_bytes.len());

    let channel = connect(grpc_addr).await?;
    let mut client = TxServiceClient::new(channel)
        .max_decoding_message_size(10 * 1024 * 1024)
        .max_encoding_message_size(10 * 1024 * 1024);

    let response = client
        .simulate(SimulateRequest {
            tx_bytes,
            ..Default::default()
        })
        .await?;
    let sim = response.into_inner();

    if let Some(gas) = sim.gas_info {
        println!("gas_wanted: {}", gas.gas_wanted);
        println!("gas_used:   {}", gas.gas_used);
    } else {
        println!("no gas_info in response");
    }
    match sim.result {
        Some(res) => {
            if !res.log.is_empty() {
                println!("log: {}", res.log);
            } else {
                println!("log: <empty> (success)");
            }
            for ev in &res.events {
                println!("event: {}", ev.r#type);
                for attr in &ev.attributes {
                    println!("  {}={}", attr.key, attr.value);
                }
            }
        }
        None => println!("no result in response"),
    }
    println!("Simulation complete — nothing committed");
    Ok(())
}

// ---------------------------------------------------------------------------
// Subcommand: get-tx (cosmos.tx.v1beta1.Service/GetTx)
// ---------------------------------------------------------------------------

async fn cmd_get_tx(
    grpc_addr: &str,
    hash: &str,
    wait_secs: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let channel = connect(grpc_addr).await?;
    let mut client = TxServiceClient::new(channel)
        .max_decoding_message_size(10 * 1024 * 1024)
        .max_encoding_message_size(10 * 1024 * 1024);

    // Q7: --wait polls until the tx is committed (or the timeout expires).
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs(wait_secs);
    let result = loop {
        match client
            .get_tx(GetTxRequest {
                hash: hash.to_string(),
            })
            .await
        {
            Ok(r) => break r.into_inner(),
            Err(s)
                if s.code() == tonic::Code::NotFound && wait_secs > 0 =>
            {
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "tx {} not committed after {}s",
                        hash, wait_secs
                    )
                    .into());
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            Err(s) => return Err(s.into()),
        }
    };

    match result.tx_response {
        Some(resp) => {
            println!("txhash: {}", resp.txhash);
            println!("height: {}", resp.height);
            println!("code: {}", resp.code);
            println!("gas_wanted: {}", resp.gas_wanted);
            println!("gas_used: {}", resp.gas_used);
            println!("raw_log: {}", resp.raw_log);
            for ev in &resp.events {
                println!("event: {}", ev.r#type);
            }
        }
        None => println!("GetTx returned no tx_response for hash {}", hash),
    }
    // Decoded tx body (Q3) — message type URLs for relayer verification.
    if let Some(tx) = &result.tx {
        if let Some(body) = &tx.body {
            println!("messages: {}", body.messages.len());
            for m in &body.messages {
                println!("  msg: {}", m.type_url);
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Subcommand: block (layer.lightclient.v1.Query/Block)
// ---------------------------------------------------------------------------

/// Fetch a finalized block and print SHA-256 fingerprints of its proposal,
/// certificate, and payload bytes. Comparing the fingerprint line across
/// seats is the T7 determinism check: identical hashes => identical block
/// => identical applied state (the app_hash commits to the post-state).
async fn cmd_block(
    grpc_addr: &str,
    height: u64,
    dump: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let channel = connect(grpc_addr).await?;
    let mut client = LightClientQueryClient::new(channel)
        .max_decoding_message_size(10 * 1024 * 1024)
        .max_encoding_message_size(10 * 1024 * 1024);

    let resp = client
        .block(QueryBlockRequest { height })
        .await?
        .into_inner();

    println!("block height: {}", resp.height);
    println!("timestamp_nanos: {}", resp.timestamp_nanos);
    println!("proposal_len: {}", resp.proposal_bytes.len());
    println!(
        "proposal_sha256: {}",
        hex::encode(Sha256::digest(&resp.proposal_bytes))
    );
    println!("certificate_len: {}", resp.certificate_bytes.len());
    println!(
        "certificate_sha256: {}",
        hex::encode(Sha256::digest(&resp.certificate_bytes))
    );
    println!("payload_len: {}", resp.payload_bytes.len());
    println!(
        "payload_sha256: {}",
        hex::encode(Sha256::digest(&resp.payload_bytes))
    );
    if dump {
        println!("proposal_hex: {}", hex::encode(&resp.proposal_bytes));
        println!("certificate_hex: {}", hex::encode(&resp.certificate_bytes));
        println!("payload_hex: {}", hex::encode(&resp.payload_bytes));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Subcommand: query (SmartContractState)
// ---------------------------------------------------------------------------

/// Re-encode a bech32 address under a different HRP, preserving the
/// account bytes (checksum recomputed by the encoder). Used for the
/// juno1 -> jclaw1 cutover: the same account, a different spelling.
fn respell_addr(addr: &str, hrp: &str) -> Result<String, Box<dyn std::error::Error>> {
    use std::str::FromStr;
    let parsed = AccountId::from_str(addr)?;
    let out = AccountId::new(hrp, &parsed.to_bytes())?;
    Ok(out.to_string())
}

async fn query_smart_raw(
    grpc_addr: &str,
    contract: &str,
    query_msg: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let req = QuerySmartContractStateRequest {
        address: contract.to_string(),
        query_data: query_msg.as_bytes().to_vec(),
    };

    let channel = connect(grpc_addr).await?;
    let mut grpc_client: tonic::client::Grpc<Channel> = tonic::client::Grpc::new(channel);
    grpc_client.ready().await.map_err(|e| {
        format!("gRPC channel not ready: {}", e)
    })?;

    let path: http::uri::PathAndQuery = "/cosmwasm.wasm.v1.Query/SmartContractState"
        .parse()
        .expect("valid path");
    let codec: ProstCodec<QuerySmartContractStateRequest, QuerySmartContractStateResponse> =
        ProstCodec::default();
    let response = grpc_client.unary(Request::new(req), path, codec).await?;

    let result = response.into_inner();
    Ok(String::from_utf8_lossy(&result.data).to_string())
}

async fn cmd_query_smart(
    grpc_addr: &str,
    contract: &str,
    query_msg: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    eprintln!("[debug] query_data bytes ({}): {:?}", query_msg.len(), query_msg);
    let data_str = query_smart_raw(grpc_addr, contract, query_msg).await?;
    println!("SmartContractState result: {}", data_str);
    Ok(())
}

// ---------------------------------------------------------------------------
// Subcommands: respell / era (bech32 cutover helpers, rc21)
// ---------------------------------------------------------------------------

/// `respell --address <bech32> --hrp <hrp>` — print the same account
/// under the requested HRP. Idempotent for an already-matching prefix.
fn cmd_respell(addr: &str, hrp: &str) -> Result<(), Box<dyn std::error::Error>> {
    println!("{}", respell_addr(addr, hrp)?);
    Ok(())
}

/// `era --contract <addr> [--grpc host]` — print "jclaw" if the chain
/// accepts the jclaw1 spelling of the given contract (post-cutover),
/// "juno" otherwise. Deterministic era probe for the endorser kit:
/// pre-cutover the app rejects a jclaw1 contract address on parse;
/// post-cutover the smart query executes normally.
async fn cmd_era(grpc_addr: &str, contract: &str) -> Result<(), Box<dyn std::error::Error>> {
    let jclaw = respell_addr(contract, "jclaw")?;
    let msg = r#"{"list_attestations":{"status":"pending","limit":1}}"#;
    match query_smart_raw(grpc_addr, &jclaw, msg).await {
        Ok(data) if data.contains("attestations") => println!("jclaw"),
        _ => println!("juno"),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Subcommand: contracts-by-code (ContractsByCode)
// ---------------------------------------------------------------------------

async fn cmd_contracts_by_code(
    grpc_addr: &str,
    code_id: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let req = QueryContractsByCodeRequest {
        code_id,
        pagination: None,
    };

    let channel = connect(grpc_addr).await?;
    let mut grpc_client: tonic::client::Grpc<Channel> = tonic::client::Grpc::new(channel);
    grpc_client.ready().await.map_err(|e| {
        format!("gRPC channel not ready: {}", e)
    })?;

    let path: http::uri::PathAndQuery = "/cosmwasm.wasm.v1.Query/ContractsByCode"
        .parse()
        .expect("valid path");
    let codec: ProstCodec<QueryContractsByCodeRequest, QueryContractsByCodeResponse> =
        ProstCodec::default();
    let response = grpc_client.unary(Request::new(req), path, codec).await?;

    let result = response.into_inner();
    if result.contracts.is_empty() {
        println!("No contracts found for code_id={}", code_id);
    } else {
        for addr in &result.contracts {
            println!("contract: {}", addr);
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Subcommand: code-info (Code)
// ---------------------------------------------------------------------------

async fn cmd_code_info(
    grpc_addr: &str,
    code_id: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let req = QueryCodeRequest { code_id };

    let channel = connect(grpc_addr).await?;
    let mut grpc_client: tonic::client::Grpc<Channel> = tonic::client::Grpc::new(channel)
        .max_decoding_message_size(10 * 1024 * 1024)
        .max_encoding_message_size(10 * 1024 * 1024);
    grpc_client.ready().await.map_err(|e| {
        format!("gRPC channel not ready: {}", e)
    })?;

    let path: http::uri::PathAndQuery = "/cosmwasm.wasm.v1.Query/Code"
        .parse()
        .expect("valid path");
    let codec: ProstCodec<QueryCodeRequest, QueryCodeResponse> =
        ProstCodec::default();
    let response = grpc_client.unary(Request::new(req), path, codec).await?;

    let result = response.into_inner();
    match result.code_info {
        Some(info) => {
            println!("code_id={} creator={} data_hash={} wasm_bytes={}",
                info.code_id, info.creator, hex::encode(&info.data_hash), result.data.len());
        }
        None => println!("No CodeInfo for code_id={} (wasm_bytes={})", code_id, result.data.len()),
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Subcommand: balance (AllBalances)
// ---------------------------------------------------------------------------

async fn cmd_query_balance(
    grpc_addr: &str,
    address: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let req = QueryAllBalancesRequest {
        address: address.to_string(),
        pagination: None,
    };

    let channel = connect(grpc_addr).await?;
    let mut grpc_client: tonic::client::Grpc<Channel> = tonic::client::Grpc::new(channel);
    grpc_client.ready().await.map_err(|e| {
        format!("gRPC channel not ready: {}", e)
    })?;

    let path: http::uri::PathAndQuery = "/cosmos.bank.v1beta1.Query/AllBalances"
        .parse()
        .expect("valid path");
    let codec: ProstCodec<QueryAllBalancesRequest, QueryAllBalancesResponse> =
        ProstCodec::default();
    let response = grpc_client.unary(Request::new(req), path, codec).await?;

    let result = response.into_inner();
    if result.balances.is_empty() {
        println!("Balance: [] (no funds or account not found)");
    } else {
        for coin in &result.balances {
            println!("Balance: {} {}", coin.amount, coin.denom);
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Main entry point
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Error: {}", e);
            print_usage();
            std::process::exit(1);
        }
    };

    let result: Result<(), Box<dyn std::error::Error>> = match args.subcommand.as_str() {
        "store-code" => {
            let wasm = args.wasm.unwrap_or_else(|| {
                eprintln!("Error: --wasm is required for store-code");
                std::process::exit(1);
            });
            cmd_store_code(&args.grpc, &wasm, args.sequence).await
        }
        "instantiate" => {
            let code_id = args.code_id.unwrap_or_else(|| {
                eprintln!("Error: --code-id is required for instantiate");
                std::process::exit(1);
            });
            let deployer = deployer_address().to_string();
            // If no --msg provided, auto-generate with gov_address for the root contract.
            let msg_resolved = if args.msg.is_empty() || args.msg == "{}" {
                format!(r#"{{"gov_address":"{}"}}"#, deployer)
            } else {
                args.msg
            };
            cmd_instantiate(&args.grpc, code_id, &args.label, &msg_resolved, args.admin, args.sequence).await
        }
        "execute" => {
            let contract = args.contract.unwrap_or_else(|| {
                eprintln!("Error: --contract is required for execute");
                std::process::exit(1);
            });
            let msg = if args.msg.is_empty() {
                eprintln!("Error: --msg is required for execute");
                std::process::exit(1);
            } else {
                args.msg
            };
            let funds = args
                .amount
                .map(|a| (a, args.denom.clone()));
            cmd_execute(&args.grpc, &contract, &msg, funds, args.sequence).await
        }
        "migrate" => {
            let contract = args.contract.unwrap_or_else(|| {
                eprintln!("Error: --contract is required for migrate");
                std::process::exit(1);
            });
            let code_id = args.code_id.unwrap_or_else(|| {
                eprintln!("Error: --code-id is required for migrate");
                std::process::exit(1);
            });
            let msg = if args.msg.is_empty() { "{}".to_string() } else { args.msg };
            cmd_migrate(&args.grpc, &contract, code_id, &msg, args.sequence).await
        }
        "query" => {
            let contract = args.contract.unwrap_or_else(|| {
                eprintln!("Error: --contract is required for query");
                std::process::exit(1);
            });
            let msg = if args.msg.is_empty() { "{}".to_string() } else { args.msg };
            cmd_query_smart(&args.grpc, &contract, &msg).await
        }
        "respell" => {
            let address = args.address.unwrap_or_else(|| {
                eprintln!("Error: --address is required for respell");
                std::process::exit(1);
            });
            let hrp = args.hrp.unwrap_or_else(|| {
                eprintln!("Error: --hrp is required for respell");
                std::process::exit(1);
            });
            cmd_respell(&address, &hrp)
        }
        "era" => {
            let contract = args.contract.unwrap_or_else(|| {
                eprintln!("Error: --contract is required for era");
                std::process::exit(1);
            });
            cmd_era(&args.grpc, &contract).await
        }
        "contracts-by-code" => {
            let code_id = args.code_id.unwrap_or_else(|| {
                eprintln!("Error: --code-id is required for contracts-by-code");
                std::process::exit(1);
            });
            cmd_contracts_by_code(&args.grpc, code_id).await
        }
        "code-info" => {
            let code_id = args.code_id.unwrap_or_else(|| {
                eprintln!("Error: --code-id is required for code-info");
                std::process::exit(1);
            });
            cmd_code_info(&args.grpc, code_id).await
        }
        "send" => {
            let to = args.to.unwrap_or_else(|| {
                eprintln!("Error: --to is required for send");
                std::process::exit(1);
            });
            let amount_str = args.amount.unwrap_or_else(|| {
                eprintln!("Error: --amount is required for send");
                std::process::exit(1);
            });
            let amount: u128 = amount_str.parse().unwrap_or_else(|_| {
                eprintln!("Error: invalid --amount: {}", amount_str);
                std::process::exit(1);
            });
            cmd_send(&args.grpc, &to, amount, &args.denom, args.sequence).await
        }
        "simulate" => {
            let to = args.to.unwrap_or_else(|| {
                eprintln!("Error: --to is required for simulate");
                std::process::exit(1);
            });
            let amount_str = args.amount.unwrap_or_else(|| {
                eprintln!("Error: --amount is required for simulate");
                std::process::exit(1);
            });
            let amount: u128 = amount_str.parse().unwrap_or_else(|_| {
                eprintln!("Error: invalid --amount: {}", amount_str);
                std::process::exit(1);
            });
            cmd_simulate(&args.grpc, &to, amount, &args.denom, args.sequence).await
        }
        "get-tx" => {
            let hash = args.hash.unwrap_or_else(|| {
                eprintln!("Error: --hash is required for get-tx");
                std::process::exit(1);
            });
            cmd_get_tx(&args.grpc, &hash, args.wait.unwrap_or(0)).await
        }
        "block" => {
            let height = args.height.unwrap_or_else(|| {
                eprintln!("Error: --height is required for block");
                std::process::exit(1);
            });
            cmd_block(&args.grpc, height, args.dump).await
        }
        "broadcast" => {
            let tx_hex = args.tx_hex.unwrap_or_else(|| {
                eprintln!("Error: --tx-hex or --tx-file is required for broadcast");
                std::process::exit(1);
            });
            cmd_broadcast(&args.grpc, &tx_hex).await
        }
        "bench" => {
            let kind = args.kind.unwrap_or_else(|| {
                eprintln!("Error: --kind is required for bench (bank|bud1|bud2|bud3|bud5)");
                std::process::exit(1);
            });
            let amount: u128 = args
                .amount
                .as_deref()
                .unwrap_or("1")
                .parse()
                .unwrap_or_else(|_| {
                    eprintln!("Error: invalid --amount: {}", args.amount.as_deref().unwrap_or(""));
                    std::process::exit(1);
                });
            cmd_bench(
                &args.grpc,
                &kind,
                args.count.unwrap_or(100),
                args.contract,
                args.to,
                amount,
            )
            .await
        }
        "bench-load" => {
            cmd_bench_load(
                &args.grpc,
                args.accounts.unwrap_or(16),
                args.rates.as_deref().unwrap_or("5,10,20,40"),
                args.window_secs.unwrap_or(30),
                args.amount
                    .as_deref()
                    .unwrap_or("1000000000")
                    .parse()
                    .unwrap_or_else(|_| {
                        eprintln!("Error: invalid --amount for fund");
                        std::process::exit(1);
                    }),
            )
            .await
        }
        "balance" => {
            let addr = args
                .address
                .unwrap_or_else(|| deployer_address().to_string());
            println!("Querying balance for: {}", addr);
            cmd_query_balance(&args.grpc, &addr).await
        }
        "derive-address" => {
            let pk_hex = args.pubkey.unwrap_or_else(|| {
                eprintln!("Error: --pubkey <33-byte compressed hex> is required");
                std::process::exit(1);
            });
            cmd_derive_address(&pk_hex)
        }
        sub => {
            eprintln!("Unknown subcommand: {}", sub);
            print_usage();
            std::process::exit(1);
        }
    };

    if let Err(e) = result {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }
}
