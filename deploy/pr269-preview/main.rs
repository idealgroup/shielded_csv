//! Lightning payout preview with a simulated Signet provider.
mod lightning;
mod simulated_lnd;

use clap::Parser;
use glass_cli::wallet::NetworkArgs;
use glass_morps::network::NetworkProver;
use glass_node::config::Config;
use lightning::app;
use std::{path::Path, time::Duration};

#[derive(Parser)]
#[command(name = "preview-ln", version)]
struct Args {}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> anyhow::Result<()> {
    Args::parse();
    let file = Config::load(Some(Path::new("node.toml")))?;
    file.morps_family_key()?;
    let network = NetworkArgs::default().network(&file)?;
    let prover = NetworkProver::new(&network.consensus, file.morps_keys()?.as_deref())?;
    let (app, service, _) = app(network, prover, Path::new("/var/lib/glass-pr269-ln")).await;
    let listen = tokio::net::TcpListener::bind("127.0.0.1:17687").await?;
    let worker = async {
        loop {
            service.receive().await;
            service.reconcile().await;
            for task in service.pay_out() {
                task.await.unwrap();
            }
            service.refund().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    };
    tokio::select! { _ = worker => {}, result = axum::serve(listen, app).into_future() => result? }
    Ok(())
}
