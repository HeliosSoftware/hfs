//! Schema resolution: how the engine turns a name or canonical URL into a
//! [`FhirSchema`].
//!
//! Mirrors the SearchParameter registry pattern in `crates/fhir/src/search/`:
//! an `Arc`-backed in-memory registry, composable so tenant-uploaded profiles
//! can overlay the embedded core packs.

use crate::schema::FhirSchema;
use std::collections::HashMap;
use std::sync::Arc;

/// Drop a FHIR `|version` suffix (`url|4.0.1` → `url`).
///
/// The IG Publisher's `pin-canonicals` parameter rewrites a canonical to
/// `url|version` when an IG is published with `pin-all` (the tools IG
/// recommends it; the default is `pin-none`). The registry indexes the core
/// packs under the unversioned canonical, so lookup accepts both. An exact
/// key still wins. Lookup does not compare versions: the schema loaded under
/// the URL is returned, and the walk reports a pinned version that differs
/// from [`FhirSchema::version`](crate::FhirSchema::version). A `#fragment` with no `|` is left intact; a fragment after
/// the version is dropped with it, because the registry keys schemas rather
/// than elements.
pub fn strip_canonical_version(reference: &str) -> &str {
    match reference.split_once('|') {
        Some((url, _)) => url,
        None => reference,
    }
}

/// Resolves a schema reference — a bare name (`"Patient"`) or a canonical URL
/// (`"http://hl7.org/fhir/StructureDefinition/Patient"`, with or without a
/// `|version` suffix) — to a schema.
pub trait SchemaResolver: Send + Sync {
    /// Returns the schema, or `None` if the reference is unknown.
    fn resolve(&self, reference: &str) -> Option<Arc<FhirSchema>>;
}

/// In-memory schema registry.
///
/// Schemas are indexed under every identity they carry: the explicit key they
/// were inserted with, their `url`, and their `name`. All aliases map to the
/// same `Arc`, so identity-based deduplication in the engine treats them as
/// one schema.
#[derive(Debug, Default)]
pub struct SchemaRegistry {
    map: HashMap<String, Arc<FhirSchema>>,
}

impl SchemaRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Extension definitions applicable at any of the given element
    /// contexts (#363): schemas of kind `extension` whose declared context
    /// expressions intersect `contexts`. Deduplicated by canonical URL and
    /// sorted by name for a stable picker order.
    pub fn extensions_applicable(&self, contexts: &[&str]) -> Vec<Arc<FhirSchema>> {
        let mut out: Vec<Arc<FhirSchema>> = self
            .map
            .values()
            .filter(|schema| schema.kind.as_deref() == Some(crate::schema::kind::EXTENSION))
            .filter(|schema| {
                schema
                    .context
                    .as_deref()
                    .is_some_and(|cs| cs.iter().any(|c| contexts.contains(&c.as_str())))
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out.dedup_by(|a, b| a.url == b.url);
        out
    }

    /// Number of distinct keys (aliases included).
    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Remove the schema `reference` resolves to, under every key it is
    /// registered with (its aliases included). Returns `false` when
    /// `reference` resolves to nothing.
    pub fn remove(&mut self, reference: &str) -> bool {
        let Some(schema) = self.map.get(reference).cloned() else {
            return false;
        };
        self.map.retain(|_, held| !Arc::ptr_eq(held, &schema));
        true
    }

    /// Insert a schema under an explicit key, plus its `url`/`name` aliases.
    ///
    /// The explicit key wins on collision (later inserts overwrite earlier
    /// ones for the same key — last write wins, like the JS fixture maps).
    pub fn insert_named(&mut self, key: impl Into<String>, schema: FhirSchema) {
        let schema = Arc::new(schema);
        let key = key.into();
        if let Some(url) = schema.url.clone()
            && url != key
        {
            self.map.insert(url, Arc::clone(&schema));
        }
        if let Some(name) = schema.name.clone()
            && name != key
        {
            self.map.insert(name, Arc::clone(&schema));
        }
        self.map.insert(key, schema);
    }

    /// Insert a schema under its own `url` and `name`.
    ///
    /// Returns `false` (and stores nothing) if the schema carries neither.
    pub fn insert(&mut self, schema: FhirSchema) -> bool {
        match (schema.url.clone(), schema.name.clone()) {
            (Some(url), _) => {
                self.insert_named(url, schema);
                true
            }
            (None, Some(name)) => {
                self.insert_named(name, schema);
                true
            }
            (None, None) => false,
        }
    }

    /// Insert a schema under its canonical `url` only.
    ///
    /// Unlike [`Self::insert`], the schema's `name` is not indexed, so the
    /// schema is never returned for a bare type or resource name. Returns
    /// `false` (and stores nothing) if the schema carries no `url`.
    pub fn insert_by_url(&mut self, schema: FhirSchema) -> bool {
        match schema.url.clone() {
            Some(url) => {
                self.map.insert(url, Arc::new(schema));
                true
            }
            None => false,
        }
    }

    /// Build a registry from `(key, schema)` pairs.
    pub fn from_named(iter: impl IntoIterator<Item = (String, FhirSchema)>) -> Self {
        let mut reg = Self::new();
        for (k, s) in iter {
            reg.insert_named(k, s);
        }
        reg
    }
}

impl SchemaResolver for SchemaRegistry {
    fn resolve(&self, reference: &str) -> Option<Arc<FhirSchema>> {
        if let Some(schema) = self.map.get(reference) {
            return Some(Arc::clone(schema));
        }
        let bare = strip_canonical_version(reference);
        if bare != reference {
            self.map.get(bare).cloned()
        } else {
            None
        }
    }
}

/// Layered resolver: earlier layers win. Used to overlay tenant-uploaded
/// profiles on top of an embedded core pack.
#[derive(Clone, Default)]
pub struct CompositeResolver {
    layers: Vec<Arc<dyn SchemaResolver>>,
}

impl CompositeResolver {
    pub fn new(layers: Vec<Arc<dyn SchemaResolver>>) -> Self {
        Self { layers }
    }

    /// Add a layer with lower precedence than all existing layers.
    pub fn push(&mut self, layer: Arc<dyn SchemaResolver>) {
        self.layers.push(layer);
    }
}

impl SchemaResolver for CompositeResolver {
    fn resolve(&self, reference: &str) -> Option<Arc<FhirSchema>> {
        self.layers.iter().find_map(|l| l.resolve(reference))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str) -> FhirSchema {
        FhirSchema {
            name: Some(name.to_string()),
            url: Some(format!("http://example.org/{name}")),
            ..Default::default()
        }
    }

    #[test]
    fn resolves_by_key_url_and_name() {
        let mut reg = SchemaRegistry::new();
        reg.insert_named("PatKey", named("Patient"));
        let by_key = reg.resolve("PatKey").unwrap();
        let by_url = reg.resolve("http://example.org/Patient").unwrap();
        let by_name = reg.resolve("Patient").unwrap();
        assert!(Arc::ptr_eq(&by_key, &by_url));
        assert!(Arc::ptr_eq(&by_key, &by_name));
        assert!(reg.resolve("nope").is_none());
    }

    #[test]
    fn resolves_versioned_canonical_to_unversioned_url() {
        let mut reg = SchemaRegistry::new();
        reg.insert(named("Patient"));
        let bare = reg
            .resolve("http://example.org/Patient")
            .expect("unversioned");
        let versioned = reg
            .resolve("http://example.org/Patient|4.0.1")
            .expect("versioned canonical");
        assert!(Arc::ptr_eq(&bare, &versioned));
        // `url|version#fragment` names an element of the pinned definition.
        // The registry keys schemas, so the fragment is dropped with the version.
        assert!(
            reg.resolve("http://example.org/Patient|4.0.1#Patient.id")
                .is_some()
        );
        assert!(reg.resolve("http://example.org/missing|4.0.1").is_none());
        // A fragment with no version is a different key, not a version suffix.
        assert!(
            reg.resolve("http://example.org/Patient#Patient.id")
                .is_none()
        );
    }

    #[test]
    fn an_exact_versioned_key_wins_over_the_unversioned_fallback() {
        let mut reg = SchemaRegistry::new();
        reg.insert(named("Patient"));
        assert!(reg.insert_by_url(FhirSchema {
            name: Some("Patient401".to_string()),
            url: Some("http://example.org/Patient|4.0.1".to_string()),
            ..Default::default()
        }));
        assert_eq!(
            reg.resolve("http://example.org/Patient|4.0.1")
                .and_then(|s| s.name.clone())
                .as_deref(),
            Some("Patient401")
        );
        let bare = reg.resolve("http://example.org/Patient").unwrap();
        let other = reg.resolve("http://example.org/Patient|4.0.2").unwrap();
        assert!(Arc::ptr_eq(&bare, &other));
    }

    #[test]
    fn insert_by_url_does_not_index_the_name() {
        let mut reg = SchemaRegistry::new();
        assert!(reg.insert_by_url(named("Patient")));
        assert!(reg.resolve("http://example.org/Patient").is_some());
        assert!(reg.resolve("Patient").is_none());
        assert_eq!(reg.len(), 1);

        let nameless_url = FhirSchema {
            name: Some("Patient".to_string()),
            ..Default::default()
        };
        assert!(!reg.insert_by_url(nameless_url));
        assert!(reg.resolve("Patient").is_none());
        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn composite_earlier_layer_wins() {
        let mut base = SchemaRegistry::new();
        base.insert_named(
            "Patient",
            FhirSchema {
                kind: Some("resource".into()),
                ..Default::default()
            },
        );
        let mut overlay = SchemaRegistry::new();
        overlay.insert_named(
            "Patient",
            FhirSchema {
                kind: Some("constraint".into()),
                ..Default::default()
            },
        );

        let composite = CompositeResolver::new(vec![Arc::new(overlay), Arc::new(base)]);
        assert_eq!(
            composite.resolve("Patient").unwrap().kind.as_deref(),
            Some("constraint")
        );
    }
}

#[cfg(test)]
mod extension_catalogue_tests {
    use crate::packs::core_registry;
    use helios_fhir::FhirVersion;

    /// #363: the R4 pack now embeds the core extension definitions with
    /// their applicability contexts, queryable by element context.
    #[test]
    fn r4_pack_offers_profiled_extensions_by_context() {
        let registry = core_registry(FhirVersion::R4);
        let for_patient = registry.extensions_applicable(&["Patient"]);
        assert!(
            for_patient.iter().any(|s| s.url.as_deref()
                == Some("http://hl7.org/fhir/StructureDefinition/patient-birthPlace")),
            "birthPlace applies to Patient: {:?}",
            for_patient
                .iter()
                .filter_map(|s| s.url.clone())
                .take(8)
                .collect::<Vec<_>>()
        );
        let for_name = registry.extensions_applicable(&["HumanName.family"]);
        assert!(
            for_name.iter().any(|s| s.url.as_deref()
                == Some("http://hl7.org/fhir/StructureDefinition/humanname-own-name")),
            "own-name applies to HumanName"
        );
        assert!(
            !for_name.iter().any(|s| s.url.as_deref()
                == Some("http://hl7.org/fhir/StructureDefinition/patient-birthPlace")),
            "contexts scope the offer"
        );
    }

    /// #488: the R4B pack carries its own core extension catalogue, same
    /// contract as R4. (R5/R6 stay empty until the Extensions Pack IG is
    /// sourced — the decision is recorded on the issue.)
    #[cfg(feature = "R4B")]
    #[test]
    fn r4b_pack_offers_profiled_extensions_by_context() {
        let registry = core_registry(FhirVersion::R4B);
        let for_patient = registry.extensions_applicable(&["Patient"]);
        assert!(
            for_patient.iter().any(|s| s.url.as_deref()
                == Some("http://hl7.org/fhir/StructureDefinition/patient-birthPlace")),
            "birthPlace applies to Patient in R4B"
        );
        assert!(
            !registry
                .extensions_applicable(&["HumanName.family"])
                .is_empty(),
            "element-scoped contexts populated"
        );
    }
}

#[cfg(test)]
mod removal_tests {
    use super::*;

    fn schema(name: &str) -> FhirSchema {
        FhirSchema {
            name: Some(name.to_string()),
            url: Some(format!("http://example.org/{name}")),
            ..Default::default()
        }
    }

    #[test]
    fn remove_drops_every_alias_of_the_schema() {
        let mut reg = SchemaRegistry::new();
        assert!(reg.insert(schema("Gold")));
        assert!(reg.insert(schema("Silver")));

        assert!(reg.remove("http://example.org/Gold"));

        assert!(reg.resolve("http://example.org/Gold").is_none());
        assert!(reg.resolve("Gold").is_none());
        assert!(reg.resolve("http://example.org/Silver").is_some());
        assert!(reg.resolve("Silver").is_some());
    }

    #[test]
    fn remove_leaves_a_key_another_schema_took_over() {
        let mut reg = SchemaRegistry::new();
        assert!(reg.insert(schema("Gold")));
        reg.insert_named(
            "Gold",
            FhirSchema {
                url: Some("http://example.org/Other".to_string()),
                ..Default::default()
            },
        );

        assert!(reg.remove("http://example.org/Gold"));

        assert!(reg.resolve("http://example.org/Gold").is_none());
        assert_eq!(
            reg.resolve("Gold").and_then(|s| s.url.clone()).as_deref(),
            Some("http://example.org/Other")
        );
    }

    #[test]
    fn remove_of_an_unknown_reference_changes_nothing() {
        let mut reg = SchemaRegistry::new();
        assert!(reg.insert(schema("Gold")));
        let before = reg.len();

        assert!(!reg.remove("http://example.org/Nope"));

        assert_eq!(reg.len(), before);
    }
}
