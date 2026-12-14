//! Hardware Variable Rate Shading (`LARP_VRS=off|1x2|2x1|2x2|2x4|4x2|4x4`).
//! Default is `off` (full 1x1 shading rate, lossless). When enabled on a Tier 1+
//! device (such as AMD RDNA 2), `LARP_VRS_SCOPE=world` (default) applies coarse
//! shading only to draws with a bound depth-stencil target (3D world passes) and
//! resets `1x1` for depth-less 2D HUD/UI/overlay draws. `LARP_VRS_SCOPE=all`
//! applies coarse shading to all graphics draws.

use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::*;

static ACTIVE_RATE: OnceLock<Option<D3D12_SHADING_RATE>> = OnceLock::new();
static SCOPE_ALL: OnceLock<bool> = OnceLock::new();

fn scope_all() -> bool {
    *SCOPE_ALL.get_or_init(|| {
        std::env::var("LARP_VRS_SCOPE")
            .ok()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("all"))
    })
}

/// Parses `LARP_VRS` into a `D3D12_SHADING_RATE` (`None` when `off`/`1x1`/unset).
pub(crate) fn parse_rate(value: Option<&str>) -> Option<D3D12_SHADING_RATE> {
    let raw = value?.trim().to_ascii_lowercase();
    match raw.as_str() {
        "" | "0" | "off" | "false" | "no" | "1x1" => None,
        "1x2" => Some(D3D12_SHADING_RATE_1X2),
        "2x1" => Some(D3D12_SHADING_RATE_2X1),
        "2x2" => Some(D3D12_SHADING_RATE_2X2),
        "2x4" => Some(D3D12_SHADING_RATE_2X4),
        "4x2" => Some(D3D12_SHADING_RATE_4X2),
        "4x4" => Some(D3D12_SHADING_RATE_4X4),
        other => {
            tracing::warn!(value = other, "vrs: unrecognized LARP_VRS value, leaving off");
            None
        }
    }
}

/// Resolves the effective shading rate given hardware VRS tier and
/// `AdditionalShadingRatesSupported` capability.
pub(crate) fn resolve_rate(
    requested: Option<D3D12_SHADING_RATE>,
    tier: D3D12_VARIABLE_SHADING_RATE_TIER,
    additional_rates: bool,
) -> Option<D3D12_SHADING_RATE> {
    let rate = requested?;
    if tier == D3D12_VARIABLE_SHADING_RATE_TIER_NOT_SUPPORTED {
        return None;
    }
    let is_additional = matches!(
        rate,
        D3D12_SHADING_RATE_2X4 | D3D12_SHADING_RATE_4X2 | D3D12_SHADING_RATE_4X4
    );
    if is_additional && !additional_rates {
        Some(D3D12_SHADING_RATE_2X2)
    } else {
        Some(rate)
    }
}

/// Queries `D3D12_FEATURE_DATA_D3D12_OPTIONS6` and initializes the active VRS mode.
pub(crate) fn init(device: &ID3D12Device) {
    let requested = parse_rate(std::env::var("LARP_VRS").ok().as_deref());
    let mut opts = D3D12_FEATURE_DATA_D3D12_OPTIONS6::default();
    // SAFETY: `opts` is a valid out-parameter of size `size_of_val(&opts)` for `OPTIONS6`.
    let ok = unsafe {
        device
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS6,
                (&raw mut opts).cast(),
                size_of_val(&opts) as u32,
            )
            .is_ok()
    };
    let effective = if ok {
        resolve_rate(
            requested,
            opts.VariableShadingRateTier,
            opts.AdditionalShadingRatesSupported.as_bool(),
        )
    } else {
        None
    };
    let _ = ACTIVE_RATE.set(effective);
    if let Some(rate) = effective {
        let scope = if scope_all() { "all" } else { "world" };
        tracing::info!(
            rate = rate.0,
            scope,
            tier = opts.VariableShadingRateTier.0,
            additional = opts.AdditionalShadingRatesSupported.as_bool(),
            "vrs: hardware variable rate shading enabled (LARP_VRS)"
        );
    } else if requested.is_some() {
        tracing::warn!(
            tier = opts.VariableShadingRateTier.0,
            "vrs: LARP_VRS requested but adapter does not support VRS"
        );
    }
}

/// Computes the shading rate for a draw target (`has_depth` = DSV bound).
#[inline]
pub(crate) fn effective_draw_rate(
    configured: Option<D3D12_SHADING_RATE>,
    all_scope: bool,
    has_depth: bool,
) -> Option<D3D12_SHADING_RATE> {
    let rate = configured?;
    if all_scope || has_depth {
        Some(rate)
    } else {
        Some(D3D12_SHADING_RATE_1X1)
    }
}

/// Applies the configured VRS rate on a freshly opened/reset direct graphics list
/// when `LARP_VRS_SCOPE=all`. In default `world` scope, lists start at `1x1` and
/// [`apply_for_target`] switches rate per `OMSetRenderTargets`.
#[inline]
pub(crate) fn apply(list7: &ID3D12GraphicsCommandList7, compute: bool) {
    if compute || !scope_all() {
        return;
    }
    if let Some(rate) = ACTIVE_RATE.get().copied().flatten() {
        // SAFETY: `list7` is an open direct graphics command list (`ID3D12GraphicsCommandList7`
        // inherits `ID3D12GraphicsCommandList5::RSSetShadingRate`), and `None` combiners
        // selects `[PASSTHROUGH, PASSTHROUGH]`.
        unsafe { list7.RSSetShadingRate(rate, None) };
    }
}

/// Applies world-only (depth-bound) or 1x1 (HUD/UI) VRS rate when render targets change.
#[inline]
pub(crate) fn apply_for_target(list7: &ID3D12GraphicsCommandList7, compute: bool, has_depth: bool) {
    if compute {
        return;
    }
    if let Some(rate) = effective_draw_rate(ACTIVE_RATE.get().copied().flatten(), scope_all(), has_depth) {
        // SAFETY: `list7` is an open direct graphics command list.
        unsafe { list7.RSSetShadingRate(rate, None) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rate_handles_valid_and_off_values() {
        assert_eq!(parse_rate(None), None);
        assert_eq!(parse_rate(Some("off")), None);
        assert_eq!(parse_rate(Some("1x1")), None);
        assert_eq!(parse_rate(Some("invalid")), None);
        assert_eq!(parse_rate(Some(" 1x2 ")), Some(D3D12_SHADING_RATE_1X2));
        assert_eq!(parse_rate(Some("2X1")), Some(D3D12_SHADING_RATE_2X1));
        assert_eq!(parse_rate(Some("2x2")), Some(D3D12_SHADING_RATE_2X2));
        assert_eq!(parse_rate(Some("4x4")), Some(D3D12_SHADING_RATE_4X4));
    }

    #[test]
    fn resolve_rate_respects_tier_and_additional_rates() {
        assert_eq!(
            resolve_rate(
                Some(D3D12_SHADING_RATE_2X2),
                D3D12_VARIABLE_SHADING_RATE_TIER_NOT_SUPPORTED,
                false
            ),
            None
        );
        assert_eq!(
            resolve_rate(
                Some(D3D12_SHADING_RATE_4X4),
                D3D12_VARIABLE_SHADING_RATE_TIER_1,
                false
            ),
            Some(D3D12_SHADING_RATE_2X2)
        );
        assert_eq!(
            resolve_rate(
                Some(D3D12_SHADING_RATE_4X4),
                D3D12_VARIABLE_SHADING_RATE_TIER_2,
                true
            ),
            Some(D3D12_SHADING_RATE_4X4)
        );
    }

    #[test]
    fn world_scope_keeps_hud_without_depth_at_1x1() {
        assert_eq!(effective_draw_rate(None, false, true), None);
        assert_eq!(effective_draw_rate(None, false, false), None);
        assert_eq!(
            effective_draw_rate(Some(D3D12_SHADING_RATE_2X2), false, true),
            Some(D3D12_SHADING_RATE_2X2)
        );
        assert_eq!(
            effective_draw_rate(Some(D3D12_SHADING_RATE_2X2), false, false),
            Some(D3D12_SHADING_RATE_1X1)
        );
        assert_eq!(
            effective_draw_rate(Some(D3D12_SHADING_RATE_2X2), true, false),
            Some(D3D12_SHADING_RATE_2X2)
        );
    }
}
