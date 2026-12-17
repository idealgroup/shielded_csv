//! A withdrawal that ends in a Bitcoin transaction, end to end on a local
//! regtest chain: a real `bitcoind`, the `shielded_csv node` binary publishing to
//! it and running the bridge with a funded payout key, and the `shielded_csv
//! wallet` binary withdrawing to an address of a bitcoind wallet.
//!
//! `#[ignore]`: it needs `bitcoind` on the `PATH` (Bitcoin Core 25 or
//! later) and takes about a minute, most of it the node's five-second scan
//! and settlement intervals. It starts its own bitcoind in a scratch
//! directory on free ports and stops it afterwards:
//!
//! ```text
//! cargo test -p shielded-csv-cli --test regtest_withdrawal -- --ignored --nocapture
//! ```
//!
//! What it shows is the plumbing: claim, depth, one logged and broadcast
//! payout, the coins arriving. The bridge's balance here is regtest coinbase
//! sent to its key; no deposit backs the minted value it pays out.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use bitcoin::secp256k1::{Keypair, SECP256K1, SecretKey, XOnlyPublicKey};
use bitcoin::{Address, Network, Txid};
use bitcoincore_rpc::{Auth, Client, RpcApi};
use serde_json::Value as Json;

/// The publisher's DA funding key and the bridge's payout key: test keys.
const DA_SECRET: [u8; 32] = [0x21; 32];
const PAYOUT_SECRET: [u8; 32] = [0x42; 32];
/// `D`: the sigil's block and one more.
const DEPTH: u32 = 2;
const WITHDRAWN: u64 = 20_000;

fn p2tr(secret: &[u8; 32]) -> Address {
    let keypair = Keypair::from_secret_key(SECP256K1, &SecretKey::from_slice(secret).unwrap());
    let (xonly, _) = XOnlyPublicKey::from_keypair(&keypair);
    Address::p2tr(SECP256K1, xonly, None, Network::Regtest)
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The processes under test: killed when the test ends, with the tails of
/// their logs printed if it ends in a panic.
struct Processes {
    dir: PathBuf,
    bitcoind: Option<Child>,
    node: Option<Child>,
}

impl Processes {
    fn stop_node(&mut self) {
        if let Some(mut node) = self.node.take() {
            let _ = node.kill();
            let _ = node.wait();
        }
    }
}

impl Drop for Processes {
    fn drop(&mut self) {
        self.stop_node();
        if let Some(mut bitcoind) = self.bitcoind.take() {
            let _ = bitcoind.kill();
            let _ = bitcoind.wait();
        }
        if std::thread::panicking() {
            for log in ["node.log", "bitcoind.log"] {
                let text = std::fs::read_to_string(self.dir.join(log)).unwrap_or_default();
                let tail: Vec<&str> = text.lines().rev().take(40).collect();
                eprintln!("---- {log} (last lines)");
                for line in tail.into_iter().rev() {
                    eprintln!("{line}");
                }
            }
        } else {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn log_to(dir: &Path, name: &str) -> (Stdio, Stdio) {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(name))
        .unwrap();
    (file.try_clone().unwrap().into(), file.into())
}

/// Poll `check` every 250 ms until it yields, for at most `secs`.
fn wait_for<T>(what: &str, secs: u64, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn http_get(url: &str) -> Option<(u16, String)> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let response = reqwest::get(url).await.ok()?;
            let status = response.status().as_u16();
            Some((status, response.text().await.ok()?))
        })
}

fn get_json(url: &str) -> Json {
    let (status, body) = http_get(url).unwrap_or_else(|| panic!("GET {url}"));
    assert_eq!(status, 200, "GET {url}: {body}");
    serde_json::from_str(&body).unwrap()
}

fn spawn_node(dir: &Path) -> Child {
    let (out, err) = log_to(dir, "node.log");
    Command::new(env!("CARGO_BIN_EXE_shielded_csv"))
        .current_dir(dir)
        .args(["node", "--config", "shielded_csv.toml"])
        .stdout(out)
        .stderr(err)
        .spawn()
        .expect("the shielded_csv binary runs")
}

/// Run `shielded_csv wallet --config … --keyfile … <args>`.
fn wallet(dir: &Path, args: &[&str]) -> (bool, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_shielded_csv"))
        .current_dir(dir)
        .args([
            "wallet",
            "--config",
            "shielded_csv.toml",
            "--keyfile",
            "alice.bin",
        ])
        .args(args)
        .output()
        .expect("the shielded_csv binary runs");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    )
}

#[test]
#[ignore = "needs bitcoind on the PATH; run with --ignored"]
fn a_withdrawal_is_paid_by_a_bitcoin_transaction_on_regtest() {
    let dir = std::env::temp_dir().join(format!("shielded-csv-regtest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("bitcoind")).unwrap();
    let mut processes = Processes {
        dir: dir.clone(),
        bitcoind: None,
        node: None,
    };

    // ---- bitcoind. The annex the publisher writes to is non-standard, so
    // the node must relay it, as Mutinynet's does.
    let rpc_port = free_port();
    let (out, err) = log_to(&dir, "bitcoind.log");
    processes.bitcoind = Some(
        Command::new("bitcoind")
            .args([
                "-regtest".to_string(),
                format!("-datadir={}", dir.join("bitcoind").display()),
                format!("-rpcport={rpc_port}"),
                "-listen=0".to_string(),
                "-acceptnonstdtxn=1".to_string(),
                "-printtoconsole=1".to_string(),
            ])
            .stdout(out)
            .stderr(err)
            .spawn()
            .expect("bitcoind is on the PATH"),
    );
    let rpc_url = format!("http://127.0.0.1:{rpc_port}");
    let cookie = dir.join("bitcoind/regtest/.cookie");
    let rpc = wait_for("bitcoind's RPC", 60, || {
        let rpc = Client::new(&rpc_url, Auth::CookieFile(cookie.clone())).ok()?;
        rpc.get_blockchain_info().ok().map(|_| rpc)
    });

    // Where the withdrawal goes: an address of a bitcoind wallet, so the
    // chain itself reports what arrived.
    let _: Json = rpc.call("createwallet", &["dest".into()]).unwrap();
    let dest_rpc = Client::new(
        &format!("{rpc_url}/wallet/dest"),
        Auth::CookieFile(cookie.clone()),
    )
    .unwrap();
    let dest: String = dest_rpc
        .call("getnewaddress", &["".into(), "bech32".into()])
        .unwrap();
    let dest_address: Address = dest.parse::<Address<_>>().unwrap().assume_checked();

    // Fund the publisher and the bridge: one coinbase each, then a hundred
    // blocks so both mature.
    let bridge_address = p2tr(&PAYOUT_SECRET);
    rpc.generate_to_address(1, &p2tr(&DA_SECRET)).unwrap();
    rpc.generate_to_address(1, &bridge_address).unwrap();
    rpc.generate_to_address(100, &p2tr(&[0x77; 32])).unwrap();

    // ---- the node: publisher, vRPC, validator and the paying bridge.
    let [publisher, vrpc, validator, bridge] = [(); 4].map(|()| free_port());
    let bridge_url = format!("http://127.0.0.1:{bridge}");
    // A sparse test service key (public test data, readable only by a build
    // with `shielded-csv-core/testing`): sixteen leaves for the roots it signs.
    let service_key = shielded_csv_core::xmss::SecretKey::sparse_for_testing(5, 0..64).unwrap();
    shielded_csv_node::validator::write_key_file(&dir.join("service.key"), &service_key).unwrap();
    std::fs::write(
        dir.join("shielded_csv.toml"),
        format!(
            r#"da = "regtest"
marker = "5c"
secret = "{da_secret}"

[bitcoind]
url = "{rpc_url}"
cookie = "{cookie}"

[publisher]
enable = true
addr = "127.0.0.1:{publisher}"
pubkey = "466d7fcae563e5cb09a0d1870bb580344804617879a14949cf22285f1bae3f27"
interval = 1

[vrpc]
enable = true
addr = "127.0.0.1:{vrpc}"

[validator]
enable = true
addr = "127.0.0.1:{validator}"
service_key = "{service_key}"
service_key_file = "service.key"
service_leaves = [0, 64]
data_dir = "validator"

[bridge]
enable = true
addr = "127.0.0.1:{bridge}"
lightning = "http://127.0.0.1:1"
depth = {DEPTH}
data_dir = "bridge"
payout_secret = "{payout_secret}"
"#,
            da_secret = hex::encode(DA_SECRET),
            payout_secret = hex::encode(PAYOUT_SECRET),
            service_key = hex::encode(service_key.public_key().to_bytes()),
            cookie = cookie.display(),
        ),
    )
    .unwrap();
    processes.node = Some(spawn_node(&dir));
    let status = wait_for("the bridge", 120, || {
        let (code, body) = http_get(&format!("{bridge_url}/status"))?;
        (code == 200).then(|| serde_json::from_str::<Json>(&body).unwrap())
    });
    assert_eq!(status["payouts"], "broadcast");
    assert_eq!(status["address"], bridge_address.to_string());

    // ---- the wallet: a new account with minted (unbacked) value.
    let (ok, _, err) = wallet(&dir, &["init"]);
    assert!(ok, "init: {err}");
    let (ok, _, err) = wallet(&dir, &["mint", "--amount", "50000"]);
    assert!(ok, "mint: {err}");

    let amount = WITHDRAWN.to_string();
    let (ok, out, err) = wallet(
        &dir,
        &[
            "withdraw",
            "--to",
            &dest,
            "--amount",
            &amount,
            "--timeout",
            "0",
        ],
    );
    assert!(ok, "withdraw: {err}\n{out}");
    assert!(out.contains("acknowledged by the bridge"), "{out}");
    let key = out
        .lines()
        .find_map(|line| line.trim().strip_prefix("key:"))
        .expect("withdraw prints the withdrawal key")
        .trim()
        .to_owned();
    let claim_url = format!("{bridge_url}/claims/{key}");

    // The publisher posts the sigil; the block that carries it is mined.
    wait_for("the publication in the mempool", 60, || {
        (!rpc.get_raw_mempool().unwrap().is_empty()).then_some(())
    });
    rpc.generate_to_address(1, &p2tr(&[0x77; 32])).unwrap();

    // One confirmation is short of the depth: the claim stays unpaid, and
    // nothing is broadcast, however long the bridge is given.
    std::thread::sleep(Duration::from_secs(12));
    assert_eq!(get_json(&claim_url)["state"], "acknowledged");
    assert!(rpc.get_raw_mempool().unwrap().is_empty());

    // The second confirmation: the bridge records the payout, signs and
    // logs its transaction, and broadcasts it.
    rpc.generate_to_address(1, &p2tr(&[0x77; 32])).unwrap();
    let record = wait_for("the payout transaction", 90, || {
        let record = get_json(&claim_url);
        record.get("txid").is_some().then_some(record)
    });
    assert_eq!(record["state"], "payout_recorded");
    assert_eq!(record["payout"]["value"], WITHDRAWN);
    for private_field in ["anchor", "height", "confirmations"] {
        assert!(record["payout"].get(private_field).is_none());
    }
    let txid: Txid = record["txid"].as_str().unwrap().parse().unwrap();
    let fee = record["fee"].as_u64().unwrap();
    let paid = record["paid"].as_u64().unwrap();
    assert_eq!(paid + fee, WITHDRAWN, "the fee comes out of the value");

    // The transaction is in bitcoind's mempool and is what the bridge says:
    // the script paid the value less the fee, the withdrawal key in an
    // OP_RETURN, the change back at the bridge.
    let tx = wait_for("the payout in the mempool", 30, || {
        rpc.get_raw_transaction(&txid, None).ok()
    });
    assert_eq!(rpc.get_raw_mempool().unwrap(), vec![txid]);
    assert_eq!(tx.output.len(), 3);
    assert_eq!(tx.output[0].script_pubkey, dest_address.script_pubkey());
    assert_eq!(tx.output[0].value.to_sat(), paid);
    let mut op_return = vec![0x6a, 0x20];
    op_return.extend(hex::decode(&key).unwrap());
    assert_eq!(tx.output[1].script_pubkey.as_bytes(), op_return);
    assert_eq!(tx.output[2].script_pubkey, bridge_address.script_pubkey());
    assert_eq!(fee, tx.weight().to_wu().div_ceil(4), "1 sat/vB");

    // Mined, the coins are the destination wallet's.
    rpc.generate_to_address(1, &p2tr(&[0x77; 32])).unwrap();
    let received: f64 = dest_rpc
        .call("getreceivedbyaddress", &[dest.clone().into(), 1.into()])
        .unwrap();
    assert_eq!((received * 1e8).round() as u64, paid);

    // The wallet learns about the payout record, and its account ratchets.
    let (ok, out, err) = wallet(&dir, &["withdrawals"]);
    assert!(ok, "withdrawals: {err}");
    let recorded_at = record["payout"]["recorded_at"].as_u64().unwrap();
    assert!(
        out.contains(&format!("payout recorded (Unix time {recorded_at})")),
        "{out}"
    );
    let (ok, out, err) = wallet(&dir, &["ratchet"]);
    assert!(ok, "ratchet: {err}\n{out}");

    // One withdrawal, one transaction: later passes send nothing more, and
    // neither does a bridge restarted over the same claim log.
    let signed_lines = |dir: &Path| {
        std::fs::read_to_string(dir.join("bridge/withdrawals.jsonl"))
            .unwrap()
            .lines()
            .filter(|line| line.contains(r#""event":"signed""#))
            .count()
    };
    std::thread::sleep(Duration::from_secs(7));
    assert!(rpc.get_raw_mempool().unwrap().is_empty());
    assert_eq!(signed_lines(&dir), 1);

    processes.stop_node();
    processes.node = Some(spawn_node(&dir));
    let payouts = wait_for("the restarted bridge", 120, || {
        let (code, body) = http_get(&format!("{bridge_url}/payouts"))?;
        (code == 200).then(|| serde_json::from_str::<Json>(&body).unwrap())
    });
    assert_eq!(payouts.as_array().unwrap().len(), 1);
    assert_eq!(payouts[0]["txid"], txid.to_string());
    std::thread::sleep(Duration::from_secs(12));
    assert!(rpc.get_raw_mempool().unwrap().is_empty());
    assert_eq!(signed_lines(&dir), 1);
}
