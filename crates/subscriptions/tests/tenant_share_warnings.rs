//! Warnings for the per-tenant notification share: a share the engine has to
//! clamp is reported, and so is a share that ends up being the whole budget.

use std::sync::{Arc, Mutex};

use helios_subscriptions::{SubscriptionConfig, SubscriptionEngine};

const CLAMPED: &str = "Subscription per-tenant notification share is outside its range; clamping";
const NOT_ISOLATED: &str = "tenants are not isolated from each other";

#[derive(Clone)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl Warnings {
    fn new() -> Self {
        pin_tracing_interest();
        Self(Default::default())
    }

    fn all(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    fn matching(&self, needle: &str) -> Vec<String> {
        self.all()
            .into_iter()
            .filter(|line| line.contains(needle))
            .collect()
    }
}

/// `tracing-core` caches the interest of a callsite when it first runs, and
/// while at most one dispatcher is registered it asks only the default of the
/// running thread. Two permanent dispatchers that answer `sometimes` leave
/// each event to the dispatcher current when it fires, so a test on another
/// thread cannot cache `never` for a warning this one is waiting for.
fn pin_tracing_interest() {
    static PINS: std::sync::OnceLock<[tracing::Dispatch; 2]> = std::sync::OnceLock::new();
    PINS.get_or_init(|| {
        [
            tracing::Dispatch::new(SometimesInterest),
            tracing::Dispatch::new(SometimesInterest),
        ]
    });
}

struct SometimesInterest;

impl tracing::Subscriber for SometimesInterest {
    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        false
    }
    fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
        Some(tracing::metadata::LevelFilter::OFF)
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, _: &tracing::Event<'_>) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Line(String);
        impl tracing::field::Visit for Line {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0.push_str(&format!("{value:?}"));
                } else {
                    self.0.push_str(&format!(" {}={value:?};", field.name()));
                }
            }
        }
        let mut line = Line(String::new());
        event.record(&mut line);
        self.0.lock().unwrap().push(line.0);
    }
}

/// Builds an engine with the given limits and returns the effective share
/// with the warnings logged while it was built.
fn build(budget: usize, per_subscription: usize, share: Option<usize>) -> (usize, Warnings) {
    let warnings = Warnings::new();
    let effective = tracing::subscriber::with_default(warnings.clone(), || {
        SubscriptionEngine::new(
            SubscriptionConfig {
                max_pending_notifications: budget,
                per_subscription_queue_capacity: per_subscription,
                max_pending_notifications_per_tenant: share,
                ..SubscriptionConfig::default()
            },
            "https://example.org/fhir".into(),
        )
        .dispatch_snapshot()
        .max_pending_notifications_per_tenant
    });
    (effective, warnings)
}

fn assert_silent(warnings: &Warnings, needle: &str) {
    assert!(warnings.matching(needle).is_empty(), "{:?}", warnings.all());
}

fn assert_clamped(warnings: &Warnings, configured: usize, effective: usize) {
    let clamped = warnings.matching(CLAMPED);
    assert_eq!(clamped.len(), 1, "{:?}", warnings.all());
    assert!(
        clamped[0].contains(&format!(" configured={configured};")),
        "{clamped:?}"
    );
    assert!(
        clamped[0].contains(&format!(" effective={effective};")),
        "{clamped:?}"
    );
}

#[test]
fn a_share_inside_its_range_logs_nothing() {
    for (share, expected) in [(None, 512), (Some(100), 100), (Some(32), 32)] {
        let (effective, warnings) = build(1024, 32, share);
        assert_eq!(effective, expected);
        assert_silent(&warnings, CLAMPED);
        assert_silent(&warnings, NOT_ISOLATED);
    }
}

#[test]
fn a_share_above_the_budget_is_clamped_with_a_warning() {
    let (effective, warnings) = build(1024, 32, Some(4096));
    assert_eq!(effective, 1024);
    assert_clamped(&warnings, 4096, 1024);
    assert_silent(&warnings, NOT_ISOLATED);
}

#[test]
fn a_share_below_the_subscription_capacity_is_raised_with_a_warning() {
    let (effective, warnings) = build(1024, 32, Some(8));
    assert_eq!(effective, 32);
    assert_clamped(&warnings, 8, 32);
    assert_silent(&warnings, NOT_ISOLATED);
}

#[test]
fn a_default_share_raised_by_the_subscription_capacity_is_reported() {
    let (effective, warnings) = build(32, 20, None);
    assert_eq!(effective, 20);
    assert_clamped(&warnings, 16, 20);
    assert_silent(&warnings, NOT_ISOLATED);
}

#[test]
fn a_share_raised_to_the_whole_budget_warns_that_tenants_are_not_isolated() {
    for (per_subscription, share, configured) in [(32, None, 16), (64, None, 16), (32, Some(4), 4)]
    {
        let (effective, warnings) = build(32, per_subscription, share);
        assert_eq!(effective, 32);
        assert_clamped(&warnings, configured, 32);
        let not_isolated = warnings.matching(NOT_ISOLATED);
        assert_eq!(not_isolated.len(), 1, "{:?}", warnings.all());
        assert!(
            not_isolated[0].contains(" max_pending_notifications=32;"),
            "{not_isolated:?}"
        );
    }
}

#[test]
fn a_share_set_to_the_whole_budget_on_purpose_is_not_reported() {
    for per_subscription in [8, 32] {
        let (effective, warnings) = build(32, per_subscription, Some(32));
        assert_eq!(effective, 32);
        assert_silent(&warnings, CLAMPED);
        assert_silent(&warnings, NOT_ISOLATED);
    }
}
