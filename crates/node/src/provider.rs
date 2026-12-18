//! Local policy for isolated payout processes. Never inferred from a public
//! status document. A fresh directory binds the policy before any signing.
use anyhow::{Context, ensure};
use glass_core::{
    claim::withdrawal::{WindowShut, WithdrawalWindow},
    parameters::{Consensus, ProofSystem},
    relations::AccountProver,
};
use glass_morps::network::NetworkProver;
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::Path};

/// `[bridge.provider]`: the pinned policy of a bridge that pays real
/// bitcoin on mainnet, as a separate follower process
/// (`deploy/mainnet/private-bridge.md`). Checked against the node's own
/// settings at startup ([`Self::validate`]) and bound to the bridge's data
/// directory before any signing ([`Self::bind`]).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    /// The network ID, 64 hex digits, this follower must be on: equal to
    /// the one its own settings give.
    pub network_id: String,
    /// The lifetime payout budget in sats: the face values of all admitted
    /// withdrawals, miner fees included, may never exceed it.
    pub budget_sats: u64,
    /// When withdrawals open: `YYYY-MM-DDT08:00:00Z` on `[bridge] opens`.
    pub opens_at: String,
    /// Rehearsal only: the exact recipient scriptPubKey, lowercase hex,
    /// every withdrawal must pay. A public launch may not set this option.
    pub rehearsal_target: Option<String>,
}

impl Provider {
    /// Validate the policy and the verifier this provider will use. Both
    /// launch and rehearsal require MORPS under the network's pin and window.
    pub fn validate(
        &self,
        id: &str,
        window: WithdrawalWindow,
        rehearsal_max: u64,
        origin: &str,
        consensus: &Consensus,
        prover: &NetworkProver,
    ) -> anyhow::Result<()> {
        ensure!(
            self.network_id == id && id.len() == 64 && id != "0".repeat(64),
            "wrong payout network"
        );
        ensure!(
            (1..=2_100_000_000_000_000).contains(&self.budget_sats),
            "invalid lifetime payout budget"
        );
        let day = window.opens().context("missing withdrawal opening day")?;
        ensure!(
            self.opens_at == format!("{day}T08:00:00Z"),
            "opening must be 08:00 UTC on the configured day"
        );
        let launch = "https://wallet.shieldedcsv.com";
        if let Some(target) = &self.rehearsal_target {
            let url = reqwest::Url::parse(origin)?;
            ensure!(
                url.scheme() == "https"
                    && url.origin().ascii_serialization() == origin
                    && origin != launch
                    && !target.is_empty()
                    && self.budget_sats <= rehearsal_max
                    && window.closes().as_deref() == Some(&day),
                "rehearsal needs an isolated origin, one day, fixed destination and small budget"
            );
        } else {
            ensure!(
                origin == launch && day == "2026-12-25",
                "wrong launch origin or day"
            );
        }
        ensure!(
            matches!(
                (prover, consensus.proof_system),
                (NetworkProver::Morps(prover), ProofSystem::Morps(pin))
                    if prover.key() == pin
                        && prover.uniqueness_window() == consensus.uniqueness_window
            ),
            "funded payouts require MORPS under the network's pinned family key and uniqueness window"
        );
        Ok(())
    }

    pub fn check(&self, window: WithdrawalWindow, now: u64) -> Result<(), WindowShut> {
        window.check(now)?;
        if let Some(day) = window
            .opens()
            .and_then(|s| glass_core::date::parse_date(&s))
            && now < u64::from(day) * 86_400 + 8 * 3600
        {
            return Err(WindowShut::NotYetOpen { opens: day });
        }
        Ok(())
    }

    /// An existing store cannot silently acquire another purpose, recipient,
    /// budget, or signer. A bound directory requires its recovery files
    /// even if only the policy file remains.
    pub fn bind(&self, dir: &Path, identity: &str, required: &[&str]) -> anyhow::Result<()> {
        fs::create_dir_all(dir)?;
        let path = dir.join("provider-v1.json");
        let expected = serde_json::to_vec(&(self, identity))?;
        if !path.try_exists()? {
            ensure!(
                fs::read_dir(dir)?.next().is_none(),
                "use a fresh provider directory"
            );
            let mut file = fs::File::create_new(&path)?;
            file.write_all(&expected)?;
            file.sync_all()?;
            fs::File::open(dir)?.sync_all()?;
        } else {
            ensure!(
                required.iter().all(|file| dir.join(file).is_file()),
                "incomplete provider state, reconcile with chain history before recovery"
            );
        }
        ensure!(
            fs::read(path)? == expected,
            "provider policy or signing identity changed"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opening_and_isolation() {
        let id = "ab".repeat(32);
        let w = WithdrawalWindow::parse(Some("2026-12-25"), Some("2026-12-25")).unwrap();
        let mut p = Provider {
            network_id: id.clone(),
            budget_sats: 2000,
            opens_at: "2026-12-25T08:00:00Z".into(),
            rehearsal_target: Some("test".into()),
        };
        let at = 20812 * 86400 + 28800;
        assert!(p.check(w, at - 1).is_err());
        assert!(p.check(w, at).is_ok());
        assert!(p.check(w, at + 86400).is_err());
        let private = "https://smoke.example";
        let public = "https://wallet.shieldedcsv.com";
        let mock = Consensus::new(
            glass_core::parameters::MAX_ANCHOR_AGE,
            glass_core::parameters::UNIQUENESS_WINDOW,
        );
        let prover = NetworkProver::new(&mock, None).unwrap();
        let validate = |p: &Provider, cap, origin| {
            p.validate(&id, w, cap, origin, &mock, &prover)
                .unwrap_err()
                .to_string()
        };
        assert!(validate(&p, 2000, private).contains("require MORPS"));
        assert!(validate(&p, 1999, private).contains("small budget"));
        assert!(validate(&p, 2000, public).contains("isolated origin"));
        let dir = std::env::temp_dir().join(format!("provider-bind-{}", rand::random::<u64>()));
        p.bind(&dir, "one", &[]).unwrap();
        p.bind(&dir, "one", &[]).unwrap();
        assert!(p.bind(&dir, "two", &[]).is_err());
        // A lone policy file cannot distinguish incomplete setup from lost state.
        assert!(p.bind(&dir, "one", &["gate.key", "lost.log"]).is_err());
        fs::write(dir.join("gate.key"), b"").unwrap();
        p.bind(&dir, "one", &["gate.key"]).unwrap();
        assert!(p.bind(&dir, "one", &["gate.key", "lost.log"]).is_err());
        p.budget_sats += 1;
        assert!(p.bind(&dir, "one", &[]).is_err());
        fs::remove_dir_all(dir).unwrap();
        p.rehearsal_target = None;
        assert!(validate(&p, 2000, public).contains("require MORPS"));
        assert!(validate(&p, 2000, private).contains("wrong launch origin"));
        let pinned = mock.with_proof_system(ProofSystem::Morps([17; 32]));
        assert!(
            p.validate(&id, w, 2000, public, &pinned, &prover)
                .unwrap_err()
                .to_string()
                .contains("require MORPS")
        );
        assert!(NetworkProver::new(&pinned, None).is_err());
    }
}
