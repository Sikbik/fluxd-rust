//! Timelocks are the only active vault type. Older deposits retain a
//! separate withdrawal view, without any address generation or receive QR.
use super::*;

impl TuiState {
    pub(super) fn has_legacy_vaults(&self) -> bool {
        !self.is_remote
            && self
                .pq_vault
                .as_ref()
                .is_some_and(|store| !store.vaults.is_empty())
    }

    pub(super) fn showing_legacy_vaults(&self) -> bool {
        self.wallet_mode == WalletMode::Timelock
            && self.legacy_vaults_open
            && self.has_legacy_vaults()
    }

    pub(super) fn toggle_legacy_vaults(&mut self) {
        if self.wallet_mode != WalletMode::Timelock || !self.has_legacy_vaults() {
            return;
        }
        self.close_qr_popup();
        self.legacy_vaults_open = !self.legacy_vaults_open;
        self.wallet_force_refresh = true;
        self.wallet_status = None;
    }
}

pub(super) fn draw(frame: Frame<'_, '_>, state: &mut TuiState, area: Rect) {
    if state.showing_legacy_vaults() {
        draw_legacy_vaults(frame, state, area);
        return;
    }
    if state.is_remote {
        draw_pq_timelock_view(frame, state, area);
        return;
    }

    let [primary, actions, content] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(area);
    let mut create = PillRow::new(primary);
    use timelocks::Action::*;
    let short = primary.width < 56;
    for (label, action) in [
        (
            if short { "I Inherit" } else { "I Inheritance" },
            Inheritance,
        ),
        ("C Clawback", Clawback),
        (if short { "r Import" } else { "r Import kit" }, Import),
    ] {
        create.pill(
            state,
            label,
            UiButtonAction::TimelockOpen(action),
            PillTone::Violet,
        );
    }
    if !state.pq_timelock_snapshot.rows.is_empty() {
        create.pill(
            state,
            "x Spend",
            UiButtonAction::TimelockOpen(Spend),
            PillTone::Primary,
        );
    }
    frame.render_widget(Paragraph::new(create.line()).style(style_base()), primary);
    let mut row = PillRow::new(actions);
    if state.has_legacy_vaults() {
        row.pill(
            state,
            "k Legacy sweep",
            UiButtonAction::ToggleLegacyVaults,
            PillTone::Normal,
        );
    }
    if !state.privacy_mode && state.active_wallet_qr_payload().is_some() {
        row.pill(
            state,
            if short { "c Copy" } else { "c Copy address" },
            UiButtonAction::WalletCopyReceiveAddress,
            PillTone::Normal,
        );
        row.pill(
            state,
            "Enter QR",
            UiButtonAction::WalletExpandQr,
            PillTone::Normal,
        );
    }
    row.pill(
        state,
        if row.remaining() < 20 {
            "m Test"
        } else {
            "m Test transaction"
        },
        UiButtonAction::WalletOpenTxSimulate,
        PillTone::Normal,
    );
    frame.render_widget(Paragraph::new(row.line()).style(style_base()), actions);
    draw_pq_timelock_view(frame, state, content);
}
