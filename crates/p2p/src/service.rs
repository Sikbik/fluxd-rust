//! Shared local service bind policy.
use std::net::SocketAddr;

/// Returns a warning string if a light-wallet service is bound to a non-loopback address
/// while `--tor` privacy mode is active.
pub fn non_loopback_tor_warning(service: &str, addr: SocketAddr, tor_mode: bool) -> Option<String> {
    if !tor_mode || addr.ip().is_loopback() {
        return None;
    }
    Some(format!(
        "Warning: {service} is bound to non-loopback address {addr} while --tor/--proxy privacy mode is active; bind to 127.0.0.1 to avoid exposing light-wallet queries on clearnet"
    ))
}

/// Enforces loopback-only binds for unauthenticated HTTP/light-wallet services (`--dashboard-addr`,
/// `--electrum-addr`, `--esplora-addr`) while `--tor` or `--proxy` privacy mode is active, unless
/// `allow_non_loopback` (`--allow-non-loopback-in-tor`) is explicitly set.
pub fn validate_tor_service_bind(
    service: &str,
    addr: SocketAddr,
    privacy_mode: bool,
    allow_non_loopback: bool,
) -> Result<Option<String>, String> {
    if !privacy_mode || addr.ip().is_loopback() {
        return Ok(None);
    }
    if allow_non_loopback {
        return Ok(Some(format!(
            "Warning: {service} is bound to non-loopback address {addr} while --tor/--proxy privacy mode is active (--allow-non-loopback-in-tor override enabled); clearnet observers may correlate traffic"
        )));
    }
    Err(format!(
        "Refusing to bind {service} to non-loopback address {addr} while --tor/--proxy privacy mode is active; \
         bind to 127.0.0.1 / [::1] or pass --allow-non-loopback-in-tor (allownonloopbackintor=1) to explicitly override"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_loopback_tor_warning_triggers_only_when_needed() {
        let loopback: SocketAddr = "127.0.0.1:50001".parse().unwrap();
        let any: SocketAddr = "0.0.0.0:50001".parse().unwrap();
        assert!(non_loopback_tor_warning("--electrum-addr", loopback, true).is_none());
        assert!(non_loopback_tor_warning("--electrum-addr", any, false).is_none());
        let warn = non_loopback_tor_warning("--electrum-addr", any, true)
            .expect("should warn for non-loopback in tor mode");
        assert!(warn.contains("0.0.0.0:50001"));
        assert!(warn.contains("--tor"));

        // Strict bind validation refuses non-loopback in Tor/proxy mode unless explicitly overridden.
        let loopback_v6: SocketAddr = "[::1]:50001".parse().unwrap();
        assert_eq!(
            validate_tor_service_bind("--electrum-addr", loopback, true, false).unwrap(),
            None
        );
        assert_eq!(
            validate_tor_service_bind("--electrum-addr", loopback_v6, true, false).unwrap(),
            None
        );
        assert_eq!(
            validate_tor_service_bind("--electrum-addr", any, false, false).unwrap(),
            None
        );
        let refused = validate_tor_service_bind("--dashboard-addr", any, true, false)
            .expect_err("non-loopback bind must be refused in Tor/proxy mode");
        assert!(refused.contains("--allow-non-loopback-in-tor"));
        let override_warn = validate_tor_service_bind("--dashboard-addr", any, true, true)
            .expect("explicit override must allow non-loopback bind")
            .expect("explicit override must emit warning");
        assert!(override_warn.contains("0.0.0.0:50001"));
    }
}
