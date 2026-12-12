//! Local, opt-in address selection. The RPC's automatic batch stays collateral-only.
use super::*;
use crate::fluxnode_manager::{
    ClaimableAddressCandidate as Candidate, FluxnodeOwnershipKind as Owner,
    ManagedFluxnodesSnapshot,
};

#[derive(Default)]
pub(super) struct FusionAddresses {
    pub(super) rows: Vec<Candidate>,
    pub(super) selected: usize,
    pub(super) cursor: usize,
    offset: usize,
    manual: bool,
    first_ssp: Option<usize>,
}

impl TuiState {
    pub(super) fn update_managed_fluxnodes(&mut self, snapshot: ManagedFluxnodesSnapshot) {
        // A rename or a newly discovered node can reorder the table.
        let previous = self.selected_managed_fluxnode();
        self.managed_fluxnode_selected = previous
            .and_then(|old| {
                snapshot
                    .nodes
                    .iter()
                    .position(|n| n.txid == old.txid && n.vout == old.vout)
            })
            .unwrap_or_default();
        self.managed_fluxnodes = snapshot;
        self.refresh_fusion_addresses();
    }

    /// Build once per wallet refresh, never on a render or a cursor movement. Keep
    /// collateral metadata when the same owner also appears in the receive list.
    pub(super) fn refresh_fusion_addresses(&mut self) {
        let mut rows = Vec::new();
        let mut seen = HashSet::new();
        let mut add = |row: Candidate| {
            if !row.address.is_empty()
                && row.ownership.can_sign_start()
                && seen.insert(row.address.clone())
            {
                rows.push(row);
            }
        };
        for candidate in &self.managed_fluxnodes.claimable_addresses {
            add(candidate.clone());
        }
        for row in &self.wallet_addresses {
            if !matches!(
                row.kind,
                WalletAddressKind::TransparentReceive | WalletAddressKind::TransparentImported
            ) {
                continue;
            }
            add(Candidate {
                address: row.address.clone(),
                ownership: Owner::StandardP2pkh,
                node_count: 0,
                label: row.label.clone().unwrap_or_default(),
            });
        }
        if let Some(vault) = self
            .ssp_vault
            .as_ref()
            .filter(|v| v.is_paired_flux() && self.ssp_vault_error.is_none())
        {
            if let Ok(receive) = vault.derive_flux_receive_addresses(self.network) {
                for addr in receive {
                    add(Candidate {
                        address: addr.address,
                        ownership: Owner::SspMultisig {
                            type_index: addr.type_index,
                            address_index: addr.address_index,
                        },
                        node_count: 0,
                        label: format!("Receive #{}", addr.address_index),
                    });
                }
            }
        }

        let find = |address: &str| rows.iter().position(|r| r.address == address);
        let old = &self.fusion_addresses;
        let previous = old.rows.get(old.selected).and_then(|r| find(&r.address));
        let cursor = old.rows.get(old.cursor).and_then(|r| find(&r.address));
        let owner = self
            .selected_managed_fluxnode()
            .and_then(|n| find(&n.address));
        let manual = old.manual && previous.is_some();
        let selected = if manual { previous } else { owner }.unwrap_or_default();
        if previous != Some(selected) {
            self.clear_fusion_result();
        }
        if rows.is_empty() && self.wallet_modal == Some(WalletModal::FusionAddress) {
            self.close_top_layer();
        }
        self.fusion_addresses.first_ssp = rows
            .iter()
            .position(|r| matches!(r.ownership, Owner::SspMultisig { .. }));
        self.fusion_addresses.rows = rows;
        self.fusion_addresses.selected = selected;
        self.fusion_addresses.manual = manual;
        self.fusion_addresses.cursor = cursor.unwrap_or(selected);
    }

    fn clear_fusion_result(&mut self) {
        self.fusion_review = None;
        self.fusion_pa_quote = None;
        self.fusion_pa_error = None;
        self.fusion_last_claim_txid = None;
        if self.wallet_modal == Some(WalletModal::FusionClaim) {
            self.close_top_layer();
        }
    }

    pub(super) fn select_fusion_address(&mut self, index: usize, manual: bool) {
        if index >= self.fusion_addresses.rows.len() {
            return;
        }
        if self.fusion_addresses.selected != index {
            self.clear_fusion_result();
        }
        self.fusion_addresses.selected = index;
        self.fusion_addresses.manual = manual;
        if self.wallet_modal == Some(WalletModal::FusionAddress) {
            self.close_top_layer();
        }
    }

    pub(super) fn follow_fluxnode_owner(&mut self) {
        if let Some(node) = self.selected_managed_fluxnode() {
            if let Some(index) = self
                .fusion_addresses
                .rows
                .iter()
                .position(|r| r.address == node.address)
            {
                self.select_fusion_address(index, false);
            }
        }
    }

    pub(super) fn active_fusion_pa_address(&self) -> Option<(String, String, bool)> {
        let row = self
            .fusion_addresses
            .rows
            .get(self.fusion_addresses.selected)?;
        Some((
            row.address.clone(),
            row.ownership.short_label().to_owned(),
            matches!(row.ownership, Owner::SspMultisig { .. }),
        ))
    }

    /// Only a confirmed pairing that derives this exact address may supply a FluxID.
    pub(super) fn fusion_check_target(&self) -> Result<(String, Option<String>), &'static str> {
        let (addr, _, ssp) = self
            .active_fusion_pa_address()
            .ok_or("Choose a wallet address to check.")?;
        if !ssp {
            return Ok((addr, None));
        }
        let unavailable = "SSP address unavailable. Check pairing and refresh your nodes.";
        let vault = self
            .ssp_vault
            .as_ref()
            .filter(|v| v.is_paired_flux() && self.ssp_vault_error.is_none())
            .ok_or(unavailable)?;
        let addresses = vault
            .derive_flux_all_addresses(self.network)
            .map_err(|_| unavailable)?;
        if !addresses.iter().any(|a| a.address == addr) {
            return Err(unavailable);
        }
        Ok((
            addr,
            Some(vault.external_flux_id().map_err(|_| unavailable)?),
        ))
    }

    pub(super) fn open_fusion_addresses(&mut self) {
        if self.is_remote || self.fusion_addresses.rows.is_empty() {
            return;
        }
        self.fusion_addresses.cursor = self.fusion_addresses.selected;
        self.wallet_modal = Some(WalletModal::FusionAddress);
    }

    pub(super) fn move_fusion_cursor(&mut self, delta: isize) {
        let picker = &mut self.fusion_addresses;
        picker.cursor = picker
            .cursor
            .saturating_add_signed(delta)
            .min(picker.rows.len().saturating_sub(1));
    }

    pub(super) fn jump_to_ssp_address(&mut self) {
        if let Some(first) = self.fusion_addresses.first_ssp {
            self.fusion_addresses.cursor = first;
        }
    }
}

pub(super) fn handle_key(state: &mut TuiState, key: KeyCode) {
    match key {
        KeyCode::Esc => state.close_top_layer(),
        KeyCode::Up | KeyCode::BackTab => state.move_fusion_cursor(-1),
        KeyCode::Down | KeyCode::Tab => state.move_fusion_cursor(1),
        KeyCode::PageUp => state.move_fusion_cursor(-8),
        KeyCode::PageDown => state.move_fusion_cursor(8),
        KeyCode::Home => state.move_fusion_cursor(isize::MIN),
        KeyCode::End => state.move_fusion_cursor(isize::MAX),
        KeyCode::Char('s') | KeyCode::Char('S') => state.jump_to_ssp_address(),
        KeyCode::Enter => state.select_fusion_address(state.fusion_addresses.cursor, true),
        _ => {}
    }
}

pub(super) fn draw(frame: Frame<'_, '_>, state: &mut TuiState) {
    let total = state.fusion_addresses.rows.len();
    let (width, height) = modal_dimensions(frame.area(), 92, total.clamp(3, 14) as u16 + 6);
    let inner = begin_modal(
        frame,
        state,
        "Choose a Fusion address",
        th().brand,
        width,
        height,
        true,
    );
    let areas = modal_areas(inner);
    let view = areas.body.height as usize;
    let cursor = state.fusion_addresses.cursor;
    let start = list_window_start(&mut state.fusion_addresses.offset, cursor, total, view);
    let mut stack = RowStack::new(areas.body);
    state
        .hit
        .push_scroll(areas.body, ScrollTarget::FusionAddresses);
    for idx in start..total.min(start + view) {
        let Some(rect) = stack.next_row() else { break };
        let action = UiButtonAction::FusionSelectAddress(idx);
        state.register_button(rect, action);
        let row = &state.fusion_addresses.rows[idx];
        let style = if idx == cursor {
            style_selected()
        } else if state.is_hovered(rect, action) {
            style_surface().bg(th().raised)
        } else {
            style_surface()
        };
        let address = if state.privacy_mode {
            crate::tui_features::mask_address(&row.address)
        } else {
            row.address.clone()
        };
        let owner = row.ownership.short_label();
        let hint = if row.node_count > 0 {
            format!(
                "{} node{}",
                row.node_count,
                if row.node_count == 1 { "" } else { "s" }
            )
        } else if state.privacy_mode {
            String::new()
        } else {
            sanitize_terminal_text(&row.label)
        };
        let marker = if idx == state.fusion_addresses.selected {
            "✓"
        } else {
            " "
        };
        let line = format!("{owner:<17} {address}  {hint}");
        let w = rect.width as usize;
        let line = format!(" {marker} {}", shorten(&line, w.saturating_sub(3)));
        stack.push(Line::from(Span::styled(pad_right(&line, w), style)));
    }
    stack.render(frame, style_surface());
    render_lines(
        frame,
        areas.status,
        vec![muted_line(
            "Choosing an address stays local. Press F afterward to check rewards.",
        )],
        style_surface(),
    );
    let mut actions = vec![
        (
            "Select (Enter)",
            UiButtonAction::ModalSubmit,
            PillTone::Active,
        ),
        ("Cancel (Esc)", UiButtonAction::ModalClose, PillTone::Normal),
    ];
    if state.fusion_addresses.first_ssp.is_some() && total > view {
        actions.push((
            "Jump to SSP (s)",
            UiButtonAction::FusionJumpToSsp,
            PillTone::Normal,
        ));
    }
    draw_modal_actions(
        frame,
        state,
        areas.actions,
        &actions,
        &format!("↑↓ move   {} / {total}", (cursor + 1).min(total)),
    );
}
