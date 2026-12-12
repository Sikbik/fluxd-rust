//! Review a fixed set of collaterals and delegate changes before broadcasting START.
use super::*;
use crate::fluxnode_manager::{self, ManagedFluxnodesSnapshot, NamedDelegate, StartDelegates};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Review {
    targets: Vec<(String, usize)>,
    delegates: Vec<NamedDelegate>,
    active: bool,
}

impl Review {
    fn new(snapshot: &ManagedFluxnodesSnapshot, target: Option<&str>) -> Self {
        let targets = snapshot
            .startable_nodes()
            .filter(|n| target.is_none_or(|id| id == n.outpoint_str()))
            .map(|n| (n.outpoint_str(), n.on_chain_delegates_count.unwrap_or(0)))
            .collect();
        Self {
            targets,
            delegates: snapshot.delegates.clone(),
            active: snapshot.delegates_active(),
        }
    }

    fn on_chain(&self) -> usize {
        self.targets.iter().map(|(_, count)| count).sum()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Confirmation {
    Clear,
    Replace,
}

#[derive(Clone, Debug, Default)]
pub(super) struct FluxnodeStartForm {
    target: Option<String>,
    target_name: String,
    review: Review,
    pub(super) selected_delegates: Vec<bool>,
    cursor: usize,
    confirmation: Option<Confirmation>,
}

impl FluxnodeStartForm {
    fn checked(&self) -> usize {
        self.selected_delegates.iter().filter(|&&flag| flag).count()
    }

    fn can_clear(&self) -> bool {
        self.review.active && self.review.on_chain() > 0 && self.checked() == 0
    }

    pub(super) fn request_clear(&mut self) {
        if self.can_clear() {
            self.confirmation = Some(Confirmation::Clear);
        }
    }

    pub(super) fn toggle(&mut self, idx: usize) {
        if let Some(flag) = self.selected_delegates.get_mut(idx) {
            *flag = !*flag;
            self.cursor = idx;
            self.confirmation = None;
        }
    }

    fn selected_keys(&self) -> Vec<String> {
        // Pin the actual keys shown in the modal. The signer still requires each
        // one to be present in the verified local delegate store.
        self.review
            .delegates
            .iter()
            .zip(&self.selected_delegates)
            .filter(|(_, checked)| **checked)
            .map(|(delegate, _)| delegate.pubkey_hex.clone())
            .collect()
    }

    // Only an explicit Yes can approve a destructive operation. In particular,
    // repeated Enter events and the ordinary submit button cannot confirm it.
    fn approve<'a>(&mut self, confirmed: bool, keys: &'a [String]) -> Option<StartDelegates<'a>> {
        if confirmed {
            return match self.confirmation.take()? {
                Confirmation::Clear if self.can_clear() => Some(StartDelegates::Clear),
                Confirmation::Replace if self.checked() > 0 => Some(StartDelegates::Replace(keys)),
                _ => None,
            };
        }
        if self.confirmation.is_some() {
            return None;
        }
        if self.checked() == 0 {
            return Some(StartDelegates::Keep);
        }
        if self.review.on_chain() > 0 {
            self.confirmation = Some(Confirmation::Replace);
            return None;
        }
        Some(StartDelegates::Replace(keys))
    }
}

pub(super) fn open(state: &mut TuiState, start_all: bool) {
    if !ensure_wallet_unlocked_for_fluxnode_op(state) {
        return;
    }
    let node = if start_all {
        None
    } else {
        let Some(node) = state.selected_managed_fluxnode() else {
            state.toast(ToastTone::Warning, "No FluxNode selected.");
            return;
        };
        if let Some(reason) = node.start_blocked_reason.as_ref() {
            state.toast(ToastTone::Warning, reason.clone());
            return;
        }
        Some(node)
    };
    let target = node.map(|n| n.outpoint_str());
    let review = Review::new(&state.managed_fluxnodes, target.as_deref());
    if review.targets.is_empty() {
        state.toast(
            ToastTone::Warning,
            "No configured offline FluxNodes are ready to start.",
        );
        return;
    }
    let target_name = match node {
        Some(n) => sanitize_terminal_text(n.display_name()),
        None => format!("All offline nodes ({})", review.targets.len()),
    };
    let count = if review.active {
        review.delegates.len()
    } else {
        0
    };
    state.fluxnode_start_form = FluxnodeStartForm {
        target,
        target_name,
        review,
        selected_delegates: vec![true; count],
        ..Default::default()
    };
    state.clear_buttons();
    state.wallet_modal = Some(WalletModal::FluxnodeStart);
}

pub(super) fn key(state: &mut TuiState, code: KeyCode, ops: Option<&InProcessWalletOps<'_>>) {
    let form = &mut state.fluxnode_start_form;
    let len = form.selected_delegates.len();
    match code {
        KeyCode::Esc => state.close_top_layer(),
        KeyCode::Char('y' | 'Y') => submit(state, ops, true),
        _ if form.confirmation.is_some() => {}
        KeyCode::Char('c' | 'C') => form.request_clear(),
        KeyCode::Up => form.cursor = form.cursor.saturating_sub(1),
        KeyCode::Down if len > 0 => form.cursor = (form.cursor + 1).min(len - 1),
        KeyCode::Char(' ') => form.toggle(form.cursor),
        KeyCode::Enter => submit(state, ops, false),
        _ => {}
    }
}

pub(super) fn submit(
    state: &mut TuiState,
    wallet_ops: Option<&InProcessWalletOps<'_>>,
    confirmed: bool,
) {
    if state.wallet_modal != Some(WalletModal::FluxnodeStart) {
        return;
    }
    // Wait for a frame that actually displayed the confirmation, including
    // after a resize or multiple key presses in the same input batch.
    if confirmed
        && !state
            .hit
            .buttons
            .iter()
            .any(|button| button.action == UiButtonAction::FluxnodeConfirmStart)
    {
        return;
    }
    let form = &mut state.fluxnode_start_form;
    let keys = form.selected_keys();
    let Some(selection) = form.approve(confirmed, &keys) else {
        return;
    };
    state.hit.clear();
    let Some(ops) = wallet_ops else {
        state.toast(ToastTone::Warning, wallet_ops_unavailable(state.is_remote));
        return;
    };
    let snapshot = match fluxnode_manager::discover_managed_fluxnodes(
        ops.chainstate,
        ops.mempool,
        ops.wallet.as_ref(),
        ops.chain_params,
        &state.data_dir,
    ) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            state.toast(ToastTone::Error, err);
            return;
        }
    };
    // A refresh can reorder saved delegates or add eligible nodes during review.
    if form.review != Review::new(&snapshot, form.target.as_deref()) {
        state.update_managed_fluxnodes(snapshot);
        state.close_top_layer();
        state.toast(
            ToastTone::Warning,
            "Nodes or delegates changed. Review the start again.",
        );
        return;
    }
    if let Some(target) = form.target.as_deref() {
        let Some(node) = fluxnode_manager::find_discovered_node(&snapshot, target) else {
            state.toast(ToastTone::Error, "FluxNode no longer available.");
            return;
        };
        match fluxnode_manager::start_discovered_fluxnode_with_snapshot(
            ops.chainstate,
            ops.wallet.as_ref(),
            ops.mempool,
            ops.mempool_policy,
            ops.mempool_metrics,
            ops.fee_estimator,
            ops.mempool_flags,
            ops.chain_params,
            ops.tx_announce,
            &state.data_dir,
            node,
            snapshot.delegates_active(),
            selection,
            false,
        ) {
            Ok(outcome) if outcome.started => {
                let txid = outcome.start_txid.unwrap_or_default();
                state.close_top_layer();
                tui_fluxnode_refresh(state, wallet_ops);
                state.toast(
                    ToastTone::Success,
                    format!("✓ Started '{}' -> {txid}", outcome.name),
                );
            }
            Ok(outcome) => {
                let msg = outcome
                    .error
                    .unwrap_or_else(|| "FluxNode START failed".to_string());
                state.toast(ToastTone::Error, msg);
            }
            Err(err) => state.toast(ToastTone::Error, err),
        }
        return;
    }

    let outcomes = fluxnode_manager::start_all_discovered_fluxnodes(
        ops.chainstate,
        ops.wallet.as_ref(),
        ops.mempool,
        ops.mempool_policy,
        ops.mempool_metrics,
        ops.fee_estimator,
        ops.mempool_flags,
        ops.chain_params,
        ops.tx_announce,
        &state.data_dir,
        &snapshot,
        selection,
        false,
    );
    let ok_count = outcomes.iter().filter(|o| o.started).count();
    let fail_count = outcomes.len().saturating_sub(ok_count);
    state.close_top_layer();
    tui_fluxnode_refresh(state, wallet_ops);
    if fail_count == 0 {
        state.toast(
            ToastTone::Success,
            format!("✓ Broadcast START for {ok_count} FluxNode(s)"),
        );
    } else {
        state.toast(
            ToastTone::Warning,
            format!("Started {ok_count} FluxNode(s), {fail_count} failed"),
        );
    }
}

pub(super) fn draw(frame: Frame<'_, '_>, state: &mut TuiState) {
    use UiButtonAction::*;
    let form = &state.fluxnode_start_form;
    let (title, accent) = match form.confirmation {
        Some(Confirmation::Clear) => ("Clear delegates and start?", th().danger),
        Some(Confirmation::Replace) => ("Replace delegates and start?", th().warning),
        None if form.target.is_none() => ("Start All Offline FluxNodes", th().success),
        None => ("Start Managed FluxNode", th().success),
    };
    let (width, height) = modal_dimensions(frame.area(), 84, 18);
    let inner = begin_modal(frame, state, title, accent, width, height, false);
    let [body, status, actions] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(if inner.height >= 11 { 2 } else { 0 }),
        Constraint::Length(1),
    ])
    .areas(inner);
    let w = body.width as usize;
    let mut stack = RowStack::new(body);
    let form = &state.fluxnode_start_form;
    let total = form.review.on_chain();
    let selected = form.checked();
    let clearing = form.confirmation == Some(Confirmation::Clear);
    let replacing = total > 0 && selected > 0;
    let batch = form.target.is_none();
    let compact = body.height < 10;
    stack.push(modal_note(&form.target_name, w, style_value()));
    if !compact {
        if let Some(target) = &form.target {
            let outpoint = if state.privacy_mode {
                "••••••••••••".to_string()
            } else {
                shorten_middle(target, w.saturating_sub(10))
            };
            stack.push(modal_note(
                &format!("Outpoint  {outpoint}"),
                w,
                style_muted(),
            ));
        }
        stack.push(modal_note(
            "Signs and broadcasts a zero-fee START locally.",
            w,
            style_muted(),
        ));
    }

    let (verb, style) = if clearing {
        ("Clear", style_error())
    } else if replacing {
        ("Replace", style_warn())
    } else {
        ("Keep", style_ok())
    };
    let plural = if total == 1 { "" } else { "s" };
    let scope = if batch { " total" } else { "" };
    let summary = if total == 0 {
        "0 on-chain delegates".to_string()
    } else {
        format!("{verb} {total} on-chain delegate{plural}{scope}")
    };
    stack.push(modal_note(&summary, w, style));
    if clearing {
        stack.push(modal_note(
            "All current delegates will lose access.",
            w,
            style_error(),
        ));
        stack.push(modal_note(
            "Saved local keys will stay in the wallet.",
            w,
            style_muted(),
        ));
    } else if !form.review.active {
        stack.push(modal_note(
            "Updates require active PoN and P2SH.",
            w,
            style_muted(),
        ));
    } else if form.review.delegates.is_empty() {
        stack.push(modal_note("No saved local delegates.", w, style_muted()));
    } else {
        let per_node = if batch { " per node" } else { "" };
        let plural = if selected == 1 { "" } else { "s" };
        let label = format!("{selected} local key{plural} selected{per_node}");
        stack.push(modal_note(&label, w, style_text()));
        if !compact {
            let hint = if form.confirmation.is_some() {
                "Only the selected keys will have access."
            } else if replacing {
                "Uncheck all to keep existing delegates or choose Clear."
            } else {
                "Up/Down to select, Space or click to toggle."
            };
            stack.push(modal_note(hint, w, style_muted()));
        }
        for (idx, (del, &checked)) in form
            .review
            .delegates
            .iter()
            .zip(&form.selected_delegates)
            .enumerate()
        {
            let Some(rect) = stack.next_row() else { break };
            let mark = if checked { "[✓]" } else { "[ ]" };
            let key = if state.privacy_mode {
                "••••••••".to_string()
            } else {
                shorten_middle(&sanitize_terminal_text(&del.pubkey_hex), 18)
            };
            let text = format!("{mark} {} ({key})", sanitize_terminal_text(&del.name));
            let focused = form.confirmation.is_none() && idx == form.cursor;
            if form.confirmation.is_none() {
                state.hit.push(rect, FluxnodeToggleDelegate(idx));
            }
            let ink = if focused {
                field_style(true)
            } else if checked {
                style_ok()
            } else {
                style_muted()
            };
            stack.push(modal_note(&text, w, ink));
        }
    }
    stack.render(frame, style_surface());
    draw_modal_status(frame, state, status);
    let cancel = ("Esc Cancel", ModalClose, PillTone::Normal);
    if let Some(confirmation) = form.confirmation {
        // Keep Yes outside both initial action rectangles so a double click
        // on Clear or Review cannot authorize a transaction.
        let (label, tone) = match confirmation {
            Confirmation::Clear => ("Y Clear & start", PillTone::Danger),
            Confirmation::Replace => ("Y Replace & start", PillTone::Warning),
        };
        let [left, right] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(width_u16(label) + 2)])
                .areas(actions);
        draw_modal_actions(frame, state, left, &[cancel], "");
        draw_modal_actions(
            frame,
            state,
            right,
            &[(label, FluxnodeConfirmStart, tone)],
            "",
        );
        return;
    }
    let mut buttons = if replacing {
        vec![("Enter Review keys", ModalSubmit, PillTone::Warning)]
    } else {
        vec![("Enter Start", ModalSubmit, PillTone::Success)]
    };
    if form.can_clear() {
        buttons.push(("C Clear", FluxnodeRequestClear, PillTone::Danger));
    }
    buttons.push(cancel);
    let hint = if !form.selected_delegates.is_empty() {
        "↑↓ Move · Space Toggle"
    } else {
        ""
    };
    draw_modal_actions(frame, state, actions, &buttons, hint);
}
