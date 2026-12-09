//! Tenant figures in the bearer-only posture (issue #2935): with
//! authentication enabled and no interactive login installed, an anonymous
//! browser is shown none of the default tenant's figures. Home renders
//! without totals, picker counts or a chart, and the type rails render
//! without counts. The posture flag and the dashboard provider are both
//! process-wide, so this binary owns them and every phase runs in one test.

use axum::{Router, body::Body, http::Request, http::StatusCode};
use http_body_util::BodyExt;
use std::sync::Arc;
use tower::ServiceExt;

use helios_observability::dashboard::{
    DashboardProvider, DashboardSnapshot, DashboardWindow, ExportJobCounts, Figures, TypeCount,
    set_provider,
};

#[path = "support/html.rs"]
mod html;
use html::Dom;

/// Figures chosen so that none of their renderings can appear on a page by
/// accident: `7,131` in the picker and the rails, `61.4k` stored resources,
/// `17` types in use, `23` running exports and `29` active imports.
const ORGANIZATIONS: u64 = 7_131;
const STORED: u64 = 61_400;
const TYPES_IN_USE: usize = 17;
const EXPORTS_RUNNING: u64 = 23;
const IMPORTS_ACTIVE: u64 = 29;

struct Fixed;

#[async_trait::async_trait]
impl DashboardProvider for Fixed {
    async fn snapshot(
        &self,
        window: DashboardWindow,
        _tenant: &str,
        _types: &[String],
        _include_empty: bool,
    ) -> DashboardSnapshot {
        DashboardSnapshot {
            window,
            total_resources: STORED,
            distinct_types: TYPES_IN_USE,
            available: vec![TypeCount {
                resource_type: "Organization".into(),
                total: ORGANIZATIONS,
            }],
            export_jobs: Some(ExportJobCounts {
                running: EXPORTS_RUNNING,
                queued: 0,
            }),
            import_jobs_active: Some(IMPORTS_ACTIVE),
            figures: Figures::Exact {
                read_at: chrono::Utc::now(),
            },
            ..Default::default()
        }
    }
}

fn app() -> Router {
    helios_ui::mount_with_conformance_source(
        Router::new(),
        "9.9.9",
        Some(std::path::PathBuf::from("../../data")),
        helios_ui::NlSearch {
            enabled: true,
            configured: true,
            model: "test-model".to_string(),
        },
        None,
        None,
        "default".to_string(),
        Arc::new(helios_ui::StaticConformanceSource::from_data_dir(
            std::path::Path::new("../../data"),
        )),
        helios_fhir::FhirVersion::R4,
        None,
        "http://localhost:8080".to_string(),
        None,
    )
}

async fn get(path: &str) -> Dom {
    let response = app()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Dom::page(std::str::from_utf8(&bytes).unwrap())
}

/// The visible figures of the stat cards, in card order, unavailable ones
/// left out.
fn stat_values(dom: &Dom) -> Vec<String> {
    dom.all(".stat-grid .stat__value:not(.stat__value--unavailable)")
        .iter()
        .map(|value| value.text())
        .collect()
}

const HOME_ROUTES: &[&str] = &[
    "/ui",
    "/ui?types=Organization&window=7d",
    "/ui?all=1",
    "/ui/status",
];

const RAIL_ROUTES: &[&str] = &["/ui/resources", "/ui/search"];

#[tokio::test]
async fn an_anonymous_bearer_only_browser_is_shown_no_tenant_figures() {
    set_provider(Arc::new(Fixed));

    // Authentication off: the figures render, so the assertions below are
    // about the posture and not about a provider that gave nothing.
    helios_ui::set_bearer_only_auth(false);
    let home = get("/ui").await;
    home.one(r#"p[data-dash-notice="live"]"#);
    assert_eq!(
        home.one(r#"#chart-pick [data-pick-name="Organization"] .chart-pick__count"#)
            .text(),
        "7,131"
    );
    let shown = stat_values(&home);
    for figure in ["17", "61.4k", "23", "29"] {
        assert!(
            shown.iter().any(|value| value == figure),
            "auth off: {figure} is on a card: {shown:?}"
        );
    }
    assert!(
        home.one("#dash-live").has_attr("hx-get"),
        "auth off: the live region follows its figures"
    );
    for path in RAIL_ROUTES {
        let dom = get(path).await;
        assert_eq!(
            dom.one(r##"#type-rail-list a.filter-rail__item[data-type="Organization"] .count"##)
                .text(),
            "7,131",
            "auth off: {path} shows the rail count"
        );
    }

    helios_ui::set_bearer_only_auth(true);
    for path in HOME_ROUTES {
        let dom = get(path).await;
        let text = dom.text();
        dom.one(r#"p[data-dash-notice="withheld"]"#);
        assert_eq!(
            dom.count("[data-dash-notice]"),
            1,
            "{path}: one notice line, the withheld one"
        );
        assert!(
            text.contains("this request carries no verified sign-in"),
            "{path}: the line says why: {text}"
        );
        for figure in ["7,131", "7131", "61.4k"] {
            assert!(!text.contains(figure), "{path}: {figure} is on the page");
        }
        let shown = stat_values(&dom);
        for figure in ["17", "23", "29"] {
            assert!(
                !shown.iter().any(|value| value == figure),
                "{path}: {figure} is on a card: {shown:?}"
            );
        }
        assert_eq!(
            dom.count("#dash-chart .stat__value:not(.stat__value--unavailable)"),
            0,
            "{path}: no chart total"
        );
        assert_eq!(
            dom.count("#chart-pick [data-pick-name]"),
            0,
            "{path}: the picker offers no type"
        );
        assert_eq!(
            dom.one("#chart-pick p.chart-pick__none").text(),
            "Resource figures are not shown without a verified sign-in.",
            "{path}"
        );
        assert_eq!(
            dom.one("#dash-chart .chart-empty").text(),
            "Resource figures are not shown without a verified sign-in.",
            "{path}"
        );
        assert_eq!(dom.count("svg.chart"), 0, "{path}: nothing is charted");
        assert_eq!(dom.count(".chart-legend li"), 0, "{path}: no legend");
        let live = dom.one("#dash-live");
        assert!(
            !live.has_attr("hx-get") && !live.has_attr("data-dash-refresh"),
            "{path}: nothing polls for figures that are withheld"
        );
        assert_eq!(
            dom.count("#auth-bearer-only"),
            1,
            "{path}: the shell still names the posture"
        );
    }
    let spanish = get("/ui?lang=es").await;
    assert_eq!(
        spanish.one("#dash-chart .chart-empty").text(),
        "Las cifras de recursos no se muestran sin un inicio de sesión verificado."
    );

    for path in RAIL_ROUTES {
        let dom = get(path).await;
        dom.one(r##"#type-rail-list a.filter-rail__item[data-type="Organization"]"##);
        assert_eq!(dom.count(".count"), 0, "{path}: the rail carries no count");
        assert!(!dom.text().contains("7,131"), "{path}");
    }

    // Back off: the same routes show their figures again.
    helios_ui::set_bearer_only_auth(false);
    let home = get("/ui").await;
    home.one(r#"p[data-dash-notice="live"]"#);
    assert_eq!(
        home.count(r#"#chart-pick [data-pick-name="Organization"]"#),
        1
    );
}
