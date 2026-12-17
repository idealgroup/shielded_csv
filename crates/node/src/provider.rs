//! Local policy for isolated payout processes. Never inferred from a public
//! status document. A fresh directory binds the policy before any signing.
use anyhow::{Context, ensure};
use glass_core::claim::withdrawal::{WindowShut, WithdrawalWindow};
use serde::{Deserialize, Serialize};
use std::{any::TypeId, fs, io::Write, path::Path};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub network_id: String,
    pub budget_sats: u64,
    pub opens_at: String,
    /// Rehearsal only. The operator fixes the exact recipient script or
    /// BOLT11 payment hash. A public launch may not set this option.
    pub rehearsal_target: Option<String>,
}

impl Provider {
    pub fn validate<P: 'static>(
        &self,
        id: &str,
        window: WithdrawalWindow,
        rehearsal_max: u64,
        origin: &str,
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
            ensure!(
                TypeId::of::<P>() != TypeId::of::<glass_core::relations::Mock>(),
                "public payouts require real recursive verification"
            );
        }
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
    /// budget, or signer. Partial writes require manual inspection.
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
    use glass_core::relations::Mock;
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
        assert!(p.validate::<Mock>(&id, w, 2000, private).is_ok());
        assert!(p.validate::<Mock>(&id, w, 1999, private).is_err());
        assert!(p.validate::<Mock>(&id, w, 2000, public).is_err());
        let dir = std::env::temp_dir().join(format!("provider-bind-{}", rand::random::<u64>()));
        p.bind(&dir, "one", &[]).unwrap();
        p.bind(&dir, "one", &[]).unwrap();
        assert!(p.bind(&dir, "two", &[]).is_err());
        assert!(p.bind(&dir, "one", &["lost.log"]).is_err());
        p.budget_sats += 1;
        assert!(p.bind(&dir, "one", &[]).is_err());
        fs::remove_dir_all(dir).unwrap();
        p.rehearsal_target = None;
        assert!(p.validate::<Mock>(&id, w, 2000, public).is_err());
    }
}
