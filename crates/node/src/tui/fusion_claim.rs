use super::*;
use crate::fusion::{display_amount, FusionPaQuote, ReviewedClaim};

#[derive(Debug)]
pub(super) struct Review {
    target: ReviewedClaim,
    reward: i64,
    fee: i64,
}

impl Review {
    fn new(quote: &FusionPaQuote, api: &str) -> Option<Self> {
        quote.is_claimable().then_some(())?;
        Some(Self {
            target: ReviewedClaim::new(&quote.address, api, Some(api)).ok()?,
            reward: quote.total_reward_zat,
            fee: quote.total_fee_zat,
        })
    }
}

pub(super) fn take_review(state: &mut TuiState, address: &str, api: &str) -> Option<ReviewedClaim> {
    let review = state.fusion_review.take()?;
    let quote = state.fusion_pa_quote.as_ref()?;
    (!state.privacy_mode
        && quote.is_claimable()
        && quote.address == address
        && review.target.address() == address
        && review.target.api() == api.trim().trim_end_matches('/')
        && review.reward == quote.total_reward_zat
        && review.fee == quote.total_fee_zat)
        .then_some(review.target)
}

fn review_rows(
    stack: &mut RowStack,
    quote: &FusionPaQuote,
    is_ssp: bool,
    api: &str,
) -> Option<Review> {
    let width = usize::from(stack.area.width);
    let custom = crate::fusion::is_custom_api(api);
    let api = api.trim().trim_end_matches('/');
    let route = if quote.via_tor_or_proxy {
        "Tor / SOCKS5"
    } else {
        "Direct"
    };
    let signer = if is_ssp {
        "SSP wallet key and FluxID"
    } else if quote.address.starts_with("t3") {
        "Local multisig key"
    } else {
        "Wallet key"
    };
    let val_width = width.saturating_sub(12).max(1);
    // Never authorize a clipped destination or an endpoint that cannot be
    // represented literally. Keep status and buttons out of the text budget.
    let needed = 7 + usize::from(custom) + api.len().div_ceil(val_width);
    if width < crate::fusion::SIGNING_NOTICE.len()
        || quote.address.len() > val_width
        || !api.is_ascii()
        || sanitize_terminal_text(api) != api
        || needed > usize::from(stack.area.height)
    {
        stack.push(modal_note(
            "Cannot show the full claim. Enlarge the terminal or use the CLI.",
            width,
            style_warn(),
        ));
        return None;
    }
    stack.push(kv_line(
        "Address",
        12,
        vec![Span::styled(quote.address.clone(), style_text())],
    ));
    push_wrapped_kv(
        stack,
        "Server",
        12,
        api,
        width,
        if custom { style_warn() } else { style_text() },
    );
    stack.push(kv_line(
        "Signs with",
        12,
        vec![Span::styled(format!("{signer} · {route}"), style_text())],
    ));
    stack.push(kv_line(
        "Gross PA",
        12,
        vec![Span::styled(
            format!("{} FLUX", display_amount(quote.total_claim_zat)),
            style_text(),
        )],
    ));
    let mut fee = format!("{} FLUX", display_amount(quote.total_fee_zat));
    let breakdown = format!(
        " (mining {}, swap {})",
        display_amount(quote.total_mining_fees_zat),
        display_amount(quote.total_swap_fees_zat)
    );
    if fee.len() + breakdown.len() <= val_width {
        fee.push_str(&breakdown);
    }
    stack.push(kv_line(
        "Fusion Fee",
        12,
        vec![Span::styled(fee, style_warn())],
    ));
    stack.push(kv_line(
        "You Receive",
        12,
        vec![Span::styled(
            format!("{} native FLUX", display_amount(quote.total_reward_zat)),
            fg_bold(th().success),
        )],
    ));
    stack.push(Line::from(Span::styled(
        "This signs a server message using the address above.",
        style_text(),
    )));
    stack.push(Line::from(Span::styled(
        crate::fusion::SIGNING_NOTICE,
        style_warn(),
    )));
    if custom {
        stack.push(Line::from(Span::styled(
            crate::fusion::CUSTOM_NOTICE,
            style_warn(),
        )));
    }
    Review::new(quote, api)
}

pub(super) fn draw(frame: Frame<'_, '_>, state: &mut TuiState) {
    let (width, height) = modal_dimensions(frame.area(), 96, 21);
    let inner = begin_modal(
        frame,
        state,
        "Claim Fusion Parallel Assets (PA -> Native FLUX)",
        th().brand,
        width,
        height,
        false,
    );
    if inner.width < 24 || inner.height < 6 {
        return;
    }
    let areas = modal_areas(inner);
    let body_w = areas.body.width as usize;
    let mut stack = RowStack::new(areas.body);
    let active = state.active_fusion_pa_address();
    state.fusion_review = None;
    if state.fusion_pa_inflight {
        stack.push(Line::from(Span::styled(
            "◐ Contacting Fusion API...",
            style_warn(),
        )));
    } else if let Some(txid) = state.fusion_last_claim_txid.as_ref() {
        stack.push(Line::from(Span::styled(
            "✓ Native FLUX Parallel Asset claim submitted!",
            style_ok(),
        )));
        let shown_txid = if state.privacy_mode {
            "•••••••••••• (hidden in Privacy Mode)".to_string()
        } else {
            shorten(txid, body_w.saturating_sub(12))
        };
        stack.push(kv_line(
            "Claim TxID",
            12,
            vec![Span::styled(shown_txid, style_accent())],
        ));
    } else if let Some(err) = state.fusion_pa_error.as_ref() {
        let message = if state.privacy_mode {
            "Fusion request failed. Details hidden.".to_string()
        } else {
            sanitize_terminal_text(err)
        };
        stack.push(modal_note(&message, body_w, style_error()));
    } else if let Some(q) = state.fusion_pa_quote.as_ref().filter(|q| {
        active
            .as_ref()
            .is_some_and(|(addr, _, _)| addr == &q.address)
    }) {
        if state.privacy_mode {
            stack.push(modal_note(
                "Leave Privacy Mode to review the address and sign.",
                body_w,
                style_warn(),
            ));
        } else {
            state.fusion_review = review_rows(
                &mut stack,
                q,
                active.is_some_and(|(_, _, ssp)| ssp),
                &crate::configured_fusion_api_url(),
            );
        }
    } else {
        stack.push(modal_note(
            "Press r to refresh rewards before claiming.",
            body_w,
            style_muted(),
        ));
    }
    stack.render(frame, style_surface());
    draw_modal_status(frame, state, areas.status);
    draw_modal_actions(
        frame,
        state,
        areas.actions,
        &[
            (
                "Sign and claim (Enter)",
                UiButtonAction::FluxnodeSubmitFusionClaim,
                if state.fusion_review.is_some() {
                    PillTone::Success
                } else {
                    PillTone::Normal
                },
            ),
            (
                "Refresh (r)",
                UiButtonAction::FluxnodeCheckPa,
                PillTone::Normal,
            ),
            ("Close (Esc)", UiButtonAction::ModalClose, PillTone::Normal),
        ],
        "N choose address",
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_server_must_fit_with_its_warning_and_small_amounts_remain_visible() {
        let q = FusionPaQuote {
            address: "t3Example".into(),
            total_claim_flux: 1e-8,
            total_mining_fees_flux: 0.0,
            total_swap_fees_flux: 0.0,
            total_fee_flux: 0.0,
            total_reward_flux: 1e-8,
            total_claim_zat: 1,
            total_mining_fees_zat: 0,
            total_swap_fees_zat: 0,
            total_fee_zat: 0,
            total_reward_zat: 1,
            via_tor_or_proxy: true,
        };
        let api = "https://custom.example/claims";
        let mut stack = RowStack::new(Rect::new(0, 0, 70, 9));
        assert!(review_rows(&mut stack, &q, true, api).is_some());
        let text = stack
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        for field in [
            api,
            crate::fusion::CUSTOM_NOTICE,
            "0.00000001 native FLUX",
            "SSP wallet key",
        ] {
            assert!(text.contains(field), "{text}");
        }
        let mut short = RowStack::new(Rect::new(0, 0, 70, 8));
        assert!(review_rows(&mut short, &q, true, api).is_none());
        let mut longer = RowStack::new(Rect::new(0, 0, 70, 9));
        assert!(review_rows(&mut longer, &q, true, &format!("{api}/{}", "x".repeat(60))).is_none());
    }
}
