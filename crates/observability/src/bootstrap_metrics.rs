//! Process-level Prometheus gauges for the terminology server's bootstrap
//! sync.
//!
//! A bootstrap file can carry resources that are left out because a REST
//! resource holds their canonical or id. The file is not imported again while
//! that holds, so these gauges are what tells an operator that part of a
//! bootstrap file is missing from the store.
//!
//! `/metrics` is public (see [`crate::metrics`]), so the gauges carry no
//! labels: file names and canonical URLs are in the startup log only.
//!
//! Every function is safe to call without an installed recorder: the
//! [`metrics`] facade then records into its no-op recorder.

/// Gauge: bootstrap files with at least one resource left out.
pub(crate) const BOOTSTRAP_REFUSED_FILES: &str = "hts_bootstrap_refused_files";
/// Gauge: resources left out of the store across those files.
pub(crate) const BOOTSTRAP_REFUSED_RESOURCES: &str = "hts_bootstrap_refused_resources";

/// Publish how many bootstrap files have resources left out, and how many
/// resources that is in total.
pub fn set_bootstrap_refusals(files: u64, resources: u64) {
    metrics::gauge!(BOOTSTRAP_REFUSED_FILES).set(files as f64);
    metrics::gauge!(BOOTSTRAP_REFUSED_RESOURCES).set(resources as f64);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_without_a_recorder_does_not_panic() {
        set_bootstrap_refusals(1, 3);
    }

    #[test]
    fn gauges_render_the_published_values() {
        let recorder = crate::metrics::builder("test").build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || set_bootstrap_refusals(2, 5));
        let text = handle.render();

        let published = |name: &str, value: u64| {
            text.lines().any(|line| {
                line.starts_with(name)
                    && !line.starts_with(&format!("{name}_"))
                    && line.ends_with(&format!(" {value}"))
            })
        };
        assert!(published(BOOTSTRAP_REFUSED_FILES, 2), "files:\n{text}");
        assert!(
            published(BOOTSTRAP_REFUSED_RESOURCES, 5),
            "resources:\n{text}"
        );
    }
}
