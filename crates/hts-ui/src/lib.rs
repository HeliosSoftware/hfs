//! Server-rendered, HTMX-first administrative UI for the Helios Terminology
//! Server (HTS).
//!
//! This crate follows the same rules of the road as [`helios_ui`]: handlers
//! parse the request, gather data over the HTS HTTP surface, and render an
//! [`askama`] template. All markup lives in `templates/`; static assets
//! (htmx, CSS, JS) are embedded at compile time via [`rust_embed`] and served
//! by [`axum_embed`], so there is no runtime CDN dependency (#551 D6).
//!
//! Handlers branch on the `HX-Request` header — read through the infallible
//! [`axum_htmx::HxRequest`] extractor — to return an HTML *fragment* for
//! htmx-driven swaps and a *full page* for hard navigations, so the UI
//! degrades to working full-page loads without JavaScript.
//!
//! # Mounting
//!
//! [`router`] returns an [`axum::Router`] meant to be mounted at `/ui` in the
//! HTS binary. The router uses the `/hts` prefix internally, so the resulting
//! URL space is `/ui/hts`, `/ui/hts/code-systems`,
//! `/ui/hts/code-systems/{id}`, `/ui/hts/value-sets`, `/ui/hts/concept-maps`,
//! `/ui/hts/import` and `/ui/hts/capability-statement` — one page tree under
//! the same `/ui` mount point HFS uses.
//!
//! # Upstream contract
//!
//! HTS-UI ships inside the `hts` binary but the handlers still speak HTTP to
//! the HTS REST surface. That keeps the UI honest (every card and cell is
//! what a browser sees), and makes the `HTS_UI_UPSTREAM_URL` override — the
//! canonical degraded-state trigger per design doc §7 — useful without a
//! rebuild. When neither is set the mount site derives a loopback URL from
//! the binary's own host:port. `HFS_TERMINOLOGY_SERVER` is HFS-side and has
//! no meaning here.
//!
//! # Shared chrome and assets
//!
//! The `Assets` embed points at `../ui/assets`: HTS-UI and HFS-UI share CSS
//! and vendored htmx from one place (see design doc §9.2). Extracting those
//! bytes behind a crate boundary is gated on #543.
//!
//! Shared *markup* already lives in [`helios_ui_chrome`], which #799
//! introduced for the topbar account menu — see [`Chrome::user_menu`]. The
//! crate owns templates only, not assets, so the two concerns move on their
//! own schedules.

// Not referenced yet, but linked on purpose: the crate's `R4`/`R4B`/`R5`/`R6`
// features select the FHIR version through `helios-fhir` so it matches the
// hts binary (see Cargo.toml).
use helios_fhir as _;

mod capability;
mod chart;
mod code_systems;
mod concept_maps;
mod concepts;
mod framing;
mod home;
mod i18n;
mod import;
mod metrics_parse;
mod metrics_ring;
mod raw_fold;
mod raw_json_fragment;
mod upstream;
mod value_sets;

use axum::{
    Router,
    response::{Html, IntoResponse, Response},
};
use axum_embed::ServeEmbed;
use axum_htmx::AutoVaryLayer;
use rust_embed::RustEmbed;
use std::sync::Arc;

pub use helios_ui_chrome::framing::{FrameAncestors, InvalidFrameAncestor};
// `I18n` is re-exported for `tests/chrome_parity.rs`, which rebuilds the shared
// account menu from the real Fluent catalogs and asserts the page contains it
// (#799). `crates/ui` exports it for the same reason.
pub use i18n::{I18n, RequestLocale, negotiate_locale};
// Home request-rate chart (§7.1): the sample ring lives on `HtsUiState`, so
// its type must be nameable by the `hts` binary and by the test rings.
// `MetricsSample`/`StatusCounts` come with it — `MetricsRing::push` takes a
// sample, so without them the public ring would have no callable surface.
pub use metrics_parse::StatusCounts;
pub use metrics_ring::{MetricsRing, MetricsSample};
pub use upstream::{
    ClosureConcept, ClosureEdge, ClosureParams, ClosureResult, CmBrowserFilters, CmBrowserPage,
    CmBrowserRow, CodeSystemSummary, ConceptMapSummary, CsBrowserFilters, CsBrowserPage,
    CsBrowserRow, ExpandParams, ExpansionConcept, ExpansionDesignation, ExpansionResult,
    HTS_UI_BATCH_FANOUT_CONCURRENCY, HTS_UI_MAX_EXPANSION_SIZE_HINT, ImportCounts, ImportResult,
    ImportStatus, LookupDesignation, LookupParams, LookupProperty, LookupResult, MappingKind,
    OutcomeView, SubsumesParams, SubsumesResult, TranslateDirection, TranslateMatch,
    TranslateParams, TranslateResult, UpstreamCapabilitiesCodeSystem, UpstreamClient,
    UpstreamError, UpstreamHealth, UpstreamTerminologyCapabilities, ValidateCodeParams,
    ValidateCodeResult, ValidateInputMode, ValueSetSummary, VsBrowserFilters, VsBrowserPage,
    VsBrowserRow, VsValidateMode, VsValidateParams, VsValidateResult, VsValidateSource,
};
// Capability & Conformance page projections. Appended below Slice F's
// block to avoid touching the alphabetized list.
pub use upstream::{CapabilityView, TerminologyCapabilitiesView};
// Slice H additions (the concept information plane, Direction B). Appended
// below rather than folded into the alphabetized list above so the two
// concurrent slices do not collide on the same lines.
pub use upstream::{
    ComparatorKind, ConceptIdentity, ConceptMappingGroup, ConceptMappingRow, ConceptMappings,
    ConceptRef, ConceptRelative, MappingDirection, SubsumptionReport, SubsumptionRow,
};

/// Static UI assets (htmx, CSS, JS) embedded into the binary at compile time.
///
/// Points at the sibling `crates/ui/assets` directory: the two products share
/// bytes rather than duplicating them (see design doc §9.2), and the topbar
/// markup that consumes those bytes is now itself shared — see
/// [`Chrome::user_menu`].
///
/// The `helios-ui-chrome` crate that #799 introduced owns **markup only**. The
/// reach across into `../ui/assets` (via the `ui-assets` symlink, so the
/// published tarball carries the bytes) therefore stays exactly as it is: moving
/// the CSS, the vendored htmx and the JS behind a crate boundary is gated on
/// #543, which has to settle asset *ownership* first. Until then this embed is
/// the single source of those bytes for both binaries, and nothing here is
/// waiting on a later phase.
#[derive(Clone, RustEmbed)]
// `build.rs` sets the cfg when the `ui-assets` symlink did not materialize as
// a directory (Windows checkout without `core.symlinks`, #1257).
#[cfg_attr(not(helios_workspace_ui_assets), folder = "ui-assets")]
#[cfg_attr(helios_workspace_ui_assets, folder = "../ui/assets")]
struct Assets;

/// Shared router state: values that are constant for the process lifetime.
///
/// Cheap to `Arc<HtsUiState>::clone`.
#[derive(Clone)]
pub struct HtsUiState {
    /// The FHIR version the `hts` binary was built for (`R4`, `R4B`, `R5`,
    /// or `R6`). Rendered in the sidebar as a metadata chip — compile-time
    /// constant, not an interactive selector (design doc §7.1 HTS binary
    /// chrome contract).
    pub fhir_version: &'static str,

    /// The `hts` binary version string, wired to `env!("CARGO_PKG_VERSION")`
    /// at the mount site and shown next to the product name.
    pub version: &'static str,

    /// Upstream HTS HTTP client. Base URL comes from `HTS_UI_UPSTREAM_URL`
    /// when set, otherwise loopback to the same binary (design doc §7
    /// degraded state contract).
    pub upstream: UpstreamClient,

    /// Total on-disk size of the configured `HTS_BOOTSTRAP_DIR` in bytes.
    /// `None` when no bootstrap directory was set — the dashboard tile then
    /// renders an em-dash rather than a misleading zero.
    pub bundled_data_bytes: Option<u64>,

    /// Rolling `/metrics` samples backing the Home request-rate chart
    /// (§7.1). Fed from the `/metrics` leg the Home cards fetch already
    /// performs, so the chart adds no upstream traffic of its own.
    ///
    /// Deliberately a *state field* rather than a module-level `static`: a
    /// process-global would be shared by every `#[tokio::test]` in this
    /// crate, so one test's samples would leak into another's assertions.
    /// `Arc` because `HtsUiState` is `Clone` and the ring must not be.
    ///
    /// Use [`Default::default()`] at construction sites that do not care
    /// about the chart.
    pub metrics_ring: Arc<metrics_ring::MetricsRing>,
}

/// Build the HTS UI router.
///
/// Mount this at `/ui` in the HTS binary so the routes below become
/// `/ui/hts`, `/ui/hts/assets/*`, etc.
///
/// No page may frame the UI: every response carries
/// `Content-Security-Policy: frame-ancestors 'none'` and
/// `X-Frame-Options: DENY`. Use [`router_with_frame_ancestors`] to let
/// listed origins embed it.
pub fn router(state: Arc<HtsUiState>) -> Router {
    router_with_frame_ancestors(state, &FrameAncestors::none())
}

/// Build the HTS UI router, letting the pages `frame_ancestors` names show
/// it inside a frame. Every response, htmx fragments and assets included,
/// carries the matching `Content-Security-Policy: frame-ancestors …` and,
/// where the policy has an equivalent, `X-Frame-Options`.
pub fn router_with_frame_ancestors(
    state: Arc<HtsUiState>,
    frame_ancestors: &FrameAncestors,
) -> Router {
    let framing_headers = framing::FramingHeaders::new(frame_ancestors);
    Router::new()
        .merge(home::routes())
        .merge(code_systems::routes())
        .merge(value_sets::routes())
        .merge(concept_maps::routes())
        .merge(concepts::routes())
        .merge(import::routes())
        .merge(capability::routes())
        .merge(raw_json_fragment::concept_fragment_routes())
        .merge(raw_json_fragment::workbench_fragment_routes())
        // Applied before the assets are nested, so it covers the pages and
        // fragments and leaves the embedded assets cacheable.
        .layer(axum::middleware::from_fn(no_store_pages))
        .nest_service("/hts/assets", ServeEmbed::<Assets>::new())
        .with_state(state)
        .layer(axum::middleware::from_fn(i18n::negotiate_locale))
        .layer(AutoVaryLayer)
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                framing::restrict_framing(framing_headers.clone(), request, next)
            },
        ))
}

/// Adds `Cache-Control: no-store` to every page and htmx fragment response
/// that does not set its own, so the browser neither writes it to its HTTP
/// cache nor keeps it in its back/forward cache: a Back navigation asks the
/// server again.
async fn no_store_pages(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut response = next.run(request).await;
    if !response
        .headers()
        .contains_key(axum::http::header::CACHE_CONTROL)
    {
        response.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
    }
    response
}

// ── Page context ────────────────────────────────────────────────────────────

/// Values every HTS-UI page needs for the sidebar/topbar chrome.
///
/// Kept as a plain struct (not a template macro) so each page template can
/// embed it via `{% include %}` or destructure fields, and so tests can
/// build one without going through a full request.
#[derive(Clone, Copy)]
pub(crate) struct Chrome<'a> {
    pub i18n: I18n,
    pub active_page: &'a str,
    pub fhir_version: &'a str,
    pub version: &'a str,
}

impl Chrome<'_> {
    /// Render the topbar account menu from the shared chrome (#799).
    ///
    /// Deliberately a method rather than a `Chrome` field: HTS has no
    /// authenticated principal to put in one. `/ui/hts` sits outside any auth
    /// layer (cf. #320), so no request carries a signed-in user, and
    /// [`helios_ui_chrome::UserIdentity::default`] — every field `None`,
    /// `can_logout: false` — *is* the signed-out shape. That is byte-identical
    /// to what HFS renders today, because `crates/ui/src/lib.rs:400-420`
    /// hard-codes the very same values behind its `user_*` accessors.
    ///
    /// Keeping it a method also leaves all ten HTS page structs untouched: the
    /// menu costs the pages nothing until there is something to show. When the
    /// browser login flow and the claim inventory (#724) land, the default here
    /// gives way to real claims and both products light up from one change,
    /// because the markup is shared rather than copied.
    pub(crate) fn user_menu(&self) -> Result<String, askama::Error> {
        helios_ui_chrome::user_menu(&self.i18n, helios_ui_chrome::UserIdentity::default())
    }
}

/// Askama render helper for full-page and fragment responses that already
/// carry the entire body content. Wraps the result in [`axum::response::Html`]
/// with a diagnostic 500 fallback so template failures fail loudly instead of
/// serving blank pages.
pub(crate) fn render_page(rendered: Result<String, askama::Error>) -> Response {
    match rendered {
        Ok(html) => Html(html).into_response(),
        Err(err) => {
            tracing::error!(?err, "hts-ui template render failed");
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Html(String::from("<pre>hts-ui: template render error</pre>")),
            )
                .into_response()
        }
    }
}

/// Cheap constructor for local mount tests: an [`HtsUiState`] pointed at a
/// closed loopback port so upstream calls fail deterministically.
#[cfg(test)]
#[allow(dead_code)]
fn test_state() -> Arc<HtsUiState> {
    Arc::new(HtsUiState {
        fhir_version: "R4",
        version: "0.0.0-test",
        upstream: UpstreamClient::new("http://127.0.0.1:1").expect("test client"),
        bundled_data_bytes: None,
        metrics_ring: Default::default(),
    })
}
