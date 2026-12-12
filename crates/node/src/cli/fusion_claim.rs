//! The CLI talks to a potentially remote daemon. Inspect its actual endpoint
//! and validate the entire set of approvals before submitting any claim.
use crate::{fusion, p2p::sanitize_terminal_text};
use serde_json::{json, Value};

pub(super) fn totals(quote: &Value) -> Result<(String, String, String), String> {
    let exact = |field: &str| {
        quote[field]
            .as_i64()
            .filter(|n| *n >= 0)
            .ok_or_else(|| format!("Missing or invalid Fusion {field}"))
    };
    let reward = exact("total_reward_zat")?;
    let text = fusion::display_amount(reward);
    Ok((
        fusion::display_amount(exact("total_claim_zat")?),
        fusion::display_amount(exact("total_fee_zat")?),
        if reward > 0 {
            super::green(&text)
        } else {
            super::dim(&text)
        },
    ))
}

pub(super) fn history_amount(entry: &Value) -> String {
    match entry.get("amount_zat") {
        Some(amount) => amount.as_i64().map(fusion::display_amount),
        // Older daemons only expose a floating-point history display field.
        None => entry["amount_flux"].as_f64().map(|amount| {
            let value = if amount == 0.0 { 0.0 } else { amount };
            format!("{value:.8}")
        }),
    }
    .unwrap_or_else(|| "unknown".into())
}

#[derive(Default)]
pub(super) struct Options {
    pub address: Option<String>,
    pub submit: bool,
    pub expected_api: Option<String>,
}

impl Options {
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--yes" | "-y" => options.submit = true,
                "--expect-api" if options.expected_api.is_none() => {
                    let api = args
                        .next()
                        .ok_or("--expect-api requires a trusted Fusion URL")?;
                    fusion::validate_fusion_api_url(api)?;
                    options.expected_api = Some(api.clone());
                }
                address if !address.starts_with('-') && options.address.is_none() => {
                    options.address = Some(address.to_string());
                }
                _ => return Err(super::fusion_usage().to_string()),
            }
        }
        Ok(options)
    }
}

pub(super) struct Candidate {
    pub address: String,
    pub fee: i64,
    pub reward: i64,
    api: String,
}

impl Candidate {
    pub fn from_quote(address: &str, quote: &Value) -> Result<Option<Self>, String> {
        if quote["address"].as_str() != Some(address) {
            return Err("Fusion quote does not match the selected address".into());
        }
        let reward = quote["total_reward_zat"]
            .as_i64()
            .ok_or("Missing exact Fusion reward")?;
        if reward <= 0 {
            return Ok(None);
        }
        let api = quote["fusion_api"]
            .as_str()
            .ok_or("Missing Fusion server. Update the daemon before claiming.")?;
        fusion::validate_fusion_api_url(api)?;
        let fee = quote["total_fee_zat"]
            .as_i64()
            .ok_or("Missing exact Fusion fee")?;
        Ok(Some(Self {
            address: address.into(),
            fee,
            reward,
            api: api.into(),
        }))
    }

    pub fn notice(&self) -> String {
        let mut text = format!(
            "Claim address {} via {}",
            sanitize_terminal_text(&self.address),
            sanitize_terminal_text(&self.api)
        );
        if fusion::is_custom_api(&self.api) {
            text.push_str(". ");
            text.push_str(fusion::CUSTOM_NOTICE);
        }
        text
    }

    pub fn params(&self, expected_api: Option<&str>) -> Result<Value, String> {
        let claim = fusion::ReviewedClaim::new(&self.address, &self.api, expected_api)
            .map_err(|_| "Unexpected Fusion server. Check the configured URL. For a trusted custom server, pass --expect-api URL.")?;
        Ok(json!([claim.address(), claim.api()]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fusion_cli_preserves_small_rewards_and_does_not_guess_missing_history() {
        let quote = json!({"total_claim_zat": 2, "total_fee_zat": 1, "total_reward_zat": 1, "total_reward_flux": 0.0});
        let (gross, fee, net) = totals(&quote).unwrap();
        assert_eq!(gross, "0.00000002");
        assert_eq!(fee, "0.00000001");
        assert!(net.contains("0.00000001"));
        assert!(totals(&json!({})).is_err());
        assert_eq!(
            history_amount(&json!({"amount_zat":null,"amount_flux":0})),
            "unknown"
        );
        assert_eq!(history_amount(&json!({"amount_zat":1})), "0.00000001");
        assert_eq!(history_amount(&json!({"amount_flux":0.75})), "0.75000000");
        assert_eq!(history_amount(&json!({"amount_flux":-0.0})), "0.00000000");
    }

    #[test]
    fn fusion_cli_confirms_server_explicitly_and_uses_exact_reward() {
        let api = "https://custom.example";
        let mut quote = json!({"address":"target", "fusion_api":api, "total_fee_zat":5,"total_reward_zat":0,"total_reward_flux":0.000000004});
        assert!(Candidate::from_quote("target", &quote).unwrap().is_none());
        quote["total_reward_zat"] = json!(1);
        assert!(Candidate::from_quote("different", &quote).is_err());
        let candidate = Candidate::from_quote("target", &quote).unwrap().unwrap();
        assert!(candidate.notice().contains("target"));
        assert!(candidate.notice().contains(api));
        assert!(candidate.notice().contains(fusion::CUSTOM_NOTICE));
        let opts = Options::parse(&["--yes".into()]).unwrap();
        assert!(candidate.params(opts.expected_api.as_deref()).is_err());
        let opts = Options::parse(&[
            "--expect-api".into(),
            api.into(),
            "target".into(),
            "--yes".into(),
        ])
        .unwrap();
        assert_eq!(
            candidate.params(opts.expected_api.as_deref()).unwrap(),
            json!(["target", api])
        );
        assert!(Options::parse(&["--expect-api".into()]).is_err());
        assert!(Options::parse(&[
            "--expect-api".into(),
            api.into(),
            "--expect-api".into(),
            api.into()
        ])
        .is_err());
        quote["fusion_api"] = json!(fusion::DEFAULT_FUSION_API_URL);
        let builtin = Candidate::from_quote("target", &quote).unwrap().unwrap();
        assert_eq!(
            builtin.params(None).unwrap(),
            json!(["target", fusion::DEFAULT_FUSION_API_URL])
        );
        assert!(builtin.params(Some(api)).is_err());
    }
}
