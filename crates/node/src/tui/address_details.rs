//! Local address actions. Pin the selected address and check for a valid
//! single-key authorization on every render and explicit copy.
use super::*;
use crate::wallet::{address_export::AddressExport, WalletError};

const ENDED: &str = "Export ended. Select the address and authenticate again.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Action {
    Export,
    Address,
    History,
    Receive,
    Authenticate,
    Reveal,
    Copy,
    ConfirmCopy,
    CancelCopy,
    Recovery,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Details,
    Authenticate,
    Masked,
    Revealed,
    ConfirmCopy,
}

#[derive(PartialEq, Eq)]
struct Target {
    address: String,
    kind: Option<WalletAddressKind>,
    mode: WalletMode,
    network: Network,
}

impl Target {
    fn selected(state: &TuiState) -> Option<Self> {
        if state.is_remote || state.screen != Screen::Wallet || state.privacy_mode {
            return None;
        }
        let (address, kind) = match state.wallet_mode {
            WalletMode::Standard if !state.wallet_coin_control_open => {
                let index = state.wallet_selected_address;
                if !state.wallet_visible_indices().contains(&index) {
                    return None;
                }
                let row = state.wallet_addresses.get(index)?;
                (row.address.clone(), Some(row.kind))
            }
            WalletMode::SspMultisig => {
                let addresses = state
                    .ssp_vault
                    .as_ref()
                    .filter(|vault| vault.is_paired_flux() && state.ssp_vault_error.is_none())?
                    .derive_flux_receive_addresses(state.network)
                    .ok()?;
                (
                    addresses.get(state.ssp_selected_addr)?.address.clone(),
                    None,
                )
            }
            WalletMode::PqVault if !state.pq_timelock_open => {
                let vault = state.selected_pq_vault()?;
                if vault.archived || vault.spent_txid.is_some() {
                    return None;
                }
                (vault.address.clone(), None)
            }
            _ => return None,
        };
        Some(Self {
            address,
            kind,
            mode: state.wallet_mode,
            network: state.network,
        })
    }

    fn exportable(&self) -> bool {
        matches!(
            self.kind,
            Some(
                WalletAddressKind::TransparentReceive
                    | WalletAddressKind::TransparentChange
                    | WalletAddressKind::TransparentImported
                    | WalletAddressKind::Sapling
                    | WalletAddressKind::SaplingImported
            )
        )
    }

    fn shielded(&self) -> bool {
        self.kind.is_some_and(|kind| !kind.is_transparent())
    }

    fn unverified(&self, state: &TuiState) -> bool {
        self.kind.is_none()
            && (state.wallet_integrity_alert.is_some()
                || (state.wallet_encrypted == Some(true)
                    && state.wallet_unlocked_until.unwrap_or(0) <= unix_seconds()))
    }
}

pub(super) struct Dialog {
    target: Target,
    phase: Phase,
    pass: Zeroizing<String>,
    session: Option<AddressExport>,
    copy_prompt_visible: bool,
    error: Option<&'static str>,
}

impl Dialog {
    pub(super) fn resized(&mut self) {
        if matches!(self.phase, Phase::Revealed | Phase::ConfirmCopy) {
            self.phase = Phase::Masked;
            self.copy_prompt_visible = false;
        }
    }

    pub(super) fn input(&mut self) -> Option<(InputKind, &mut String)> {
        if self.phase == Phase::Authenticate {
            Some((InputKind::Passphrase, &mut self.pass))
        } else {
            None
        }
    }

    fn available(&self, state: &TuiState) -> bool {
        self.target.exportable()
            && state.wallet_integrity_alert.is_none()
            && state.wallet_encrypted == Some(true)
    }

    fn valid(&self, state: &TuiState) -> bool {
        if state.layer() != Layer::Wallet(WalletModal::AddressDetails)
            || Target::selected(state).as_ref() != Some(&self.target)
        {
            return false;
        }
        if self.phase == Phase::Details {
            return true;
        }
        if !self.available(state) {
            return false;
        }
        let Some(auth) = self.session.as_ref() else {
            return self.phase == Phase::Authenticate;
        };
        auth.valid(state.network)
    }

    pub(super) fn copy_confirmed(
        &self,
        send: impl FnOnce(&str) -> Result<(), String>,
    ) -> Result<(), &'static str> {
        if self.phase != Phase::ConfirmCopy || !self.copy_prompt_visible {
            return Err(ENDED);
        }
        let mut sent = false;
        self.with_key(|key| sent = send(key).is_ok())?;
        sent.then_some(()).ok_or("Clipboard unavailable.")
    }

    fn with_key(&self, consume: impl FnOnce(&str)) -> Result<(), &'static str> {
        self.session
            .as_ref()
            .ok_or(ENDED)?
            .with_key(self.target.network, consume)
            .then_some(())
            .ok_or(ENDED)
    }
}

pub(super) fn open(state: &mut TuiState) {
    let Some(target) = Target::selected(state) else {
        let msg = if state.is_remote {
            "Address details require a local wallet."
        } else if state.privacy_mode {
            "Turn off Privacy Mode to view address details."
        } else if state.wallet_mode == WalletMode::PqVault {
            "Select an active vault. Never reuse a spent vault address."
        } else if state.wallet_mode == WalletMode::SspMultisig {
            "Check SSP pairing and select a verified receive address."
        } else {
            "Select a wallet address first."
        };
        state.toast(ToastTone::Warning, msg);
        return;
    };
    state.wallet_status = None;
    state.wallet_modal = Some(WalletModal::AddressDetails);
    state.address_details = Some(Dialog {
        target,
        phase: Phase::Details,
        pass: Zeroizing::new(String::with_capacity(4 * InputKind::Passphrase.max_chars())),
        session: None,
        copy_prompt_visible: false,
        error: None,
    });
}

pub(super) fn close(state: &mut TuiState) {
    if state.wallet_modal == Some(WalletModal::AddressDetails) {
        state.wallet_modal = None;
    }
    if state.address_details.take().is_some() {
        state.wallet_force_refresh = true;
    }
}

pub(super) fn focus_lost(state: &mut TuiState) {
    // Keep an empty prompt available when switching to a password manager.
    // Once authorized, any loss of focus destroys the whole export.
    if let Some(dialog) = state.address_details.as_mut() {
        if dialog.phase == Phase::Authenticate {
            dialog.pass.zeroize();
            dialog.error = None;
        } else {
            close(state);
        }
    }
}

pub(super) fn tick(state: &mut TuiState, now: Instant) -> bool {
    let Some(dialog) = state.address_details.as_ref() else {
        return false;
    };
    if dialog
        .session
        .as_ref()
        .is_some_and(|session| now >= session.deadline())
        || !dialog.valid(state)
    {
        close(state);
        return true;
    }
    dialog.session.is_some()
}

pub(super) fn handle_key(
    key: KeyEvent,
    state: &mut TuiState,
    ops: Option<&InProcessWalletOps<'_>>,
) {
    use Action::*;
    if key.code == KeyCode::Esc {
        close(state);
        return;
    }
    let Some(dialog) = state.address_details.as_ref() else {
        return;
    };
    if dialog.phase == Phase::Authenticate && key.code != KeyCode::Enter {
        edit_focused_input(key, state);
        return;
    }
    let action = match (dialog.phase, key.code) {
        (Phase::Details, KeyCode::Char('e' | 'E')) => Export,
        (Phase::Details, KeyCode::Char('c')) => Address,
        (Phase::Details, KeyCode::Char('o')) => History,
        (Phase::Details, KeyCode::Enter) => Receive,
        (Phase::Details, KeyCode::Char('B')) => Recovery,
        (Phase::Authenticate, KeyCode::Enter) => Authenticate,
        (Phase::Masked | Phase::Revealed, KeyCode::Char('r' | 'R')) => Reveal,
        (Phase::Masked | Phase::Revealed, KeyCode::Char('c' | 'C')) => Copy,
        (Phase::ConfirmCopy, KeyCode::Enter) => ConfirmCopy,
        (Phase::ConfirmCopy, KeyCode::Char('n' | 'N')) => CancelCopy,
        (_, KeyCode::Char('L')) => {
            close(state);
            tui_wallet_lock(state, ops);
            return;
        }
        (_, KeyCode::Char('P')) => {
            state.set_privacy_mode(true);
            return;
        }
        _ => return,
    };
    act(action, state, ops);
}

pub(super) fn act(action: Action, state: &mut TuiState, ops: Option<&InProcessWalletOps<'_>>) {
    use Action::*;
    let Some(dialog) = state.address_details.as_ref() else {
        return;
    };
    if !dialog.valid(state) {
        close(state);
        return;
    }
    let available = dialog.available(state);
    let mode = dialog.target.mode;
    let unverified = dialog.target.unverified(state);
    let Some(dialog) = state.address_details.as_mut() else {
        return;
    };
    match (dialog.phase, action) {
        (Phase::Details, Export) if available && ops.is_some() => {
            dialog.phase = Phase::Authenticate;
        }
        (Phase::Details, Address) if !unverified => {
            let address = dialog.target.address.clone();
            copy_feedback(state, &address, "Address");
        }
        (Phase::Details, History)
            if !unverified && !dialog.target.shielded() && state.network == Network::Mainnet =>
        {
            let url = explorer_address_url(&dialog.target.address);
            explorer_feedback(state, &url);
        }
        (Phase::Details, Receive) if mode == WalletMode::Standard => {
            close(state);
            state.open_qr_popup();
        }
        (Phase::Details, Recovery) if mode != WalletMode::Standard => {
            close(state);
            if mode == WalletMode::SspMultisig {
                open_ssp_seed_modal(state);
            } else {
                tui_pq_open_seed_modal(state, ops);
            }
        }
        (Phase::Authenticate, Authenticate) => {
            let Some(ops) = ops else {
                close(state);
                return;
            };
            if dialog.pass.is_empty() {
                dialog.error = Some("Enter your wallet passphrase.");
                return;
            }
            let result = AddressExport::authorize(
                ops.wallet,
                dialog.target.network,
                &dialog.target.address,
                dialog.target.shielded(),
                &dialog.pass,
            );
            dialog.pass.zeroize();
            match result {
                Ok(auth) => {
                    dialog.phase = Phase::Masked;
                    dialog.error = None;
                    dialog.session = Some(auth);
                    state.wallet_force_refresh = true;
                }
                Err(err) => {
                    dialog.error = Some(match err {
                        WalletError::IncorrectPassphrase => {
                            "Incorrect wallet passphrase. Try again."
                        }
                        WalletError::InvalidSecretKey => "No spending key for this address.",
                        _ => "Cannot export this key. Check the wallet status.",
                    });
                    state.wallet_force_refresh = true;
                }
            }
        }
        (Phase::Masked, Reveal) => dialog.phase = Phase::Revealed,
        (Phase::Revealed, Reveal) | (Phase::ConfirmCopy, CancelCopy) => {
            dialog.phase = Phase::Masked
        }
        (Phase::Masked | Phase::Revealed, Copy) => {
            dialog.phase = Phase::ConfirmCopy;
            dialog.copy_prompt_visible = false;
        }
        (Phase::ConfirmCopy, ConfirmCopy) if dialog.copy_prompt_visible => {
            let result = dialog.copy_confirmed(clipboard_copy);
            close(state);
            if let Err(message) = result {
                state.toast(ToastTone::Error, message);
            } else {
                state.toast(
                    ToastTone::Success,
                    "Copy requested. Clear clipboard history after use.",
                );
            }
        }
        _ => {}
    }
}

fn origin(target: &Target, state: &TuiState) -> &'static str {
    use WalletAddressKind::*;
    match target.kind {
        Some(TransparentImported) => "Transparent  /  Imported key",
        Some(SaplingImported) => "Sapling  /  Imported spending key",
        Some(TransparentWatch | SaplingWatch) => "Watch only",
        Some(TransparentChange) => "Transparent  /  Change",
        Some(TransparentReceive) if state.wallet_hd_meta.is_some() => "Transparent  /  HD wallet",
        Some(TransparentReceive) => "Transparent  /  Legacy wallet",
        Some(Sapling) if state.wallet_hd_meta.is_some() => "Sapling  /  HD wallet",
        Some(Sapling) => "Sapling  /  Legacy wallet",
        None if target.mode == WalletMode::SspMultisig => "SSP  /  2-of-2 mobile multisig",
        None => "Post Quantum  /  Hash vault",
    }
}

pub(super) fn draw(frame: Frame<'_, '_>, state: &mut TuiState) {
    use Action::*;
    use UiButtonAction::{AddressAction as Button, ModalClose};
    let Some(dialog) = state.address_details.as_ref() else {
        return;
    };
    if !dialog.valid(state) {
        close(state);
        return;
    }
    let title = match dialog.phase {
        Phase::Details => "Address details",
        Phase::ConfirmCopy => "Copy secret to clipboard?",
        _ if dialog.target.shielded() => "Export Sapling spending key",
        _ => "Export private key (WIF)",
    };
    let (width, height) = modal_dimensions(
        frame.area(),
        78,
        if dialog.target.shielded() { 19 } else { 15 },
    );
    let inner = begin_modal(frame, state, title, th().brand, width, height, true);
    let areas = modal_areas(inner);
    let Some(dialog) = state.address_details.as_mut() else {
        return;
    };
    // A queued Enter must never bypass the clipboard warning, including
    // after resizing to a terminal that cannot display the whole dialog.
    let min_rows = if dialog.target.shielded() { 9 } else { 8 };
    if areas.body.width < 36 || areas.body.height < min_rows {
        dialog.resized();
        render_wrapped(
            frame,
            inner,
            vec![muted_line(
                "Enlarge the terminal to see address details. Esc closes.",
            )],
            style_surface(),
        );
        return;
    }
    dialog.copy_prompt_visible = dialog.phase == Phase::ConfirmCopy;
    let Some(dialog) = state.address_details.as_ref() else {
        return;
    };
    let w = areas.body.width as usize;
    let target = &dialog.target;
    let mut lines = vec![Line::styled(origin(target, state), style_accent())];
    let mut actions = Vec::new();
    let mut info = String::new();
    let mut key_area = None;
    let address = sanitize_terminal_text(&target.address);
    for chunk in address.as_bytes().chunks(w) {
        lines.push(Line::styled(
            String::from_utf8_lossy(chunk).into_owned(),
            style_value(),
        ));
    }
    lines.push(Line::default());
    match dialog.phase {
        Phase::Details => {
            let note = if !target.exportable() {
                match target.mode {
                    WalletMode::SspMultisig => "Both signers are required. Back up the wallet and the mobile key separately. No single private key controls this address.",
                    WalletMode::PqVault => "Spending requires the vault script, signing keys and secret preimages. Keep a current wallet backup and the matching vault recovery phrase.",
                    _ => "Watch only. This wallet has no private spending key for this address.",
                }
            } else if state.wallet_integrity_alert.is_some() {
                "Export blocked by a wallet integrity alert. Resolve it before exporting keys."
            } else if state.wallet_encrypted != Some(true) {
                "Encrypt the wallet before exporting. Close this panel and press E in Standard."
            } else if target.kind.is_some_and(WalletAddressKind::is_imported) {
                "Keep a separate backup of this imported key. Your current recovery phrase may not restore it."
            } else if target.shielded() {
                "The spending key can control multiple shielded addresses in this account."
            } else {
                "For a full wallet backup use W in Standard. Export this key only to import the selected address into another trusted wallet."
            };
            lines.push(Line::styled(note, style_text()));
            if dialog.available(state) {
                let label = if target.shielded() {
                    "e Export spending key"
                } else {
                    "e Export private key"
                };
                actions.push((label, Button(Export), PillTone::Warning));
            } else if target.kind.is_none() {
                actions.push(("B Recovery", Button(Recovery), PillTone::Active));
            }
            if target.unverified(state) {
                info = "Address unverified. Unlock the wallet and check its status first.".into();
            } else {
                actions.push(("c Copy address", Button(Address), PillTone::Normal));
            }
            if target.mode == WalletMode::Standard {
                actions.push(("Enter QR", Button(Receive), PillTone::Normal));
            }
            if !target.unverified(state) && !target.shielded() && state.network == Network::Mainnet
            {
                actions.push(("o Explorer", Button(History), PillTone::Normal));
            }
        }
        Phase::Authenticate => {
            let warning = if target.shielded() {
                "Anyone with this key can spend funds across this Sapling account."
            } else {
                "Anyone with this private key can spend funds at this address."
            };
            lines.push(Line::styled(warning, style_warn()));
            lines.push(Line::default());
            lines.push(Line::styled("Wallet passphrase", style_text()));
            lines.push(Line::styled(
                input_view(&"•".repeat(dialog.pass.chars().count()), true, w),
                style_selected(),
            ));
            info = if state.wallet_unlocked_until.unwrap_or_default() > unix_seconds() {
                "Confirm again for this export. Your existing unlock timer stays unchanged."
            } else {
                "Only this key is available for 30 seconds. The daemon wallet stays locked."
            }
            .to_owned();
            actions.push(("Enter Authenticate", Button(Authenticate), PillTone::Active));
        }
        Phase::Masked | Phase::Revealed => {
            let revealed = dialog.phase == Phase::Revealed;
            if revealed {
                key_area = Some(Rect::new(
                    areas.body.x,
                    areas.body.y + lines.len() as u16,
                    areas.body.width,
                    areas.body.height.saturating_sub(lines.len() as u16),
                ));
            } else {
                lines.push(Line::styled("•••• •••• •••• ••••   Hidden", style_muted()));
            }
            let seconds = dialog.session.as_ref().map_or(0, |s| {
                s.deadline()
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .div_ceil(1000)
            });
            info = format!("Closes in {seconds}s. Keep your screen private. Never share this key.");
            actions.push((
                if revealed { "r Hide" } else { "r Reveal" },
                Button(Reveal),
                PillTone::Active,
            ));
            actions.push(("c Copy key…", Button(Copy), PillTone::Warning));
        }
        Phase::ConfirmCopy => {
            lines.push(Line::styled("Clipboard managers and other apps may retain this key even after this window closes.", style_warn()));
            info = "Only continue on a trusted device. Clear clipboard history after use.".into();
            actions.push(("Enter Copy key", Button(ConfirmCopy), PillTone::Danger));
            actions.push(("n Back", Button(CancelCopy), PillTone::Normal));
        }
    }
    render_wrapped(frame, areas.body, lines, style_surface());
    if let Some(area) = key_area {
        // Both encodings are ASCII. Write borrowed chunks straight into terminal
        // cells. Never truncate a key, put it in a toast or cache a plaintext line.
        let result = dialog.with_key(|key| {
            if key.len() > w * area.height as usize {
                info = "Enlarge the terminal to reveal the full key.".into();
                return;
            }
            for (row, chunk) in key.as_bytes().chunks(w).enumerate() {
                if let Ok(text) = std::str::from_utf8(chunk) {
                    frame
                        .buffer_mut()
                        .set_string(area.x, area.y + row as u16, text, style_value());
                }
            }
        });
        if let Err(message) = result {
            close(state);
            state.toast(ToastTone::Error, message);
            return;
        }
    }
    let status = match dialog.error {
        Some(message) => Line::styled(message, style_error()),
        None => muted_line(info),
    };
    render_wrapped(frame, areas.status, vec![status], style_surface());
    let close_label =
        if pills_width(actions.iter().map(|(label, _, _)| *label)) + 11 <= areas.actions.width {
            "Esc Close"
        } else {
            "Esc"
        };
    actions.push((close_label, ModalClose, PillTone::Normal));
    draw_modal_actions(frame, state, areas.actions, &actions, "");
}
