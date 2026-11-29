//! End-to-end rehearsal of the juno1 -> jclaw1 cutover at
//! BECH32_REENCODE_HEIGHT on a real app with real wasm storage:
//!
//! 1. genesis + contract deployment under the juno1 era (root's GOV and
//!    cw20 balance keys land in storage as `juno1…` strings — exactly the
//!    state that can never be fixed by migrate/redeploy on mainnet)
//! 2. the block at BECH32_REENCODE_HEIGHT fires the storage rewrite
//!    inside finalize_block — the production code path
//! 3. post-cutover: jclaw1 encoding, cw20 balances still reachable
//!    (string-as-key rewrite), root gov compare works (stored juno1
//!    gov_address was rewritten to jclaw1)
//! 4. restart from committed state keeps jclaw mode via the marker
//! 5. a second pass is marker-gated: zero rewrites
//!
//! The jclaw_mode flag is process-global: run this file single-threaded
//! (`cargo test bech32_cutover -- --test-threads=1`) so no parallel test
//! can flip it mid-rehearsal.

use cosmwasm_std::{coin, coins, to_json_binary, to_json_vec, Binary, BlockInfo, Uint128};
use cw20::Cw20Coin;
use layer_std::{AccountId, GasMeter, WasmMsg};
use layer_storage::{Item, MemoryStore, PersistentStorage, Transaction};

use crate::app::App;
use crate::genesis::{BankAccount, GenesisState, WasmParams};
use crate::testing::utils::*;
use crate::wasm::bech32_migrate;
use crate::wasm::root_account;
use crate::{AppConfig, StateMachine};

const DENOM: &str = "ujclaw";
const CW20_BASE: &[u8] = include_bytes!("../../fixtures/cw20_base.wasm");

fn genesis(gov: &AccountId, funded: &[&AccountId]) -> GenesisState {
    GenesisState {
        bank: funded
            .iter()
            .map(|a| BankAccount {
                address: a.to_string(),
                balance: coins(100_000_000, DENOM),
            })
            .collect(),
        wasm: WasmParams {
            gov_account: gov.to_string(),
        },
    }
}

fn cw20_balance(app: &TestApp, contract: &AccountId, address: &str) -> Uint128 {
    let msg = cw20::Cw20QueryMsg::Balance {
        address: address.to_string(),
    };
    let cw20::BalanceResponse { balance } = app.query_wasm(contract, &msg).unwrap();
    balance
}

#[test]
fn bech32_cutover_rehearsal() {
    layer_std::set_jclaw_mode(false);

    let gov_key = PrivateKey::random();
    let gov = gov_key.account_id();
    let sender_key = PrivateKey::random();
    let sender = sender_key.account_id();
    let rcpt = AccountId::unchecked("cutover rcpt");

    // Legacy era: every render is juno1 — this is what lands in genesis
    // params, contract storage keys and values.
    let gov_juno = gov.to_string();
    let sender_juno = sender.to_string();
    assert!(gov_juno.starts_with("juno1"), "legacy era: {gov_juno}");
    assert!(sender_juno.starts_with("juno1"), "legacy era: {sender_juno}");

    let path = prepare_cache("/tmp/slay3r/bech32-cutover");
    let mut app = TestApp::new(path);
    app.init(&genesis(&gov, &[&gov, &sender]), "cutover-chain");

    // Store + instantiate cw20 under the legacy era. initial_balances
    // keys embed `juno1…` strings — the un-migratable class.
    let store = TxBuilder::new()
        .with_msg(WasmMsg::StoreCode {
            sender: sender.clone(),
            code: CW20_BASE.into(),
        })
        .with_signer(&sender_key, 0)
        .with_fee(10_000_000, coin(500_000, DENOM));
    let mut res = app.block(&[store]);
    assert_block_success(&res, 1);
    let events = msg_events(&res[0], 0);
    let code_id: u64 = event_value(events, "store_code", "code_id")
        .unwrap()
        .parse()
        .unwrap();

    let init_msg = cw20_base::msg::InstantiateMsg {
        name: "cutover".into(),
        symbol: "CUT".into(),
        decimals: 6,
        initial_balances: vec![
            Cw20Coin {
                address: sender_juno.clone(),
                amount: Uint128::new(50_000_000),
            },
            Cw20Coin {
                address: rcpt.to_string(),
                amount: Uint128::new(7_000_000),
            },
        ],
        mint: None,
        marketing: None,
    };
    let inst = TxBuilder::new()
        .with_msg(WasmMsg::Instantiate {
            sender: sender.clone(),
            admin: None,
            code_id,
            msg: to_json_vec(&init_msg).unwrap().into(),
            funds: vec![],
            label: "cutover token".into(),
        })
        .with_signer(&sender_key, 1)
        .with_fee(100_000, coin(5_000, DENOM));
    let mut res = app.block(&[inst]);
    assert_block_success(&res, 1);
    let events = msg_events(&res[0], 0);
    let contract = AccountId::parse_string(
        event_value(events, "instantiate", "_contract_address").unwrap(),
    )
    .unwrap();

    // Pre-cutover sanity: balances resolve under the juno1 spellings.
    assert_eq!(cw20_balance(&app, &contract, &sender_juno).u128(), 50_000_000);
    assert_eq!(cw20_balance(&app, &contract, &rcpt.to_string()).u128(), 7_000_000);

    // Jump the committed tip to just below the cutover height by writing
    // LAST_BLOCK directly, then reload so in-memory state reflects it.
    let h = bech32_migrate::BECH32_REENCODE_HEIGHT;
    {
        let info = app.app.info().unwrap().clone();
        let mut writer = app.app.storage.writer();
        let meter = GasMeter::infinite();
        Item::<BlockInfo>::new("_last_block")
            .save(
                &mut writer,
                &meter,
                &BlockInfo {
                    height: h - 1,
                    time: info.time,
                    chain_id: info.chain_id,
                },
            )
            .unwrap();
        writer.commit(&meter).unwrap();
    }
    app.app.load_from_storage().unwrap();
    assert!(!layer_std::jclaw_mode(), "must still be legacy before H");

    // THE UPGRADE BLOCK: finalize_block at H runs the migration inside
    // the same commit — the exact production path.
    app.block(&[]);
    assert_eq!(app.height(), h);
    assert!(layer_std::jclaw_mode(), "cutover block must activate jclaw");

    let sender_jclaw = sender.to_string();
    let gov_jclaw = gov.to_string();
    assert!(sender_jclaw.starts_with("jclaw1"));
    assert!(gov_jclaw.starts_with("jclaw1"));

    // cw20 balances reachable under the new spelling — the stored
    // `balances<juno1…>` keys must have been rewritten to jclaw1. If the
    // rewrite had not fired these would return 0 (key miss).
    assert_eq!(cw20_balance(&app, &contract, &sender_jclaw).u128(), 50_000_000);
    assert_eq!(cw20_balance(&app, &contract, &rcpt.to_string()).u128(), 7_000_000);

    // Root gov surface: GOV was stored as `juno1…` at genesis; post-H
    // info.sender renders `jclaw1…`. Only a rewritten stored string
    // passes `ensure_eq!(info.sender, gov)` inside the contract.
    let root = root_account();
    let promote = format!(
        r#"{{"promote_contract":{{"contract_address":"{}"}}}}"#,
        contract
    );
    let tx = TxBuilder::new()
        .with_msg(WasmMsg::Execute {
            sender: gov.clone(),
            contract_addr: root.clone(),
            msg: Binary::from(promote.into_bytes()),
            funds: vec![],
        })
        .with_signer(&gov_key, 0)
        .with_fee(100_000, coin(5_000, DENOM));
    let res = app.block(&[tx]);
    assert_block_success(&res, 1);

    // And undo it — a second gov op at seq 1.
    let demote = format!(
        r#"{{"demote_contract":{{"contract_address":"{}"}}}}"#,
        contract
    );
    let tx = TxBuilder::new()
        .with_msg(WasmMsg::Execute {
            sender: gov.clone(),
            contract_addr: root,
            msg: Binary::from(demote.into_bytes()),
            funds: vec![],
        })
        .with_signer(&gov_key, 1)
        .with_fee(100_000, coin(5_000, DENOM));
    let res = app.block(&[tx]);
    assert_block_success(&res, 1);

    // Post-cutover transfer: info.sender is jclaw1; the cw20 updates
    // jclaw1-keyed balances — must line up with rewritten storage keys.
    let tx = TxBuilder::new()
        .with_msg(WasmMsg::Execute {
            sender: sender.clone(),
            contract_addr: contract.clone(),
            msg: to_json_binary(&cw20::Cw20ExecuteMsg::Transfer {
                recipient: rcpt.to_string(),
                amount: Uint128::new(10_000_000),
            })
            .unwrap(),
            funds: vec![],
        })
        .with_signer(&sender_key, 2);
    let res = app.block(&[tx]);
    assert_block_success(&res, 1);
    assert_eq!(cw20_balance(&app, &contract, &sender_jclaw).u128(), 40_000_000);
    assert_eq!(cw20_balance(&app, &contract, &rcpt.to_string()).u128(), 17_000_000);

    // Legacy spellings still parse on the input side (dual-accept) but
    // `addr_validate` is input-preserving — no normalization. The juno1
    // spelling therefore misses the rewritten `balances<jclaw1…>` keys:
    // parses fine, resolves to nothing. Post-cutover clients must use
    // jclaw1 spellings for storage-keyed lookups.
    assert_eq!(cw20_balance(&app, &contract, &sender_juno).u128(), 0);

    // Restart path: force mode off, reload committed state — the
    // migration marker must re-activate jclaw mode by itself.
    layer_std::set_jclaw_mode(false);
    let storage = app.app.copy_storage_to_memory();
    let logic = StateMachine::new(&AppConfig::new(path));
    let mut app2 = App::<MemoryStore>::new(storage, logic);
    app2.load_from_storage().unwrap();
    assert!(
        layer_std::jclaw_mode(),
        "migration marker must re-activate jclaw mode after restart"
    );
    let app2 = TestApp { app: app2 };
    assert_eq!(cw20_balance(&app2, &contract, &sender_jclaw).u128(), 40_000_000);

    // Idempotence: a second pass is marker-gated — zero rewrites.
    let mut writer = app.app.storage.writer();
    let stats = bech32_migrate::run(&mut writer, h).unwrap();
    assert_eq!(stats.keys_rewritten, 0);
    assert_eq!(stats.values_rewritten, 0);
    assert_eq!(stats.addrs_reencoded, 0);
    writer.commit(&GasMeter::infinite()).unwrap();
}
