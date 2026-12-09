//! Declarative catalog of the `search_index` indexes (#1059, #1084, #1160,
//! #1391).
//!
//! Generation 2 replaces the nine full value indexes with partial indexes that
//! carry `resource_id` as their trailing key, so a value-filtered scan can be
//! covered, and adds a partial index over contained rows on `search_index`
//! itself. New names, never changed keys: MongoDB refuses a different key
//! spec under an existing name (`IndexKeySpecsConflict`, 86), which would
//! fail every deployed boot.
//!
//! Generation 3 (#1160) moves contained rows off `search_index` entirely,
//! into their own `search_index_contained` collection ([`contained_specs`]),
//! so a standard search can never match through them by construction —
//! standard search never reads that collection. Generation 2's partial index
//! over contained rows on `search_index` ([`superseded_contained_spec`]) is
//! superseded: the builder drops it once the rows it used to serve have
//! moved (see `search_index_builder.rs`).
//!
//! Generation 4 (#1391) stores every date row as a range
//! `[value_date, value_date_end)`, and date searches filter on both ends.
//! `idx_search_date_v3` adds `value_date_end` between `value_date` and
//! `resource_id`, so a date search that bounds either end (`ge`, `gt`, `ne`,
//! `eb`, ...) stays a covered scan. Generation 2's `idx_search_date_v2`
//! ([`superseded_date_v2_spec`]) is superseded: the builder drops it once the
//! generation-4 set is ready.
//!
//! Generation 5 (#2394) stores `value_reference` without any `/_history/N`
//! suffix and writes `value_reference_target` (`Type/id`) on rows whose
//! reference was an absolute URL. `idx_search_reference_target_v2` is a
//! partial index over those rows only, so reference searches and `_revinclude`
//! match both shapes with exact `$in` lookups and no regex. It is purely
//! additive: nothing from generation 4 is superseded.
//!
//! Generation 6 adds `idx_search_composite_tuple_qty`, a partial index over the
//! `tuple_code` that the quantity row of a token+quantity composite group
//! carries (the codes of the group's token row), so `code=X AND value>N` is one
//! covered range scan. Rows written before it have no `tuple_code`; the planner
//! uses the index only for a tenant whose rows are known complete
//! (`composite_layout`).
//!
//! Generation 7 (#2588, #2601) adds `idx_search_date_end`, the date rows
//! ordered by the end of their range. A descending date sort over more matches
//! than the id-set cap reads its rows in sort order, an unfiltered `-date`
//! sort walks it instead of grouping the parameter, and the date filters
//! bounded on the range end (`gt`, one arm of `ge`/`ne`) seek on its leading
//! key. It is partial on `value_date`, like `idx_search_date_v3`, so rows
//! written before #1391 are in it too, with a null end.
//!
//! Generation 8 (#2602) adds `idx_search_quantity_high` and
//! `idx_search_quantity_range`, the quantity rows by interval end.
//!
//! Generation 9 (#3438) replaces generation 6's `idx_search_composite_tuple_qty`
//! ([`superseded_composite_tuple_spec`]) with `idx_search_composite_tuple_qty_v2`:
//! the same keys, partial on `composite_group` and `value_quantity_value`
//! instead of on `tuple_code`. A composite quantity row without `tuple_code`
//! is then a null-`tuple_code` key, so the coverage check of `composite_layout`
//! finds the unstamped rows with an index seek (a clean tenant: one key per
//! parameter, no document) instead of fetching every composite quantity row.
//! The tuple search carries `composite_group: {$exists: true}` so the planner
//! can prove the new partial filter; its value comparison proves the other
//! clause. The builder drops the generation-6 index once the generation-9 set
//! is ready.

use mongodb::{
    IndexModel,
    bson::{Bson, Document, doc},
    options::IndexOptions,
};

/// The collection every value spec in this catalog belongs to.
pub(crate) const SEARCH_INDEX_COLLECTION: &str = "search_index";
/// Where contained-resource rows live since generation 3 (#1160). The
/// standard search never reads it, which is what excludes contained rows
/// from a standard search by construction.
pub(crate) const SEARCH_INDEX_CONTAINED_COLLECTION: &str = "search_index_contained";
pub(crate) const SEARCH_DATE_RANGE_INDEX: &str = "idx_search_date_v3";
/// Date rows by range end, then start: the order of a descending date sort.
pub(crate) const SEARCH_DATE_END_INDEX: &str = "idx_search_date_end";

/// Quantity rows by interval upper bound, then lower bound (#2602): a search
/// bounded on the high end (`gt`, `ge`, `eb`, `ap`, ...) and a descending
/// quantity sort lead with `value_quantity_high`.
pub(crate) const SEARCH_QUANTITY_HIGH_INDEX: &str = "idx_search_quantity_high";

/// Proper quantity `Range` rows by upper bound, then lower bound (#2602): the
/// `ap` arm "a proper Range whose low is below the value and whose high
/// reaches it". Partial on the sparse `value_quantity_range_high`, which the
/// writer sets only when the high differs from the low, so a point (almost
/// every row) is not a key here. A partial filter cannot compare two fields,
/// hence the sparse field.
pub(crate) const SEARCH_QUANTITY_RANGE_INDEX: &str = "idx_search_quantity_range";

/// The sparse field behind [`SEARCH_QUANTITY_RANGE_INDEX`]: the interval end of a
/// quantity row whose end differs from its start; absent on a point.
pub(crate) const QUANTITY_RANGE_HIGH_FIELD: &str = "value_quantity_range_high";

/// The composite search index that composite and filtered sort queries hint.
pub(crate) const SEARCH_COMPOSITE_INDEX: &str = "idx_search_composite";
/// Token+quantity composite groups, keyed by the group's token codes
/// (generation 9, #3438): every composite quantity row, stamped or not, so an
/// unstamped one is a null-`tuple_code` key.
pub(crate) const COMPOSITE_TUPLE_INDEX: &str = "idx_search_composite_tuple_qty_v2";
/// Generation 6's tuple index, partial on `tuple_code`: superseded by
/// [`COMPOSITE_TUPLE_INDEX`] and dropped by the builder.
pub(crate) const SUPERSEDED_COMPOSITE_TUPLE_INDEX: &str = "idx_search_composite_tuple_qty";
pub(crate) const COMPOSITE_SLOT_PROBE_INDEX: &str = "idx_search_composite_slot_probe";
pub(crate) const CONTAINED_COMPOSITE_SLOT_PROBE_INDEX: &str =
    "idx_search_contained_composite_slot_probe";

/// Recorded in the `schema_version` document as `search_indexes.generation`
/// once every [`IndexBuild::Background`] spec is present and the superseded
/// indexes are gone. Generation 3 = generation 2 minus `idx_search_contained`
/// on `search_index` (contained rows moved to their own collection, #1160).
/// Generation 4 = generation 3 with `idx_search_date_v2` replaced by
/// `idx_search_date_v3`, which also carries `value_date_end`, so a date search
/// over the stored range `[value_date, value_date_end)` stays covered (#1391).
/// Generation 5 = generation 4 plus `idx_search_reference_target_v2` over the
/// absolute-reference side field `value_reference_target` (#2394).
/// Generation 6 = generation 5 plus [`SUPERSEDED_COMPOSITE_TUPLE_INDEX`]
/// (cq-p3; generation 9 replaced it).
/// Generation 7 = generation 6 plus [`SEARCH_DATE_END_INDEX`] (#2588).
/// Generation 8 = generation 7 plus [`SEARCH_QUANTITY_HIGH_INDEX`] and
/// [`SEARCH_QUANTITY_RANGE_INDEX`] (#2602); quantity rows gain
/// `value_quantity_high`, backfilled to `value_quantity_value`, and a proper
/// Range row also `value_quantity_range_high`.
/// Generation 9 = generation 8 with `idx_search_composite_tuple_qty` replaced
/// by [`COMPOSITE_TUPLE_INDEX`] (same keys, partial on `composite_group` and
/// `value_quantity_value`, #3438); rows are unchanged.
pub(crate) const SEARCH_INDEX_GENERATION: i32 = 9;

/// The generation that writes `value_quantity_high` (#2602). Pinned like
/// [`DATE_RANGE_GENERATION`]: a database recorded below it has no `Range`
/// quantity rows, because a `Range` produced none before, so the `$reindex`
/// reminder fires only on a transition from below it.
pub(crate) const QUANTITY_RANGE_GENERATION: i32 = 8;

const _: () = assert!(QUANTITY_RANGE_GENERATION <= SEARCH_INDEX_GENERATION);

/// The generation that added `value_date_end` to every date row (#1391), and
/// so the one the `$reindex` reminder in `search_index_builder.rs` is about: a
/// database recorded below it (or never recorded) may hold date rows without
/// `value_date_end`. Unlike [`SEARCH_INDEX_GENERATION`], which moves whenever a
/// later change adds or replaces an index, this stays 4: a database recorded at
/// 4 that moves to a later generation has no date rows to reindex (#2274).
pub(crate) const DATE_RANGE_GENERATION: i32 = 4;

// The reminder is given on the way to the current generation, so the
// generation it is about can never be ahead of it.
const _: () = assert!(DATE_RANGE_GENERATION <= SEARCH_INDEX_GENERATION);

/// The generation that writes `tuple_code` on token+quantity composite rows
/// (and built [`SUPERSEDED_COMPOSITE_TUPLE_INDEX`] over it; generation 9 reads
/// it through [`COMPOSITE_TUPLE_INDEX`]). Pinned like [`DATE_RANGE_GENERATION`]: a
/// database recorded below it was last booted by a binary that writes rows
/// without `tuple_code`, so its `tuple_code` markers are not trusted
/// (`composite_layout`).
/// Generation 5 (#2394) only normalized references, so a database recorded at
/// 5 was last booted by a binary that writes no `tuple_code` either.
pub(crate) const COMPOSITE_TUPLE_GENERATION: i32 = 6;

const _: () = assert!(COMPOSITE_TUPLE_GENERATION <= SEARCH_INDEX_GENERATION);

/// When an index is created relative to boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexBuild {
    /// Created by `initialize_schema_async`, awaited before the server serves.
    /// Only for indexes whose build is cheap on every deployment.
    Inline,
    /// Created by the post-boot `SearchIndexBuilder` in one `createIndexes`
    /// command, so a multi-hour build on a large `search_index` never holds
    /// startup.
    Background,
}

/// One `search_index` index.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SearchIndexSpec {
    pub name: &'static str,
    /// Insertion order is key order.
    pub keys: Document,
    /// `partialFilterExpression`, when the index covers only rows that carry
    /// its value field. Every value row populates exactly one value field, so
    /// a partial index holds one entry per matching row instead of one null
    /// entry per row of the whole collection.
    pub partial: Option<Document>,
    pub build: IndexBuild,
}

impl SearchIndexSpec {
    /// The driver model, for `Collection::create_index`.
    pub(crate) fn index_model(&self) -> IndexModel {
        let options = IndexOptions::builder()
            .name(Some(self.name.to_string()))
            .partial_filter_expression(self.partial.clone())
            .build();
        IndexModel::builder()
            .keys(self.keys.clone())
            .options(Some(options))
            .build()
    }

    /// One entry of a raw `createIndexes` command's `indexes` array.
    pub(crate) fn create_indexes_entry(&self) -> Document {
        let mut entry = doc! { "key": self.keys.clone(), "name": self.name };
        if let Some(partial) = &self.partial {
            entry.insert("partialFilterExpression", partial.clone());
        }
        entry
    }
}

const LEADING: [&str; 3] = ["tenant_id", "resource_type", "param_name"];

/// A generation-2 (or later) value index: leading triple, the value keys,
/// `resource_id`, partial on the first value key existing.
fn value_v2(name: &'static str, value_keys: &[&str]) -> SearchIndexSpec {
    let mut keys = Document::new();
    for k in LEADING.iter().chain(value_keys.iter()) {
        keys.insert(*k, 1_i32);
    }
    keys.insert("resource_id", 1_i32);
    SearchIndexSpec {
        name,
        keys,
        partial: Some(doc! { value_keys[0]: { "$exists": true } }),
        build: IndexBuild::Background,
    }
}

/// A generation-1 value index, kept only so the rollback script and the
/// builder's drop list are derived from one place.
fn value_v1(name: &'static str, value_keys: &[&str]) -> SearchIndexSpec {
    let mut keys = Document::new();
    for k in LEADING.iter().chain(value_keys.iter()) {
        keys.insert(*k, 1_i32);
    }
    SearchIndexSpec {
        name,
        keys,
        partial: None,
        build: IndexBuild::Background,
    }
}

/// The value index whose first value key is `field`, so its rows come in
/// value order: what a parameter sort past the id-set cap walks.
pub(crate) fn value_index_led_by(field: &str) -> Option<&'static str> {
    current_specs()
        .into_iter()
        .find(|spec| {
            spec.build == IndexBuild::Background
                && spec.keys.keys().nth(LEADING.len()).map(String::as_str) == Some(field)
        })
        .map(|spec| spec.name)
}

/// Every index `search_index` should have once the current generation is
/// complete.
pub(crate) fn current_specs() -> Vec<SearchIndexSpec> {
    vec![
        value_v2("idx_search_string_v2", &["value_string"]),
        // Code first: the commonest token predicate (`status=final`,
        // `code=8302-2`) carries no system, and a system-first index leaves
        // `value_token_system` as an unbounded middle key for it.
        value_v2(
            "idx_search_token_v2",
            &["value_token_code", "value_token_system"],
        ),
        // Generation 4 (#1391): a date row is the range
        // `[value_date, value_date_end)` and a search may bound either end.
        // Partial on `value_date` only, which every date row carries.
        value_v2(SEARCH_DATE_RANGE_INDEX, &["value_date", "value_date_end"]),
        // Generation 7 (#2588, #2601): a descending date sort and the date
        // filters bounded on the range end order or seek by it. Partial on `value_date`, not on the end, so a row written
        // before #1391 is a null-end key here rather than absent.
        SearchIndexSpec {
            name: SEARCH_DATE_END_INDEX,
            keys: doc! {
                "tenant_id": 1_i32,
                "resource_type": 1_i32,
                "param_name": 1_i32,
                "value_date_end": 1_i32,
                "value_date": 1_i32,
                "resource_id": 1_i32,
            },
            partial: Some(doc! { "value_date": { "$exists": true } }),
            build: IndexBuild::Background,
        },
        value_v2("idx_search_number_v2", &["value_number"]),
        value_v2(
            "idx_search_quantity_v2",
            &["value_quantity_value", "value_quantity_unit"],
        ),
        // Generation 8 (#2602): a quantity row is the closed interval
        // `[value_quantity_value, value_quantity_high]` and a search may bound
        // either end. Partial on `value_quantity_value`, not on the high, so a
        // row not yet backfilled is a null-high key here rather than absent.
        SearchIndexSpec {
            name: SEARCH_QUANTITY_HIGH_INDEX,
            keys: doc! {
                "tenant_id": 1_i32,
                "resource_type": 1_i32,
                "param_name": 1_i32,
                "value_quantity_high": 1_i32,
                "value_quantity_value": 1_i32,
                "resource_id": 1_i32,
            },
            partial: Some(doc! { "value_quantity_value": { "$exists": true } }),
            build: IndexBuild::Background,
        },
        // Generation 8 (#2602): the `ap` arm for proper Ranges only. Partial on
        // the sparse `value_quantity_range_high`, so a point is not a key; a
        // `Range` produced no quantity row before #2602, so no backfill.
        SearchIndexSpec {
            name: SEARCH_QUANTITY_RANGE_INDEX,
            keys: doc! {
                "tenant_id": 1_i32,
                "resource_type": 1_i32,
                "param_name": 1_i32,
                "value_quantity_range_high": 1_i32,
                "value_quantity_value": 1_i32,
                "resource_id": 1_i32,
            },
            partial: Some(doc! { "value_quantity_range_high": { "$exists": true } }),
            build: IndexBuild::Background,
        },
        // Generation 9 (#3438): equality on the group's code, then the
        // quantity range, then `resource_id` (ESR), so a code+value composite
        // is covered. `tuple_code` is an array (the bare code and
        // `system|code` of each coding), hence one entry per form. Partial on
        // the composite quantity rows, stamped or not: an unstamped row is a
        // null-`tuple_code` key the coverage check seeks.
        composite_tuple_spec(
            COMPOSITE_TUPLE_INDEX,
            doc! {
                "composite_group": { "$exists": true },
                "value_quantity_value": { "$exists": true },
            },
        ),
        value_v2("idx_search_reference_v2", &["value_reference"]),
        // Generation 5 (#2394): partial on `value_reference_target`, which only
        // absolute-URL reference rows carry, so the index grows with the number
        // of absolute references and not with the collection.
        value_v2(
            "idx_search_reference_target_v2",
            &["value_reference_target"],
        ),
        value_v2("idx_search_uri_v2", &["value_uri"]),
        value_v2("idx_search_token_display_v2", &["value_token_display"]),
        value_v2(
            "idx_search_identifier_type_v2",
            &["value_identifier_type_system", "value_identifier_type_code"],
        ),
        // Unchanged from generation 1. Both lead with `resource_id`;
        // `idx_search_composite` is hinted for resource-ID-led membership checks;
        // eligible later predicates may use value indexes instead.
        // `idx_search_resource` serves reindex deletes.
        SearchIndexSpec {
            name: SEARCH_COMPOSITE_INDEX,
            keys: doc! {
                "tenant_id": 1_i32,
                "resource_type": 1_i32,
                "resource_id": 1_i32,
                "param_name": 1_i32,
                "composite_group": 1_i32,
            },
            partial: None,
            build: IndexBuild::Inline,
        },
        SearchIndexSpec {
            name: "idx_search_resource",
            keys: doc! { "tenant_id": 1_i32, "resource_type": 1_i32, "resource_id": 1_i32 },
            partial: None,
            build: IndexBuild::Inline,
        },
        SearchIndexSpec {
            name: COMPOSITE_SLOT_PROBE_INDEX,
            keys: doc! {
                "tenant_id": 1_i32,
                "resource_type": 1_i32,
                "param_name": 1_i32,
                "composite_slot": 1_i32,
            },
            // Missing slots remain in this non-sparse index as null keys.
            // Exclude ordinary search rows to keep the boot build small.
            partial: Some(doc! { "composite_group": { "$exists": true } }),
            build: IndexBuild::Inline,
        },
    ]
}

/// The keys of the tuple index, generation 6 and 9 alike.
fn composite_tuple_spec(name: &'static str, partial: Document) -> SearchIndexSpec {
    SearchIndexSpec {
        name,
        keys: doc! {
            "tenant_id": 1_i32,
            "resource_type": 1_i32,
            "param_name": 1_i32,
            "tuple_code": 1_i32,
            "value_quantity_value": 1_i32,
            "resource_id": 1_i32,
        },
        partial: Some(partial),
        build: IndexBuild::Background,
    }
}

/// Generation 6's tuple index, partial on `tuple_code` (cq-p3). The builder
/// drops it once the generation-9 set is ready (#3438). Exact keys, so the
/// generation 9 -> 8 rollback script pre-builds what a generation-8 binary
/// expects.
pub(crate) fn superseded_composite_tuple_spec() -> SearchIndexSpec {
    composite_tuple_spec(
        SUPERSEDED_COMPOSITE_TUPLE_INDEX,
        doc! { "tuple_code": { "$exists": true } },
    )
}

/// The generation-1 value indexes the builder drops once their `_v2` twins
/// are ready. Exact keys, so the rollback script recreates what existed.
pub(crate) fn superseded_v1_specs() -> Vec<SearchIndexSpec> {
    vec![
        value_v1("idx_search_string", &["value_string"]),
        value_v1(
            "idx_search_token",
            &["value_token_system", "value_token_code"],
        ),
        value_v1("idx_search_date", &["value_date"]),
        value_v1("idx_search_number", &["value_number"]),
        value_v1(
            "idx_search_quantity",
            &["value_quantity_value", "value_quantity_unit"],
        ),
        value_v1("idx_search_reference", &["value_reference"]),
        value_v1("idx_search_uri", &["value_uri"]),
        value_v1("idx_search_token_display", &["value_token_display"]),
        value_v1(
            "idx_search_identifier_type",
            &["value_identifier_type_system", "value_identifier_type_code"],
        ),
    ]
}

/// The generation-2 date index the builder drops once `idx_search_date_v3`
/// (and the rest of the current generation) is ready (#1391). No rollback
/// script: a pre-generation-4 binary rebuilds it itself, in the background,
/// as one of its own missing generation-2 specs.
pub(crate) fn superseded_date_v2_spec() -> SearchIndexSpec {
    value_v2("idx_search_date_v2", &["value_date"])
}

/// The indexes of `search_index_contained`. Created inline at boot: contained
/// resources are rare, so the collection is small on every deployment.
pub(crate) fn contained_specs() -> Vec<SearchIndexSpec> {
    vec![
        // Same keys as the generation-2 partial index minus `is_contained`
        // (every row here is contained), so the contained pipeline's `$group`
        // still reads its key from the index.
        SearchIndexSpec {
            name: "idx_search_contained",
            keys: doc! {
                "tenant_id": 1_i32,
                "contained_type": 1_i32,
                "param_name": 1_i32,
                "resource_type": 1_i32,
                "resource_id": 1_i32,
                "contained_local_id": 1_i32,
            },
            partial: None,
            build: IndexBuild::Inline,
        },
        // Delete-by-container paths, mirroring `idx_search_resource`.
        SearchIndexSpec {
            name: "idx_search_contained_resource",
            keys: doc! { "tenant_id": 1_i32, "resource_type": 1_i32, "resource_id": 1_i32 },
            partial: None,
            build: IndexBuild::Inline,
        },
        SearchIndexSpec {
            name: CONTAINED_COMPOSITE_SLOT_PROBE_INDEX,
            keys: doc! {
                "tenant_id": 1_i32,
                "contained_type": 1_i32,
                "param_name": 1_i32,
                "composite_slot": 1_i32,
            },
            partial: Some(doc! { "composite_group": { "$exists": true } }),
            build: IndexBuild::Inline,
        },
    ]
}

/// The generation-2 partial index over contained rows on `search_index`,
/// dropped by the builder once the rows have moved. Exact keys, so the
/// rollback script recreates what existed.
pub(crate) fn superseded_contained_spec() -> SearchIndexSpec {
    SearchIndexSpec {
        name: "idx_search_contained",
        keys: doc! {
            "tenant_id": 1_i32,
            "contained_type": 1_i32,
            "is_contained": 1_i32,
            "param_name": 1_i32,
            "resource_type": 1_i32,
            "resource_id": 1_i32,
            "contained_local_id": 1_i32,
        },
        partial: Some(doc! { "is_contained": true }),
        build: IndexBuild::Background,
    }
}

/// A raw `createIndexes` command for `specs` on `collection`.
pub(crate) fn create_indexes_command_for(collection: &str, specs: &[&SearchIndexSpec]) -> Document {
    let indexes: Vec<Bson> = specs
        .iter()
        .map(|s| Bson::Document(s.create_indexes_entry()))
        .collect();
    doc! { "createIndexes": collection, "indexes": indexes }
}

/// A raw `createIndexes` command for `specs` on `search_index`. One command
/// builds every index in a single collection scan, which is why the builder
/// issues one command rather than one per index.
pub(crate) fn create_indexes_command(specs: &[&SearchIndexSpec]) -> Document {
    create_indexes_command_for(SEARCH_INDEX_COLLECTION, specs)
}

/// The `// Usage:` line of every generated mongosh script. mongosh gets the
/// URL exactly as HFS reads it: appending `/<database>` breaks a URL with a
/// query string such as `?replicaSet=rs0` (#2386).
const MONGOSH_USAGE: &str = "// Usage: mongosh \"$HFS_MONGODB_URL\" --file <this file>, with HFS_MONGODB_DATABASE exported\n";

/// The first statements of every generated mongosh script: select the
/// database named by `HFS_MONGODB_DATABASE`, or stop before changing anything
/// when it is unset (#2386). No top-level declaration, so two scripts can run
/// in one session.
const MONGOSH_SELECT_DATABASE: &str = concat!(
    "if (!process.env.HFS_MONGODB_DATABASE) {\n",
    "  throw new Error(\"HFS_MONGODB_DATABASE is not set: export the name of the database HFS uses (default helios)\");\n",
    "}\n",
    "db = db.getSiblingDB(process.env.HFS_MONGODB_DATABASE);\n",
);

/// The operator script: the same `createIndexes` command for `collection` as
/// relaxed extended JSON, wrapped for `mongosh`. `crates/persistence/mongodb/*.mongosh.js`
/// are generated from this and a unit test keeps them equal. The script
/// selects the database from `HFS_MONGODB_DATABASE` itself and is run with the
/// URL as is (#2386).
// Only this module's tests call it (to check the checked-in mongosh scripts
// are up to date); a normal build never generates the scripts at runtime.
#[allow(dead_code)]
pub(crate) fn mongosh_script_for(collection: &str, specs: &[SearchIndexSpec]) -> String {
    let refs: Vec<&SearchIndexSpec> = specs.iter().collect();
    let cmd = Bson::Document(create_indexes_command_for(collection, &refs)).into_relaxed_extjson();
    let json = serde_json::to_string_pretty(&cmd).expect("createIndexes command serializes");
    format!(
        "// Generated from crates/persistence/src/backends/mongodb/search_index_catalog.rs.\n\
         // Do not edit by hand: a unit test compares this file to the catalog.\n\
         {MONGOSH_USAGE}\
         // Builds every index in one collection scan; reads and writes continue meanwhile.\n\
         {MONGOSH_SELECT_DATABASE}\
         db.runCommand({json});\n"
    )
}

#[allow(dead_code)]
pub(crate) fn mongosh_script(specs: &[SearchIndexSpec]) -> String {
    mongosh_script_for(SEARCH_INDEX_COLLECTION, specs)
}

/// Downgrade helper: copies contained rows back into `search_index` with
/// `is_contained: true`, recreates the generation-2 partial index, and resets
/// the `schema_version` migration record (clears `contained_rows_moved`, sets
/// `generation` back to 2) so a pre-generation-3 binary serves `_contained`
/// searches again, and a later generation-3 boot re-runs the move instead of
/// skipping it.
#[allow(dead_code)]
pub(crate) fn contained_rollback_script() -> String {
    let spec = superseded_contained_spec();
    let refs = [&spec];
    let cmd = Bson::Document(create_indexes_command(&refs)).into_relaxed_extjson();
    let json = serde_json::to_string_pretty(&cmd).expect("createIndexes command serializes");
    format!(
        "// Generated from crates/persistence/src/backends/mongodb/search_index_catalog.rs.\n\
         // Do not edit by hand: a unit test compares this file to the catalog.\n\
         {MONGOSH_USAGE}\
         // Copies contained rows back into search_index (with is_contained: true) and\n\
         // recreates the generation-2 partial index, for a rollback to a binary that\n\
         // predates search_index_contained. Idempotent: rows already present are skipped.\n\
         {MONGOSH_SELECT_DATABASE}\
         db.search_index_contained.find().forEach(function (row) {{\n\
         \x20 row.is_contained = true;\n\
         \x20 try {{ db.search_index.insertOne(row); }} catch (e) {{ if (e.code !== 11000) throw e; }}\n\
         }});\n\
         // Reset the migration record so a later generation-3 boot re-runs the move: its\n\
         // inserts are duplicate-key no-ops for rows already copied back above, and it then\n\
         // deletes the source rows this script just restored.\n\
         db.schema_version.updateOne(\n\
         \x20 {{ _id: \"schema_version\" }},\n\
         \x20 {{ $unset: {{ \"search_indexes.contained_rows_moved\": \"\" }}, $set: {{ \"search_indexes.generation\": 2 }} }}\n\
         );\n\
         db.runCommand({json});\n"
    )
}

/// The generation 9 -> 8 rollback (#3438), in two runs chosen by
/// `HFS_ROLLBACK_STEP`: `prebuild`, while generation 9 still serves, builds
/// [`superseded_composite_tuple_spec`] so a generation-8 binary finds its tuple
/// index ready instead of building it with every plan waiting; `finish`, once
/// no generation-9 instance runs, drops [`COMPOSITE_TUPLE_INDEX`] and lowers a
/// recorded generation 9 to 8.
#[allow(dead_code)]
pub(crate) fn composite_tuple_v2_rollback_script() -> String {
    let spec = superseded_composite_tuple_spec();
    let refs = [&spec];
    let cmd = Bson::Document(create_indexes_command(&refs)).into_relaxed_extjson();
    let json = serde_json::to_string_pretty(&cmd).expect("createIndexes command serializes");
    let old = SUPERSEDED_COMPOSITE_TUPLE_INDEX;
    let new = COMPOSITE_TUPLE_INDEX;
    let from = SEARCH_INDEX_GENERATION;
    let to = SEARCH_INDEX_GENERATION - 1;
    format!(
        "// Generated from crates/persistence/src/backends/mongodb/search_index_catalog.rs.\n\
         // Do not edit by hand: a unit test compares this file to the catalog.\n\
         {MONGOSH_USAGE}\
         // Rolls search_index generation {from} back to {to} (#3438), in two runs chosen by\n\
         // HFS_ROLLBACK_STEP:\n\
         //   prebuild: while generation-{from} instances still serve, builds {old},\n\
         //     the tuple index a generation-{to} binary expects, in one collection scan; reads and\n\
         //     writes continue. Without it, a generation-{to} binary builds it itself after boot and\n\
         //     keeps every search_index plan on its fallback until that build ends.\n\
         //   finish: once no generation-{from} instance runs, drops {new}\n\
         //     (\"index not found\" is ignored) and lowers a recorded search_indexes.generation of\n\
         //     {from} to {to}, so a generation-{from} build that boots again rebuilds it and drops {old}.\n\
         // Leaves the rows and the tuple_code markers as they are: generation {to} writes tuple_code too.\n\
         {MONGOSH_SELECT_DATABASE}\
         if (process.env.HFS_ROLLBACK_STEP === \"prebuild\") {{\n\
         \x20 printjson(db.runCommand({json}));\n\
         }} else if (process.env.HFS_ROLLBACK_STEP === \"finish\") {{\n\
         \x20 try {{\n\
         \x20   printjson(db.search_index.dropIndex(\"{new}\"));\n\
         \x20 }} catch (e) {{\n\
         \x20   if (e.codeName !== \"IndexNotFound\" && e.codeName !== \"NamespaceNotFound\") {{\n\
         \x20     throw e;\n\
         \x20   }}\n\
         \x20   print(\"{new}: \" + e.codeName + \" (nothing to drop)\");\n\
         \x20 }}\n\
         \x20 db.schema_version.updateOne(\n\
         \x20   {{ _id: \"schema_version\", \"search_indexes.generation\": {from} }},\n\
         \x20   {{ $set: {{ \"search_indexes.generation\": NumberInt({to}) }} }}\n\
         \x20 );\n\
         \x20 printjson(db.schema_version.findOne({{ _id: \"schema_version\" }}));\n\
         }} else {{\n\
         \x20 throw new Error(\"HFS_ROLLBACK_STEP must be prebuild or finish\");\n\
         }}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value_specs() -> Vec<SearchIndexSpec> {
        current_specs()
            .into_iter()
            .filter(|s| s.build == IndexBuild::Background)
            .collect()
    }

    #[test]
    fn current_specs_include_inline_composite_slot_probe() {
        let names: Vec<&str> = current_specs().iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            vec![
                "idx_search_string_v2",
                "idx_search_token_v2",
                "idx_search_date_v3",
                SEARCH_DATE_END_INDEX,
                "idx_search_number_v2",
                "idx_search_quantity_v2",
                SEARCH_QUANTITY_HIGH_INDEX,
                SEARCH_QUANTITY_RANGE_INDEX,
                COMPOSITE_TUPLE_INDEX,
                "idx_search_reference_v2",
                "idx_search_reference_target_v2",
                "idx_search_uri_v2",
                "idx_search_token_display_v2",
                "idx_search_identifier_type_v2",
                "idx_search_composite",
                "idx_search_resource",
                COMPOSITE_SLOT_PROBE_INDEX,
            ]
        );
        assert_eq!(SEARCH_INDEX_GENERATION, 9);
        assert_eq!(COMPOSITE_TUPLE_GENERATION, 6);
        assert_eq!(QUANTITY_RANGE_GENERATION, 8);
    }

    #[test]
    fn date_v3_carries_the_range_end_and_is_partial_on_the_start() {
        let date = current_specs()
            .into_iter()
            .find(|s| s.name == "idx_search_date_v3")
            .unwrap();
        let keys: Vec<&str> = date.keys.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "tenant_id",
                "resource_type",
                "param_name",
                "value_date",
                "value_date_end",
                "resource_id"
            ]
        );
        assert_eq!(
            date.partial,
            Some(doc! { "value_date": { "$exists": true } })
        );
        assert_eq!(date.build, IndexBuild::Background);
    }

    #[test]
    fn date_end_orders_by_the_range_end_and_is_partial_on_the_start() {
        let date = current_specs()
            .into_iter()
            .find(|s| s.name == SEARCH_DATE_END_INDEX)
            .unwrap();
        let keys: Vec<&str> = date.keys.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "tenant_id",
                "resource_type",
                "param_name",
                "value_date_end",
                "value_date",
                "resource_id"
            ]
        );
        assert_eq!(
            date.partial,
            Some(doc! { "value_date": { "$exists": true } })
        );
        assert_eq!(date.build, IndexBuild::Background);
    }

    #[test]
    fn quantity_high_orders_by_the_interval_end_and_is_partial_on_the_low() {
        let spec = current_specs()
            .into_iter()
            .find(|s| s.name == SEARCH_QUANTITY_HIGH_INDEX)
            .unwrap();
        let keys: Vec<&str> = spec.keys.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "tenant_id",
                "resource_type",
                "param_name",
                "value_quantity_high",
                "value_quantity_value",
                "resource_id"
            ]
        );
        assert_eq!(
            spec.partial,
            Some(doc! { "value_quantity_value": { "$exists": true } })
        );
        assert_eq!(spec.build, IndexBuild::Background);
    }

    #[test]
    fn quantity_range_index_is_sparse_on_the_range_high() {
        let spec = current_specs()
            .into_iter()
            .find(|s| s.name == SEARCH_QUANTITY_RANGE_INDEX)
            .unwrap();
        let keys: Vec<&str> = spec.keys.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "tenant_id",
                "resource_type",
                "param_name",
                QUANTITY_RANGE_HIGH_FIELD,
                "value_quantity_value",
                "resource_id"
            ]
        );
        assert_eq!(
            spec.partial,
            Some(doc! { QUANTITY_RANGE_HIGH_FIELD: { "$exists": true } })
        );
        assert_eq!(spec.build, IndexBuild::Background);
    }

    #[test]
    fn every_sortable_value_field_has_an_index_led_by_it() {
        for (field, index) in [
            ("value_string", "idx_search_string_v2"),
            ("value_token_code", "idx_search_token_v2"),
            ("value_date", "idx_search_date_v3"),
            ("value_number", "idx_search_number_v2"),
            ("value_quantity_value", "idx_search_quantity_v2"),
            ("value_reference", "idx_search_reference_v2"),
            ("value_uri", "idx_search_uri_v2"),
        ] {
            assert_eq!(value_index_led_by(field), Some(index), "{field}");
        }
        assert_eq!(value_index_led_by("value_token_system"), None);
    }

    #[test]
    fn superseded_date_v2_is_the_generation2_date_index_and_not_current() {
        let v2 = superseded_date_v2_spec();
        assert_eq!(v2.name, "idx_search_date_v2");
        assert_eq!(
            v2.keys,
            doc! { "tenant_id": 1_i32, "resource_type": 1_i32, "param_name": 1_i32, "value_date": 1_i32, "resource_id": 1_i32 }
        );
        assert_eq!(v2.partial, Some(doc! { "value_date": { "$exists": true } }));
        assert!(
            current_specs().iter().all(|s| s.name != v2.name),
            "idx_search_date_v2 is both superseded and current"
        );
    }

    /// #3438: generation 9 re-keys the tuple index under a new name (a
    /// changed partial filter under the old name would be
    /// `IndexKeySpecsConflict`), with the generation-6 keys unchanged.
    #[test]
    fn the_tuple_index_keeps_its_keys_under_a_new_name_and_partial_filter() {
        let current = current_specs()
            .into_iter()
            .find(|s| s.name == COMPOSITE_TUPLE_INDEX)
            .unwrap();
        let old = superseded_composite_tuple_spec();
        assert_eq!(current.name, "idx_search_composite_tuple_qty_v2");
        assert_eq!(old.name, "idx_search_composite_tuple_qty");
        assert_eq!(current.keys, old.keys);
        assert_eq!(
            current.keys.keys().map(String::as_str).collect::<Vec<_>>(),
            vec![
                "tenant_id",
                "resource_type",
                "param_name",
                "tuple_code",
                "value_quantity_value",
                "resource_id"
            ]
        );
        assert_eq!(
            current.partial,
            Some(doc! {
                "composite_group": { "$exists": true },
                "value_quantity_value": { "$exists": true },
            })
        );
        assert_eq!(
            old.partial,
            Some(doc! { "tuple_code": { "$exists": true } })
        );
        assert!(
            current_specs().iter().all(|s| s.name != old.name),
            "the generation-6 tuple index is both superseded and current"
        );
    }

    #[test]
    fn contained_specs_include_inline_composite_slot_probe() {
        let specs = contained_specs();
        assert_eq!(specs.len(), 3);
        assert!(specs.iter().all(|s| s.build == IndexBuild::Inline));
        let by_name = |n: &str| specs.iter().find(|s| s.name == n).expect(n).clone();
        assert_eq!(
            by_name("idx_search_contained")
                .keys
                .keys()
                .collect::<Vec<_>>(),
            vec![
                "tenant_id",
                "contained_type",
                "param_name",
                "resource_type",
                "resource_id",
                "contained_local_id"
            ]
        );
        assert_eq!(
            by_name("idx_search_contained_resource")
                .keys
                .keys()
                .collect::<Vec<_>>(),
            vec!["tenant_id", "resource_type", "resource_id"]
        );
        let probe = by_name(CONTAINED_COMPOSITE_SLOT_PROBE_INDEX);
        assert_eq!(
            probe.keys.keys().map(String::as_str).collect::<Vec<_>>(),
            vec![
                "tenant_id",
                "contained_type",
                "param_name",
                "composite_slot"
            ]
        );
        assert_eq!(
            probe.partial,
            Some(doc! { "composite_group": { "$exists": true } })
        );
        assert_eq!(SEARCH_INDEX_CONTAINED_COLLECTION, "search_index_contained");
    }

    #[test]
    fn superseded_contained_spec_is_the_generation2_partial_index() {
        let c = superseded_contained_spec();
        assert_eq!(c.name, "idx_search_contained");
        assert_eq!(
            c.keys.keys().collect::<Vec<_>>(),
            vec![
                "tenant_id",
                "contained_type",
                "is_contained",
                "param_name",
                "resource_type",
                "resource_id",
                "contained_local_id"
            ]
        );
        assert_eq!(c.partial, Some(doc! { "is_contained": true }));
    }

    #[test]
    fn create_indexes_command_for_targets_the_named_collection() {
        let specs = contained_specs();
        let refs: Vec<&SearchIndexSpec> = specs.iter().collect();
        let cmd = create_indexes_command_for(SEARCH_INDEX_CONTAINED_COLLECTION, &refs);
        assert_eq!(cmd.get_str("createIndexes"), Ok("search_index_contained"));
        assert_eq!(cmd.get_array("indexes").unwrap().len(), 3);
    }

    #[test]
    fn contained_prebuild_script_in_docs_matches_the_catalog() {
        let expected = mongosh_script_for(SEARCH_INDEX_CONTAINED_COLLECTION, &contained_specs());
        let on_disk = include_str!("../../../mongodb/search-index-contained.mongosh.js");
        assert_eq!(
            on_disk, expected,
            "crates/persistence/mongodb/search-index-contained.mongosh.js is stale"
        );
    }

    #[test]
    fn composite_tuple_v2_rollback_script_in_docs_matches_the_catalog() {
        let on_disk = include_str!("../../../mongodb/composite-tuple-v2-rollback.mongosh.js");
        assert_eq!(
            on_disk,
            composite_tuple_v2_rollback_script(),
            "crates/persistence/mongodb/composite-tuple-v2-rollback.mongosh.js is stale; \
             regenerate it from composite_tuple_v2_rollback_script()"
        );
        let script = composite_tuple_v2_rollback_script();
        assert!(script.contains("\"name\": \"idx_search_composite_tuple_qty\""));
        assert!(
            script.contains("db.search_index.dropIndex(\"idx_search_composite_tuple_qty_v2\")")
        );
        assert!(script.contains("\"search_indexes.generation\": 9 }"));
        assert!(script.contains("NumberInt(8)"));
    }

    #[test]
    fn contained_rollback_script_in_docs_matches_the_catalog() {
        let on_disk = include_str!("../../../mongodb/search-index-contained-rollback.mongosh.js");
        assert_eq!(on_disk, contained_rollback_script());
    }

    #[test]
    fn every_value_spec_is_partial_on_its_leading_value_key_and_ends_in_resource_id() {
        for spec in value_specs() {
            let keys: Vec<&str> = spec.keys.keys().map(String::as_str).collect();
            assert_eq!(
                &keys[..3],
                &["tenant_id", "resource_type", "param_name"],
                "{}",
                spec.name
            );
            assert_eq!(keys.last(), Some(&"resource_id"), "{}", spec.name);
            // The date-end index keeps rows without an end, so it is
            // partial on the start that every date row carries.
            if spec.name == COMPOSITE_TUPLE_INDEX {
                // Every composite quantity row, stamped or not (#3438).
                assert_eq!(
                    spec.partial,
                    Some(doc! {
                        "composite_group": { "$exists": true },
                        "value_quantity_value": { "$exists": true },
                    })
                );
                assert_eq!(spec.build, IndexBuild::Background);
                continue;
            }
            let leading_value = if spec.name == SEARCH_DATE_END_INDEX {
                "value_date"
            } else if spec.name == SEARCH_QUANTITY_RANGE_INDEX {
                // Its own sparse field leads the partial filter, not the key
                // after the prefix (which is the same field here).
                "value_quantity_range_high"
            } else if spec.name == SEARCH_QUANTITY_HIGH_INDEX {
                // Same reason, for the interval end (#2602).
                "value_quantity_value"
            } else {
                keys[3]
            };
            let partial = spec
                .partial
                .as_ref()
                .unwrap_or_else(|| panic!("{} has no partial filter", spec.name));
            assert_eq!(
                partial,
                &doc! { leading_value: { "$exists": true } },
                "{} partial filter must be on its leading value key",
                spec.name
            );
            assert_eq!(spec.build, IndexBuild::Background, "{}", spec.name);
        }
    }

    #[test]
    fn token_v2_is_code_first() {
        let token = current_specs()
            .into_iter()
            .find(|s| s.name == "idx_search_token_v2")
            .unwrap();
        let keys: Vec<&str> = token.keys.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "tenant_id",
                "resource_type",
                "param_name",
                "value_token_code",
                "value_token_system",
                "resource_id"
            ]
        );
    }

    #[test]
    fn composite_and_resource_are_unchanged_and_inline() {
        let specs = current_specs();
        let composite = specs
            .iter()
            .find(|s| s.name == "idx_search_composite")
            .unwrap();
        assert_eq!(
            composite.keys,
            doc! { "tenant_id": 1_i32, "resource_type": 1_i32, "resource_id": 1_i32, "param_name": 1_i32, "composite_group": 1_i32 }
        );
        assert_eq!(composite.partial, None);
        assert_eq!(composite.build, IndexBuild::Inline);
        let resource = specs
            .iter()
            .find(|s| s.name == "idx_search_resource")
            .unwrap();
        assert_eq!(
            resource.keys,
            doc! { "tenant_id": 1_i32, "resource_type": 1_i32, "resource_id": 1_i32 }
        );
        assert_eq!(resource.partial, None);
        assert_eq!(resource.build, IndexBuild::Inline);
        let probe = specs
            .iter()
            .find(|s| s.name == COMPOSITE_SLOT_PROBE_INDEX)
            .unwrap();
        assert_eq!(
            probe.keys.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["tenant_id", "resource_type", "param_name", "composite_slot"]
        );
        assert_eq!(
            probe.partial,
            Some(doc! { "composite_group": { "$exists": true } })
        );
        assert_eq!(probe.build, IndexBuild::Inline);
    }

    #[test]
    fn superseded_v1_names_are_exactly_the_nine_old_value_indexes_and_do_not_collide() {
        let v1: Vec<&str> = superseded_v1_specs().iter().map(|s| s.name).collect();
        assert_eq!(
            v1,
            vec![
                "idx_search_string",
                "idx_search_token",
                "idx_search_date",
                "idx_search_number",
                "idx_search_quantity",
                "idx_search_reference",
                "idx_search_uri",
                "idx_search_token_display",
                "idx_search_identifier_type",
            ]
        );
        let current: Vec<&str> = current_specs().iter().map(|s| s.name).collect();
        for name in &v1 {
            assert!(
                !current.contains(name),
                "{name} is both superseded and current"
            );
        }
        // The old token index is system-first; pin it so the rollback script is faithful.
        let token = superseded_v1_specs()
            .into_iter()
            .find(|s| s.name == "idx_search_token")
            .unwrap();
        let keys: Vec<&str> = token.keys.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "tenant_id",
                "resource_type",
                "param_name",
                "value_token_system",
                "value_token_code"
            ]
        );
    }

    #[test]
    fn create_indexes_command_carries_name_key_and_partial_filter() {
        let specs = current_specs();
        let background: Vec<&SearchIndexSpec> = specs
            .iter()
            .filter(|s| s.build == IndexBuild::Background)
            .collect();
        let cmd = create_indexes_command(&background);
        assert_eq!(cmd.get_str("createIndexes"), Ok("search_index"));
        let indexes = cmd.get_array("indexes").unwrap();
        assert_eq!(indexes.len(), 14);
        let first = indexes[0].as_document().unwrap();
        assert_eq!(first.get_str("name"), Ok("idx_search_string_v2"));
        assert_eq!(first.get_document("key").unwrap(), &background[0].keys);
        assert_eq!(
            first.get_document("partialFilterExpression").unwrap(),
            &doc! { "value_string": { "$exists": true } }
        );
        let composite_entry = current_specs()
            .into_iter()
            .find(|s| s.name == "idx_search_composite")
            .unwrap()
            .create_indexes_entry();
        assert!(!composite_entry.contains_key("partialFilterExpression"));
    }

    #[test]
    fn prebuild_script_in_docs_matches_the_catalog() {
        let expected = mongosh_script(
            &current_specs()
                .into_iter()
                .filter(|s| s.build == IndexBuild::Background)
                .collect::<Vec<_>>(),
        );
        let on_disk = include_str!("../../../mongodb/search-index-v2.mongosh.js");
        assert_eq!(
            on_disk, expected,
            "crates/persistence/mongodb/search-index-v2.mongosh.js is stale; regenerate it from mongosh_script()"
        );
    }

    #[test]
    fn rollback_script_in_docs_matches_the_catalog() {
        let expected = mongosh_script(&superseded_v1_specs());
        let on_disk = include_str!("../../../mongodb/search-index-v1-rollback.mongosh.js");
        assert_eq!(
            on_disk, expected,
            "crates/persistence/mongodb/search-index-v1-rollback.mongosh.js is stale; regenerate it from mongosh_script()"
        );
    }

    /// #2386: mongosh gets the URL as is, so the scripts select the database
    /// themselves from `HFS_MONGODB_DATABASE`, before touching `db`.
    #[test]
    fn generated_scripts_select_the_database_from_the_environment() {
        let scripts = [
            ("search-index-v2.mongosh.js", mongosh_script(&value_specs())),
            (
                "search-index-v1-rollback.mongosh.js",
                mongosh_script(&superseded_v1_specs()),
            ),
            (
                "search-index-contained.mongosh.js",
                mongosh_script_for(SEARCH_INDEX_CONTAINED_COLLECTION, &contained_specs()),
            ),
            (
                "search-index-contained-rollback.mongosh.js",
                contained_rollback_script(),
            ),
            (
                "composite-tuple-v2-rollback.mongosh.js",
                composite_tuple_v2_rollback_script(),
            ),
        ];
        for (name, script) in &scripts {
            assert!(
                !script.contains("$HFS_MONGODB_URL/"),
                "{name} appends a path to the URL"
            );
            assert!(
                script.contains("// Usage: mongosh \"$HFS_MONGODB_URL\" --file <this file>"),
                "{name} has no URL-as-is usage line"
            );
            let lines: Vec<&str> = script.lines().collect();
            let first_code = lines
                .iter()
                .find(|l| !l.starts_with("//"))
                .unwrap_or_else(|| panic!("{name} has no code"));
            assert_eq!(
                *first_code, "if (!process.env.HFS_MONGODB_DATABASE) {",
                "{name} must check HFS_MONGODB_DATABASE before any other statement"
            );
            let select = lines
                .iter()
                .position(|l| *l == "db = db.getSiblingDB(process.env.HFS_MONGODB_DATABASE);")
                .unwrap_or_else(|| panic!("{name} never selects the database"));
            assert!(
                !lines[..select]
                    .iter()
                    .any(|l| l.trim_start().starts_with("db.")),
                "{name} touches db before selecting the database"
            );
        }
    }

    /// #2386: no operator doc may append a path to `$HFS_MONGODB_URL`.
    /// `mongosh "$HFS_MONGODB_URL/$HFS_MONGODB_DATABASE"` turns a URL such as
    /// `mongodb://h:27017/?replicaSet=rs0` into `.../?replicaSet=rs0/helios`,
    /// which is not a valid URL. Reads every `*.md` and `*.mongosh.js` in
    /// `crates/persistence/mongodb/` at test time, so a page added later is covered too.
    #[test]
    fn mongodb_docs_never_append_a_path_to_the_url() {
        let dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/mongodb"));
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
            .map(|entry| entry.expect("directory entry").path())
            .filter(|path| {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                name.ends_with(".md") || name.ends_with(".mongosh.js")
            })
            .collect();
        files.sort();

        // A moved directory must fail loudly, not pass on an empty scan.
        let names: Vec<&str> = files
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
            .collect();
        for expected in [
            "search-indexes.md",
            "tenant-count-index.md",
            "search-index-v2.mongosh.js",
            "search-index-v1-rollback.mongosh.js",
            "search-index-contained.mongosh.js",
            "search-index-contained-rollback.mongosh.js",
            "composite-tuple-v2-rollback.mongosh.js",
        ] {
            assert!(
                names.contains(&expected),
                "crates/persistence/mongodb/{expected} was not scanned (found {names:?})"
            );
        }

        let mut offenders = Vec::new();
        for path in &files {
            let text = std::fs::read_to_string(path)
                .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
            for (index, line) in text.lines().enumerate() {
                if line.contains("$HFS_MONGODB_URL/") {
                    offenders.push(format!(
                        "crates/persistence/mongodb/{}:{}: {}",
                        path.file_name().and_then(|n| n.to_str()).unwrap_or("?"),
                        index + 1,
                        line.trim()
                    ));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "`$HFS_MONGODB_URL/` appends a path to the URL, which breaks a URL with a query \
             string (#2386). Use `mongosh \"$HFS_MONGODB_URL\" --eval \
             \"db.getSiblingDB('$HFS_MONGODB_DATABASE')...\"`, or `--file <script>` with \
             HFS_MONGODB_DATABASE exported. Found:\n{}",
            offenders.join("\n")
        );
    }
}
