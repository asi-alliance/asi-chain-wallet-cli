//! Exercise the real CLI against a prefixed HTTP gateway with fresh wallet keys.
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use node_cli::utils::CryptoUtils;
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, process::Command, task::JoinHandle};

const AMOUNT: &str = "100000000000000000000";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Case {
    Paid,
    LostResponse,
    WrongGenesis,
    NoHeadroom,
    WrongAuthority,
    NoBalance,
    WrongPostState,
    WrongReceipt,
    WrongOrder,
    NotRun,
    Failed,
    NoReply,
    Refused,
    Delayed,
    MissingFinality,
    Unfinalized,
    SameBlock,
    Pruned,
    PrunedRefused,
    PrunedMissing,
    PrunedWrongId,
    PrunedWrongOrder,
    PrunedSameBlock,
}

struct Gateway {
    case: Case,
    submits: Mutex<Vec<Value>>,
    reads: Mutex<Vec<Value>>,
}

async fn route(
    State(gateway): State<Arc<Gateway>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    use Case::*;
    let case = gateway.case;
    let path = uri.path();
    let validator = path.starts_with("/validator/");
    let genesis = "a".repeat(64);
    let order = "b".repeat(64);
    let finalized = "c".repeat(64);
    let value = match (method, path) {
        (Method::GET, "/api/status" | "/validator/api/status") => json!({
            "networkId":"mock","shardId":"shard","nativeTokenSymbol":"ASI",
            "casperProtocolVersion":7,"accountingAuthorityVersion":if case==WrongAuthority {7} else {8},
            "nativeTokenDecimals":18, "lastFinalizedBlockNumber":42,
            "isReady":true,"isValidator":validator,"isReadOnly":!validator,
            "maxPhloLimit":25000,"minPhloPrice":"1"
        }),
        (Method::GET, "/api/blocks/0/0" | "/validator/api/blocks/0/0") => {
            let hash = if validator && case == WrongGenesis {
                &order
            } else {
                &genesis
            };
            json!([{"blockInfo":{"blockNumber":0,"blockHash":hash}}])
        }
        (Method::GET, "/api/last-finalized-block") => match case {
            MissingFinality => json!({"blockHash":finalized}),
            Unfinalized => json!({"blockInfo":{"blockHash":finalized, "isFinalized":false}}),
            SameBlock | PrunedSameBlock => {
                json!({"blockHash":order.to_uppercase(), "isFinalized":true})
            }
            _ => json!({"blockInfo":{"blockHash":finalized, "isFinalized":true}}),
        },
        (Method::POST, "/api/explore-deploy-by-block-hash") => {
            let query: Value = serde_json::from_slice(&body).unwrap();
            assert!(query["term"].as_str().unwrap().contains("rho:rev:wallet"));
            assert_eq!(query["blockHash"], finalized);
            assert_eq!(query["usePreStateHash"], false);
            let block = if case == WrongPostState {
                order
            } else {
                finalized
            };
            let expr = match case {
                NoBalance => json!([]),
                NoHeadroom => json!([{"ExprBigInt":{"data":AMOUNT}}]),
                _ => json!([{"ExprBigInt":{"data":"200000000000000000000"}}]),
            };
            json!({"block":{"blockHash":block},"expr":expr})
        }
        (Method::POST, "/validator/api/deploy") => {
            let signed: Value = serde_json::from_slice(&body).unwrap();
            let id = signed["signature"].as_str().unwrap().to_owned();
            gateway.submits.lock().unwrap().push(signed);
            if case == LostResponse {
                return StatusCode::BAD_GATEWAY.into_response();
            }
            json!(format!("Success! DeployId is: {id}"))
        }
        (Method::GET, _) if path.starts_with("/validator/api/deploy-finalization-status/") => {
            json!({"state":"Finalized","latest_block_hash":order,"rejection_count":0})
        }
        (Method::GET, _) if path.starts_with("/api/deploy/offered/") => {
            let id = path
                .strip_prefix("/api/deploy/offered/")
                .unwrap()
                .strip_suffix("/receipt")
                .unwrap();
            let outcome = match case {
                NotRun => "NotRun",
                Failed => "Exhausted",
                _ => "Completed",
            };
            let pruned = matches!(
                case,
                Pruned
                    | PrunedRefused
                    | PrunedMissing
                    | PrunedWrongId
                    | PrunedWrongOrder
                    | PrunedSameBlock
            );
            let receipt =
                (!pruned).then(|| json!({"outcome":outcome,"commPhlo":1,"computePhlo":100}));
            json!({
                "deployId": if matches!(case, WrongReceipt | PrunedWrongId) {"other"} else {id},
                "status": if pruned {"notRetained"} else {"executed"},
                "blockHash": if matches!(case, WrongOrder | PrunedWrongOrder) {genesis} else {order},
                "receipt": receipt
            })
        }
        (Method::POST, "/api/data-at-name-by-block-hash") => {
            let query: Value = serde_json::from_slice(&body).unwrap();
            let mut reads = gateway.reads.lock().unwrap();
            reads.push(query);
            let expr = if matches!(case, NoReply | PrunedMissing)
                || (case == Delayed && reads.len() == 1)
            {
                json!([])
            } else {
                json!([{"ExprBool":{"data": !matches!(case, Refused | PrunedRefused)}}])
            };
            json!({"block":{"blockHash":finalized},"expr":expr})
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    value.to_string().into_response()
}

struct Fixture {
    gateway: Arc<Gateway>,
    url: String,
    dir: tempfile::TempDir,
    to: String,
    server: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn new(case: Case) -> Self {
        let gateway = Arc::new(Gateway {
            case,
            submits: Mutex::default(),
            reads: Mutex::default(),
        });
        let app = Router::new().fallback(route).with_state(gateway.clone());
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let (secret, public) = CryptoUtils::generate_key_pair();
        let public = CryptoUtils::serialize_public_key(&public, false);
        let wallet = json!({
            "public_key":public,
            "private_key":CryptoUtils::serialize_private_key(&secret),
            "address":CryptoUtils::generate_vault_address(&public).unwrap()
        });
        std::fs::write(dir.path().join("wallet_info.json"), wallet.to_string()).unwrap();
        let (_, other) = CryptoUtils::generate_key_pair();
        let to =
            CryptoUtils::generate_vault_address(&CryptoUtils::serialize_public_key(&other, false))
                .unwrap();
        Self {
            gateway,
            url,
            dir,
            to,
            server,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_asi-chain-wallet-cli"));
        cmd.current_dir(self.dir.path())
            .env_clear()
            .args(args)
            .kill_on_drop(true)
            .env("PROTOCOL_VERSION", "7")
            .env("NETWORK_ID", "mock")
            .env("SHARD_ID", "shard")
            .env("GENESIS_HASH", "a".repeat(64))
            .env("OUTPUT_DIR", self.dir.path())
            .env("VALIDATOR_HTTP_URL", format!("{}/validator/", self.url))
            .env("OBSERVER_HTTP_URL", &self.url)
            .env("DEPLOY_MAX_WAIT_SECONDS", "5")
            .env("DEPLOY_CHECK_INTERVAL_SECONDS", "1");
        cmd
    }

    fn send(&self) -> Command {
        self.command(&["send", "--to", &self.to, "--amount", AMOUNT])
    }
}

async fn run(command: &mut Command, success: bool) -> String {
    let output = tokio::time::timeout(Duration::from_secs(12), command.output())
        .await
        .unwrap()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.success(), success, "{text}");
    text
}

#[tokio::test]
async fn exact_amount_and_delayed_reply_require_only_one_submission() {
    let f = Fixture::new(Case::Delayed).await;
    let balance = run(&mut f.command(&["balance"]), true).await;
    assert!(balance.contains("Wallet balance: 200000000000000000000 dust"));
    let text = run(
        f.send()
            .env("PHLO_PRICE", "100000000000")
            .env("PHLO_LIMIT", "20000"),
        true,
    )
    .await;
    assert!(text.contains("Transfer complete."));
    assert!(text.contains("maximum fee 2000000000000000 dust"));
    let submits = f.gateway.submits.lock().unwrap();
    assert_eq!(submits.len(), 1);
    let data = &submits[0]["data"];
    assert_eq!(data["shardId"], "shard");
    assert_eq!(data["validAfterBlockNumber"], 42);
    assert_eq!(data["phloLimit"], 20000);
    assert_eq!(data["phloPrice"], "100000000000");
    let term = data["term"].as_str().unwrap();
    assert!(term.contains("rho:rev:wallet"));
    assert!(term.contains(&format!("(*sender, \"{}\", {AMOUNT}n)", f.to)));
    let reads = f.gateway.reads.lock().unwrap();
    assert_eq!(reads.len(), 2);
    for read in reads.iter() {
        assert_eq!(
            read["name"]["UnforgDeploy"]["data"],
            submits[0]["signature"]
        );
        assert_eq!(read["usePreStateHash"], false);
        assert_eq!(read["blockHash"], "c".repeat(64));
    }
}

#[tokio::test]
async fn lost_response_keeps_the_id_for_read_only_reconciliation() {
    let f = Fixture::new(Case::LostResponse).await;
    let text = run(&mut f.send(), false).await;
    let id = f.gateway.submits.lock().unwrap()[0]["signature"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(text.contains(&format!("reconcile --deploy-id {id}")));
    std::fs::remove_file(f.dir.path().join("wallet_info.json")).unwrap();
    let result = run(&mut f.command(&["reconcile", "--deploy-id", &id]), true).await;
    assert!(result.contains("Positive deploy reply"));
    assert_eq!(f.gateway.submits.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn reject_unsafe_configuration_and_insufficient_fee_before_submitting() {
    use Case::*;
    for case in [
        WrongGenesis,
        WrongAuthority,
        NoHeadroom,
        NoBalance,
        WrongPostState,
        MissingFinality,
        Unfinalized,
    ] {
        let f = Fixture::new(case).await;
        run(&mut f.send(), false).await;
        assert!(f.gateway.submits.lock().unwrap().is_empty(), "{case:?}");
    }
    let f = Fixture::new(Paid).await;
    for (name, value) in [
        ("NETWORK_ID", "typo"),
        ("SHARD_ID", "other"),
        ("GENESIS_HASH", ""),
        ("PROTOCOL_VERSION", "77"),
        ("PHLO_LIMIT", "25001"),
        ("PHLO_PRICE", "0"),
        ("PHLO_PRICE", "18446744073709551615"),
    ] {
        run(f.send().env(name, value), false).await;
    }
    run(f.send().arg("--retry-deployer-share"), false).await;
    assert!(f.gateway.submits.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ordered_deploys_without_settlement_proof_never_report_payment() {
    use Case::*;
    let id = "ab".repeat(70);
    for (case, expected) in [
        (WrongReceipt, "ID mismatch"),
        (WrongOrder, "hash mismatch"),
        (NotRun, "pending"),
        (Failed, "Exhausted"),
        (NoReply, "pending"),
        (Refused, "payment refused"),
        (MissingFinality, "block finality"),
        (Unfinalized, "block finality"),
        (SameBlock, "pending"),
        (PrunedSameBlock, "later finalized block"),
        (PrunedWrongId, "ID mismatch"),
        (PrunedWrongOrder, "hash mismatch"),
    ] {
        let f = Fixture::new(case).await;
        let result = run(&mut f.command(&["reconcile", "--deploy-id", &id]), false).await;
        assert!(result.contains(expected), "{case:?} {result}");
        assert!(!result.contains("Positive deploy reply"));
        assert!(f.gateway.submits.lock().unwrap().is_empty());
        if !matches!(case, NoReply | Refused) {
            assert!(f.gateway.reads.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn pruned_receipt_reports_only_the_durable_reply_and_never_resubmits() {
    use Case::*;
    let id = "ab".repeat(70);
    for (case, expected) in [
        (Pruned, "positive"),
        (PrunedRefused, "negative"),
        (PrunedMissing, "unavailable"),
    ] {
        let f = Fixture::new(case).await;
        let result = run(&mut f.command(&["reconcile", "--deploy-id", &id]), false).await;
        assert!(result.contains(&format!(": {expected}. Full receipt no longer retained")));
        assert!(result.contains("Do not resubmit"));
        assert!(!result.contains("Completed:"));
        assert!(f.gateway.submits.lock().unwrap().is_empty());
        let reads = f.gateway.reads.lock().unwrap();
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0]["name"]["UnforgDeploy"]["data"], id);
        assert_eq!(reads[0]["blockHash"], "c".repeat(64));
    }
    let f = Fixture::new(Pruned).await;
    let result = run(&mut f.send(), false).await;
    assert!(result.contains("Payment unconfirmed"));
    assert!(!result.contains("Transfer complete"));
    assert_eq!(f.gateway.submits.lock().unwrap().len(), 1);
}
