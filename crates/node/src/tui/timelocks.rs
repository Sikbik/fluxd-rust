//! Local timelock dialogs. Fields are public metadata and file paths only.
//! Secret material never enters the TUI's input, redraw or notification state.
use super::*;
use crate::pq_timelock::{PqTimelockVaultKind as Kind, TimelockSpendBranch as Branch};
use crate::rpc::timelock::{self, BackupFolder};

mod reader;
mod view;
pub(super) use reader::SweepReader;
pub(super) use view::draw;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Action {
    Inheritance,
    Clawback,
    Import,
    Spend,
}

struct Field {
    label: &'static str,
    kind: InputKind,
    hint: &'static str,
    value: String,
}

impl Field {
    fn new(label: &'static str, kind: InputKind, hint: &'static str) -> Self {
        Self {
            label,
            kind,
            hint,
            value: String::new(),
        }
    }
}

enum Review {
    Import(timelock::Import),
    Queued(timelock::Withdrawal, u32),
    Scanning,
    Spend(Box<timelock::SweepPlan>),
    Create { folder: BackupFolder, locktime: u32 },
}

// Pin the source when the dialog opens. Refreshing the list cannot change it.
struct Target {
    address: String,
    locktime: u32,
    branch: Branch,
}

impl Target {
    fn alternate(&self) -> Branch {
        match self.branch {
            Branch::Owner => Branch::Heir,
            Branch::Heir => Branch::Owner,
            Branch::Emergency => Branch::HotDelayed,
            Branch::HotDelayed => Branch::Emergency,
        }
    }
}

pub(super) struct Form {
    target: Option<Target>,
    action: Action,
    fields: Vec<Field>,
    focus: usize,
    review: Option<Review>,
    displayed: bool,
}

pub(super) fn invalidate_review(state: &mut TuiState) {
    if let Some(form) = state.timelock_form.as_mut() {
        form.displayed = false;
    }
}

pub(super) fn close(state: &mut TuiState) {
    if state.wallet_modal == Some(WalletModal::Timelock) {
        state.timelock_form = None;
        state.wallet_modal = None;
        state.wallet_status = None;
    }
}

// A filtered or truncated paste could point at a different file, key or address.
// File fields accept a complete path only, never the contents of a kit.
pub(super) fn paste(state: &mut TuiState, text: &str) -> bool {
    let Some((kind, buf)) = state.focused_input() else {
        return false;
    };
    let text = text.trim_end_matches(['\r', '\n']);
    let valid = !text.chars().any(crate::p2p::is_unsafe_terminal_char)
        && buf.chars().count() + text.chars().count() <= kind.max_chars()
        && match kind {
            InputKind::FilePath => buf.is_empty() && Path::new(text).is_absolute(),
            InputKind::Hex => {
                buf.len() + text.len() <= 66 && text.bytes().all(|b| b.is_ascii_hexdigit())
            }
            InputKind::Amount => text.bytes().all(|b| b.is_ascii_digit()),
            _ => text.chars().all(|ch| kind.accepts(ch, buf)),
        };
    if valid {
        buf.push_str(text);
        state.wallet_status = None;
    } else {
        state.wallet_status = Some(
            if kind == InputKind::FilePath {
                "Paste an absolute path into an empty field. Keep secrets in files."
            } else {
                "Invalid or oversized paste. Field unchanged."
            }
            .into(),
        );
    }
    true
}

impl Form {
    fn new(action: Action) -> Self {
        use InputKind::*;
        let label = Field::new("Label", Label, "Optional name for this wallet.");
        let fields = match action {
            Action::Inheritance | Action::Clawback => {
                let heir = action == Action::Inheritance;
                vec![
                    if heir {
                        Field::new(
                            "Locktime",
                            Amount,
                            "Future block height or Unix time in seconds (500000000 or above).",
                        )
                    } else {
                        Field::new(
                            "Delay",
                            Amount,
                            "Blocks from the current tip until the hot key can spend.",
                        )
                    },
                    Field::new(
                        "Kit folder",
                        FilePath,
                        "Full path to an existing folder on encrypted offline storage.",
                    ),
                    if heir {
                        Field::new(
                            "Heir pubkey",
                            Hex,
                            "Optional compressed public key. Leave empty to generate an heir key.",
                        )
                    } else {
                        Field::new(
                            "Emergency key",
                            Hex,
                            "Required compressed public key from a separate offline wallet.",
                        )
                    },
                    Field::new(
                        "SHA-256",
                        Hex,
                        "Optional external preimage hash, 64 hex digits. Requires the public key.",
                    ),
                    label,
                ]
            }
            Action::Import => vec![
                Field::new(
                    "Recovery kit",
                    FilePath,
                    "Full path to the JSON kit file. Keep the file to spend later.",
                ),
                label,
            ],
            Action::Spend => vec![
                Field::new(
                    "Destination",
                    Address,
                    "Transparent destination for the entire sweep.",
                ),
                Field::new(
                    "Fee (zat)",
                    Amount,
                    "Optional minimum fee in zatoshis. Default 10000.",
                ),
                Field::new(
                    "Kit file",
                    FilePath,
                    "Optional path to the recovery kit for this branch.",
                ),
                Field::new(
                    "Key file",
                    FilePath,
                    "Optional path to an external WIF file.",
                ),
                Field::new(
                    "Secret file",
                    FilePath,
                    "Optional path to the 32-byte preimage in hex.",
                ),
            ],
        };
        Self {
            action,
            target: None,
            fields,
            focus: 0,
            review: None,
            displayed: false,
        }
    }

    fn value(&self, index: usize) -> &str {
        self.fields[index].value.trim()
    }

    pub(super) fn focused_input(&mut self) -> Option<(InputKind, &mut String)> {
        if self.review.is_some() {
            return None;
        }
        let f = self.fields.get_mut(self.focus)?;
        Some((f.kind, &mut f.value))
    }

    fn creation(&self, ops: &InProcessWalletOps<'_>) -> Result<timelock::Creation, String> {
        let kind = if self.action == Action::Inheritance {
            Kind::Inheritance
        } else {
            Kind::Clawback
        };
        let when = self
            .value(0)
            .parse::<u32>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                format!(
                    "Enter a positive whole number for {}.",
                    self.fields[0].label
                )
            })?;
        timelock::review_creation(
            ops.chainstate,
            ops.chain_params,
            kind,
            when,
            self.value(2),
            self.value(3),
            self.value(4),
        )
    }

    fn prepare(&self, ops: &InProcessWalletOps<'_>) -> Result<Review, String> {
        match self.action {
            Action::Inheritance | Action::Clawback => {
                let request = self.creation(ops)?;
                let folder = BackupFolder::open(Path::new(self.value(1)))?;
                Ok(Review::Create {
                    folder,
                    locktime: request.locktime,
                })
            }
            Action::Import => {
                timelock::Import::read(self.value(0), self.value(1), ops.chain_params)
                    .map(Review::Import)
            }
            Action::Spend => {
                let source = self.target.as_ref().ok_or("Select a vault first.")?;
                let requested_fee_zat = if self.value(1).is_empty() {
                    VAULT_SPEND_FEE_ZAT
                } else {
                    self.value(1)
                        .parse::<i64>()
                        .map_err(|_| "Fee must be whole zatoshis.")?
                };
                let request = timelock::Withdrawal {
                    vault_addr: source.address.clone(),
                    branch: source.branch,
                    destination: self.value(0).to_owned(),
                    requested_fee_zat,
                };
                Ok(Review::Queued(request, source.locktime))
            }
        }
    }

    fn commit(
        &self,
        review: Review,
        ops: &InProcessWalletOps<'_>,
    ) -> Result<(String, String), String> {
        match review {
            Review::Queued(..) | Review::Scanning => {
                Err("Wait for the input check to finish.".into())
            }
            Review::Import(request) => request.save(ops.wallet),
            Review::Spend(plan) => plan.submit(
                ops.chainstate,
                ops.mempool,
                ops.mempool_policy,
                ops.mempool_metrics,
                ops.fee_estimator,
                ops.mempool_flags,
                ops.wallet,
                ops.chain_params,
                ops.tx_announce,
                self.value(2),
                self.value(3),
                self.value(4),
            ),
            Review::Create { folder, locktime } => {
                let request = self.creation(ops)?;
                if request.locktime != locktime {
                    return Err("The chain tip changed. Review the new unlock height.".into());
                }
                let address = request.save(ops.wallet, ops.chain_params, &folder)?;
                Ok((address, "Vault saved. Separate the two kits in the vault address folder before depositing.".into()))
            }
        }
    }
}

fn available<'a, 'b>(
    state: &TuiState,
    ops: Option<&'a InProcessWalletOps<'b>>,
) -> Result<&'a InProcessWalletOps<'b>, String> {
    if state.is_remote
        || state.screen != Screen::Wallet
        || state.wallet_mode != WalletMode::Timelock
        || state.showing_legacy_vaults()
    {
        return Err("Use the local Timelocks tab.".into());
    }
    if state.privacy_mode {
        return Err("Turn off Privacy Mode to review timelock details.".into());
    }
    let ops = ops.ok_or_else(|| wallet_ops_unavailable(false))?;
    ops.wallet
        .lock()
        .map_err(|_| "Wallet unavailable.")?
        .require_unlocked_mut()
        .map_err(|_| "Unlock the wallet with E first.".to_string())?;
    Ok(ops)
}

pub(super) fn open(state: &mut TuiState, ops: Option<&InProcessWalletOps<'_>>, action: Action) {
    if state.layer() != Layer::Base || state.showing_legacy_vaults() {
        return;
    }
    if let Err(err) = available(state, ops) {
        state.wallet_status = Some(err);
        return;
    }
    state.wallet_status = None;
    let mut form = Form::new(action);
    if action == Action::Spend {
        let Some(row) = state
            .pq_timelock_snapshot
            .rows
            .get(state.pq_timelock_selected)
        else {
            state.wallet_status = Some("Select a timelocked vault first.".into());
            return;
        };
        form.target = Some(Target {
            address: row.address.clone(),
            locktime: row.locktime,
            branch: match row.kind {
                Kind::Inheritance => Branch::Owner,
                Kind::Clawback => Branch::HotDelayed,
            },
        });
    }
    state.timelock_form = Some(form);
    state.wallet_modal = Some(WalletModal::Timelock);
}

pub(super) fn review(state: &mut TuiState, ops: Option<&InProcessWalletOps<'_>>) {
    let ops = available(state, ops);
    let Some(form) = state.timelock_form.as_mut() else {
        return;
    };
    if form.review.is_some() {
        return;
    }
    match ops.and_then(|ops| form.prepare(ops)) {
        Ok(review) => {
            form.review = Some(review);
            form.displayed = false;
            state.wallet_status = None;
        }
        Err(err) => state.wallet_status = Some(err),
    }
}

pub(super) fn confirm(state: &mut TuiState, ops: Option<&InProcessWalletOps<'_>>) {
    if state.layer() != Layer::Wallet(WalletModal::Timelock) {
        return;
    }
    let checked = available(state, ops);
    let Some(form) = state.timelock_form.as_mut().filter(|f| f.displayed) else {
        return;
    };
    form.displayed = false;
    let Some(review) = form.review.take() else {
        return;
    };
    let spend = matches!(review, Review::Spend(_));
    let result = checked.and_then(|ops| form.commit(review, ops));
    // A signed sweep may record disclosure even when submission fails.
    if result.is_ok() || spend {
        state.refresh_timelock_snapshot(ops);
    }
    match result {
        Ok((address, status)) => {
            state.close_top_layer();
            if let Some(index) = state
                .pq_timelock_snapshot
                .rows
                .iter()
                .position(|r| r.address == address)
            {
                state.pq_timelock_selected = index;
            }
            state.wallet_status = Some(status);
        }
        Err(err) => state.wallet_status = Some(err),
    }
}

pub(super) fn back(state: &mut TuiState) {
    if let Some(form) = state.timelock_form.as_mut() {
        form.review = None;
        form.displayed = false;
        state.wallet_status = None;
    }
}

pub(super) fn focus(state: &mut TuiState, index: u8) {
    if let Some(form) = state.timelock_form.as_mut().filter(|f| f.review.is_none()) {
        if usize::from(index) < form.fields.len() {
            form.focus = usize::from(index);
            state.wallet_status = None;
        }
    }
}

pub(super) fn toggle(state: &mut TuiState) {
    if let Some(form) = state.timelock_form.as_mut().filter(|f| f.review.is_none()) {
        if let Some(target) = form.target.as_mut() {
            target.branch = target.alternate();
            for field in &mut form.fields[2..] {
                field.value.clear();
            }
            state.wallet_status = None;
        }
    }
}

pub(super) fn handle_key(
    key: KeyEvent,
    state: &mut TuiState,
    ops: Option<&InProcessWalletOps<'_>>,
) {
    let Some(form) = state.timelock_form.as_ref() else {
        return;
    };
    if form.review.is_some() {
        match key.code {
            KeyCode::Esc | KeyCode::Backspace => back(state),
            KeyCode::Char('Y') if !is_ctrl(&key) => confirm(state, ops),
            _ => {}
        }
        return;
    }
    let len = form.fields.len();
    match key.code {
        KeyCode::Esc => state.close_top_layer(),
        KeyCode::Enter => review(state, ops),
        KeyCode::Tab | KeyCode::Down => focus(state, ((form.focus + 1) % len) as u8),
        KeyCode::BackTab | KeyCode::Up => focus(state, ((form.focus + len - 1) % len) as u8),
        _ if is_ctrl_char(&key, 'f') => toggle(state),
        _ => {
            if edit_focused_input(key, state) {
                state.wallet_status = None;
            }
        }
    }
}
