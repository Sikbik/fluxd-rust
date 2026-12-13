use super::*;

fn edit(frame: Frame<'_, '_>, state: &mut TuiState, form: &Form, areas: ModalAreas) {
    let mut stack = RowStack::new(areas.body);
    let width = usize::from(areas.body.width);
    if let Some(target) = &form.target {
        if areas.body.height >= 7 {
            stack.push(Line::from(Span::styled(
                shorten(&target.address, width),
                style_key(),
            )));
        }
        if let Some(rect) = stack.next_row() {
            let mut branch = PillRow::new(rect);
            branch.text(
                format!("Branch  {}   ", target.branch.as_str()),
                style_value(),
            );
            branch.pill(
                state,
                &format!("Ctrl+F Use {}", target.alternate().as_str()),
                UiButtonAction::ModalToggleOption,
                PillTone::Normal,
            );
            stack.push(branch.line());
        }
    }
    let slots = usize::from(areas.body.height).saturating_sub(stack.lines.len());
    let first = (form.focus + 1).saturating_sub(slots);
    for (index, field) in form.fields.iter().enumerate().skip(first) {
        push_form_field(
            &mut stack,
            state,
            field.label,
            &sanitize_terminal_text(&field.value),
            index == form.focus,
            index as u8,
            "",
        );
    }
    stack.blank();
    let hint = form.fields[form.focus].hint;
    for (a, b) in wrap_ranges(hint, width, width) {
        stack.push(Line::from(Span::styled(hint[a..b].to_owned(), style_key())));
    }
    stack.blank();
    let desc = match form.action {
        Action::Inheritance => "Owner can spend now. Heir must wait until the lock expires.",
        Action::Clawback => "Emergency key can spend now. Hot key must wait for the unlock height.",
        Action::Import => "Watch only. Keys and preimages stay in the recovery kit.",
        Action::Spend
            if form
                .target
                .as_ref()
                .is_some_and(|t| t.branch == Branch::Emergency) =>
        {
            "Use the emergency key only on a trusted recovery machine."
        }
        Action::Spend => "A sweep sends the confirmed spendable balance minus the fee.",
    };
    for (a, b) in wrap_ranges(desc, width, width) {
        stack.push(muted_line(desc[a..b].to_owned()));
    }
    if matches!(form.action, Action::Inheritance | Action::Clawback) {
        stack.push(modal_note(
            "Save both private JSON kits on encrypted offline storage.",
            width,
            style_warn(),
        ));
    }
    stack.render(frame, style_surface());
    draw_modal_actions(
        frame,
        state,
        areas.actions,
        &[
            (
                "Enter Review",
                UiButtonAction::ModalSubmit,
                PillTone::Primary,
            ),
            ("Esc Cancel", UiButtonAction::ModalClose, PillTone::Normal),
        ],
        "Tab Next field",
    );
}

fn review_rows(form: &Form, review: &Review) -> Vec<(String, Style)> {
    let mut rows = Vec::new();
    match review {
        Review::Queued(..) | Review::Scanning => {
            rows.push(("Checking confirmed inputs and fees...".into(), style_key()));
            rows.push((
                "The first check can take longer without an address index.".into(),
                style_muted(),
            ));
        }
        Review::Spend(plan) => {
            let request = &plan.request;
            rows.push((format!("From   {}", request.vault_addr), style_text()));
            rows.push((format!("To     {}", request.destination), style_value()));
            rows.push((
                format!(
                    "Branch {} · {} confirmed input(s)",
                    request.branch.as_str(),
                    plan.inputs()
                ),
                style_muted(),
            ));
            rows.push((
                format!(
                    "Send   {} FLUX",
                    crate::format_amount(plan.sent_zat() as i128)
                ),
                style_key(),
            ));
            rows.push((
                format!(
                    "Fee    {} FLUX ({} zat)",
                    crate::format_amount(plan.effective_fee as i128),
                    plan.effective_fee
                ),
                style_text(),
            ));
            for field in &form.fields[2..] {
                if !field.value.is_empty() {
                    rows.push((
                        format!("{}  {}", field.label, field.value.trim()),
                        style_muted(),
                    ));
                }
            }
            if !plan.swept_all_confirmed {
                rows.push((
                    "Partial sweep. Additional confirmed outputs will remain.".into(),
                    style_warn(),
                ));
            }
            rows.push((
                "Broadcast reveals the branch preimage. Never reuse this address.".into(),
                style_warn(),
            ));
        }
        Review::Import(kit) => {
            let (address, kind, locktime) = kit.details();
            rows.push((
                format!("Watch only · {} vault", kind.as_str()),
                style_value(),
            ));
            rows.push((address.to_string(), style_key()));
            let unit = if locktime < crate::pq_timelock::LOCKTIME_THRESHOLD {
                "Block height"
            } else {
                "Unix time"
            };
            rows.push((format!("{unit}  {locktime}"), style_text()));
            if !form.value(1).is_empty() {
                rows.push((format!("Label  {}", form.value(1)), style_text()));
            }
            rows.push((
                "Check this address against your backup.".into(),
                style_warn(),
            ));
            rows.push((
                "Only public details are imported. Keep the kit to spend later.".into(),
                style_muted(),
            ));
        }
        Review::Create { folder, locktime } => {
            let heir = form.action == Action::Inheritance;
            let time = if *locktime < crate::pq_timelock::LOCKTIME_THRESHOLD {
                format!("block {locktime}")
            } else {
                format!("Unix time {locktime}")
            };
            let (rule, names) = if heir {
                (
                    format!("Owner can spend now. Heir unlocks at {time}."),
                    "owner.json and heir.json",
                )
            } else {
                (
                    format!(
                        "Emergency access now. Hot key unlocks at {time} ({} blocks).",
                        form.value(0)
                    ),
                    "hot.json and emergency.json",
                )
            };
            rows.push((rule, style_value()));
            if !form.value(4).is_empty() {
                rows.push((format!("Label  {}", form.value(4)), style_text()));
            }
            if form.value(2).is_empty() {
                rows.push((
                    "This wallet will also generate and hold the heir key.".into(),
                    style_warn(),
                ));
            } else {
                rows.push((
                    format!("{} public key", if heir { "Heir" } else { "Emergency" }),
                    style_muted(),
                ));
                rows.push((form.value(2).to_owned(), style_text()));
                if !form.value(3).is_empty() {
                    rows.push(("External SHA-256 commitment".into(), style_muted()));
                    rows.push((form.value(3).to_owned(), style_text()));
                }
            }
            rows.push((
                format!("Write {names} in a new vault address folder under"),
                style_muted(),
            ));
            rows.push((folder.path.display().to_string(), style_value()));
            rows.push((
                "Both files are plaintext. Keep them separate and offline.".into(),
                style_warn(),
            ));
            if !form.value(2).is_empty() {
                rows.push((
                    "Keep the external private key and any external preimage.".into(),
                    style_warn(),
                ));
            }
        }
    }
    rows
}

pub(in crate::tui) fn draw(frame: Frame<'_, '_>, state: &mut TuiState) {
    let Some(mut form) = state.timelock_form.take() else {
        return;
    };
    form.displayed = false;
    let title = match form.action {
        Action::Inheritance => "New inheritance vault",
        Action::Clawback => "New clawback vault",
        Action::Import => "Import recovery kit",
        Action::Spend => "Spend timelocked vault",
    };
    let height = match (form.review.is_some(), form.action) {
        (true, _) => frame.area().height,
        (false, Action::Import) => 14,
        (false, _) => 20,
    };
    let (width, height) = modal_dimensions(frame.area(), 96, height);
    // Let a long path use the available screen, while keeping short reviews compact.
    let mut lines = Vec::new();
    let width_limit = usize::from(width.saturating_sub(4));
    if let Some(review) = &form.review {
        for (text, style) in review_rows(&form, review) {
            for (a, b) in wrap_ranges(&text, width_limit, width_limit) {
                lines.push(Line::from(Span::styled(
                    sanitize_terminal_text(&text[a..b]),
                    style,
                )));
            }
        }
    }
    let height = if form.review.is_some() {
        height.min((lines.len() + 6).clamp(12, u16::MAX as usize) as u16)
    } else {
        height
    };
    let inner = begin_modal(frame, state, title, th().violet, width, height, false);
    let areas = modal_areas(inner);
    let width = usize::from(areas.body.width);
    draw_modal_status(frame, state, areas.status);
    if state.privacy_mode || state.is_remote {
        state.wallet_modal = None;
        return;
    }
    if let Some(review) = &form.review {
        let mut actions = PillRow::new(areas.actions);
        actions.pill(
            state,
            "Esc Back",
            UiButtonAction::TimelockBack,
            PillTone::Normal,
        );
        if matches!(review, Review::Queued(..) | Review::Scanning) {
            render_lines(frame, areas.body, lines, style_surface());
        } else if width >= 30 && lines.len() <= usize::from(areas.body.height) {
            render_lines(frame, areas.body, lines, style_surface());
            // A second click on Review must never land on Confirm.
            let label = if form.action == Action::Spend {
                "Y Broadcast"
            } else {
                "Y Confirm"
            };
            actions.pad_to(areas.actions.right().saturating_sub(width_u16(label) + 2));
            form.displayed = actions.pill(
                state,
                label,
                UiButtonAction::TimelockConfirm,
                PillTone::Warning,
            );
        } else {
            render_wrapped(
                frame,
                areas.body,
                vec![Line::from(Span::styled(
                    "Enlarge the terminal to review all details.",
                    style_warn(),
                ))],
                style_surface(),
            );
        }
        frame.render_widget(
            Paragraph::new(actions.line()).style(style_surface()),
            areas.actions,
        );
    } else {
        edit(frame, state, &form, areas);
    }
    state.timelock_form = Some(form);
}
