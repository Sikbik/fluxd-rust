//! Local operator approval for the existing Fusion claim protocol.
//! The server's message format does not bind a purpose. Approval here is a
//! user interface safeguard and must never change the signed wire bytes.
use super::DEFAULT_FUSION_API_URL;

pub(crate) const SIGNING_NOTICE: &str =
    "Use a dedicated claim address. Never use your FluxOS login address.";
pub(crate) const CUSTOM_NOTICE: &str = "Custom Fusion server. Sign only if you trust this server.";

fn normalized(api: &str) -> &str {
    api.trim().trim_end_matches('/')
}

pub(crate) fn is_custom_api(api: &str) -> bool {
    normalized(api) != DEFAULT_FUSION_API_URL
}

/// Bind the selected address and the reviewed endpoint through to submission.
/// Omission of the expected endpoint is compatible only with the built-in API.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReviewedClaim {
    address: String,
    api: String,
}

impl ReviewedClaim {
    pub(crate) fn new(
        address: &str,
        api: &str,
        expected_api: Option<&str>,
    ) -> Result<Self, &'static str> {
        let api = normalized(api);
        if api != normalized(expected_api.unwrap_or(DEFAULT_FUSION_API_URL)) {
            return Err("Fusion server not confirmed. Review fusioncheckpa and pass the trusted URL as expected_api. Never use your FluxOS login address.");
        }
        Ok(Self {
            address: address.trim().into(),
            api: api.into(),
        })
    }

    pub(crate) fn address(&self) -> &str {
        &self.address
    }

    pub(crate) fn api(&self) -> &str {
        &self.api
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_builtin_fusion_server_can_be_implicit() {
        for default in [DEFAULT_FUSION_API_URL, "https://fusion.runonflux.io/"] {
            assert!(!is_custom_api(default));
            assert!(ReviewedClaim::new("addr", default, None).is_ok());
        }
        for api in [
            "https://fusion.runonflux.io/alternate",
            "https://other.example",
            "http://127.0.0.1:8080",
        ] {
            assert!(is_custom_api(api));
            assert!(ReviewedClaim::new("addr", api, None).is_err());
            assert!(ReviewedClaim::new("addr", api, Some(DEFAULT_FUSION_API_URL)).is_err());
            assert!(ReviewedClaim::new("addr", DEFAULT_FUSION_API_URL, Some(api)).is_err());
            let review = ReviewedClaim::new("addr", api, Some(&format!("{api}/"))).unwrap();
            assert_eq!(review.api(), api);
            assert_eq!(review.address(), "addr");
        }
    }
}
