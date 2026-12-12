//! Plain-text vault status keeps disclosure, timelock and spend evidence separate.
use serde_json::Value;

use crate::p2p::sanitize_terminal_text;

pub(super) fn warnings(row: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    let warning = row["reuseWarning"]
        .as_str()
        .map(sanitize_terminal_text)
        .filter(|s| !s.trim().is_empty());
    if let Some(message) = warning {
        lines.push(message);
    } else if row["preimageExposed"] == true {
        lines.push("Preimage exposed. Do not reuse this vault.".into());
    } else if row["exposureUnknown"] == true {
        lines.push("Recovery history incomplete. Do not reuse this vault.".into());
    }
    if row["spendVerificationPending"] == true {
        lines.push("Spend verification pending. The displayed balance may be incomplete.".into());
    }
    lines
}

pub(super) fn balance_warning(result: &Value) -> Option<&'static str> {
    let rows = result["vaults"].as_array()?;
    if rows
        .iter()
        .any(|row| row["spendVerificationPending"] == true)
    {
        Some("Spend verification pending. The balance may be incomplete. Check pq list before using these vaults.")
    } else if rows.iter().any(|row| !warnings(row).is_empty()) {
        Some("Some vaults have reuse warnings. Check pq list before depositing.")
    } else {
        None
    }
}

pub(super) fn print_warnings(row: &Value) {
    for message in warnings(row) {
        println!("    {}", super::red(&message));
    }
}

pub(super) fn timelock_status(row: &Value) -> String {
    if row["spendVerificationPending"] == true {
        super::yellow("[CHECK PENDING]")
    } else if row["status"] == "pending_spend" {
        super::yellow("[SPEND PENDING]")
    } else if row["status"] == "spent" {
        super::dim("[SPENT]")
    } else if row["preimageExposed"] == true {
        super::red("[EXPOSED]")
    } else if matches!(
        row["status"].as_str(),
        Some("unlocked_expired" | "unlocked")
    ) {
        super::red("[EXPIRED/UNLOCKED]")
    } else if row["status"] == "locked" {
        super::yellow("[LOCKED]")
    } else {
        super::yellow("[UNKNOWN]")
    }
}

pub(super) fn alert_status(alert: &Value) -> &'static str {
    if alert["prevoutVerified"] != true {
        "Opening observed. Spend unverified."
    } else if alert["confirmed"] == true {
        "Confirmed spend."
    } else {
        "Pending spend."
    }
}

pub(super) fn scan_status(result: &Value) -> Option<String> {
    if result["historyLimited"] == true {
        let mut status = String::from("Incomplete scan. History limit reached.");
        match result["unreadableHeights"].as_u64() {
            Some(0) => {}
            Some(n) => status.push_str(&format!(" Block data unavailable at {n} height(s).")),
            None => status.push_str(" Block scan coverage unknown."),
        }
        status.push_str(" Repeat to check deferred vaults.");
        return Some(super::yellow(&status));
    }
    match result["unreadableHeights"].as_u64() {
        Some(0) if result["alerts"].as_array().is_some_and(Vec::is_empty) => {
            Some("No openings detected in the mempool or scanned blocks.".into())
        }
        Some(0) => None,
        Some(n) => Some(super::yellow(&format!(
            "Incomplete scan. Block data unavailable at {n} height(s)."
        ))),
        None => Some(super::yellow("Block scan coverage unknown.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn timelock_and_disclosure_report_independent_evidence() {
        let mut row = json!({"status":"locked","preimageExposed":true});
        assert!(timelock_status(&row).contains("[EXPOSED]"));
        assert!(warnings(&row)[0].contains("Do not reuse"));
        row["reuseWarning"] = json!("Do not reuse this vault.\u{1b}[31m");
        row["spendVerificationPending"] = json!(true);
        let text = warnings(&row);
        assert_eq!(text.len(), 2);
        assert!(!text[0].contains('\u{1b}'));
        assert!(text[1].contains("verification pending"));
        assert!(timelock_status(&row).contains("[CHECK PENDING]"));
        assert!(warnings(&json!({"exposureUnknown":true}))[0].contains("Do not reuse"));
        assert!(warnings(&json!({})).is_empty());
        assert!(timelock_status(&json!({"status":"locked"})).contains("[LOCKED]"));
        assert!(timelock_status(&json!({})).contains("[UNKNOWN]"));
    }

    #[test]
    fn balance_checks_every_row_and_prioritizes_incomplete_totals() {
        let mut result = json!({"vaults":[{},{}]});
        assert_eq!(balance_warning(&result), None);
        result["vaults"][1]["exposureUnknown"] = json!(true);
        assert!(balance_warning(&result).unwrap().contains("reuse"));
        result["vaults"][0]["spendVerificationPending"] = json!(true);
        assert!(balance_warning(&result).unwrap().contains("incomplete"));
        assert!(timelock_status(&json!({"status":"pending_spend"})).contains("[SPEND PENDING]"));
    }

    #[test]
    fn alarm_text_distinguishes_openings_spends_and_incomplete_scans() {
        assert!(alert_status(&json!({"confirmed":true})).contains("unverified"));
        assert!(
            alert_status(&json!({"prevoutVerified":false,"confirmed":false}))
                .contains("unverified")
        );
        assert_eq!(
            alert_status(&json!({"prevoutVerified":true,"confirmed":false})),
            "Pending spend."
        );
        assert_eq!(
            alert_status(&json!({"prevoutVerified":true,"confirmed":true})),
            "Confirmed spend."
        );
        let limited = json!({"unreadableHeights":0, "historyLimited":true, "alerts":[]});
        assert!(scan_status(&limited)
            .unwrap()
            .contains("History limit reached"));
        let unknown = json!({"historyLimited":true,"alerts":[]});
        assert!(scan_status(&unknown)
            .unwrap()
            .contains("Block scan coverage unknown."));
        let both = json!({"historyLimited":true,"unreadableHeights":17,"alerts":[]});
        let warning = scan_status(&both).unwrap();
        assert!(warning.contains("History limit reached"));
        assert!(warning.contains("17"));
        assert!(!warning.contains("No openings"));
        let row = json!({"unreadableHeights":17,"alerts":[]});
        let warning = scan_status(&row).unwrap();
        assert!(warning.contains("17"));
        assert!(!warning.contains("No openings"));
        assert!(scan_status(&json!({"alerts":[]}))
            .unwrap()
            .contains("unknown"));
        assert!(scan_status(&json!({"unreadableHeights":0,"alerts":[]}))
            .unwrap()
            .contains("No openings"));
        assert!(scan_status(&json!({"unreadableHeights":0,"alerts":[{}]})).is_none());
    }
}
