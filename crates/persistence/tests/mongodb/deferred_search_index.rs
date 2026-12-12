//! #1975: a transaction Bundle of at least
//! `MongoBackendConfig::transaction_bundle_deferred_index_entries` entries
//! commits without its `search_index` rows and writes them after the commit.
//!
//! Child module of the `mongodb_tests` root; `use super::*;` reaches its
//! private harness, as in `transaction_retry.rs`.
//!
//! Every test runs with a threshold of 5 entries ([`THRESHOLD`]) so a 6-entry
//! Bundle already takes the deferred path. What the transaction wrote is read
//! from the server's own record of it: the `applyOps` entry of `local.oplog.rs`
//! the commit produced (see [`Oplog`]). That proves "no search writes inside the
//! transaction" and "below N is unchanged" without a production-only hook. The
//! post-commit step is interrupted with the server's `failCommand` failpoint
//! (scoped to the backend's `appName`, like `transaction_retry.rs`), with a
//! request that is dropped mid-step, and with a 1 ms `bundle_transaction_deadline`.
//! A restart is simulated by a fresh backend on the same database calling
//! `repair_deferred_search_index`.
//!
//! The last test is an ignored ceiling harness with its own small-cache
//! mongo:7.0 replica set; see [`deferred_indexing_raises_the_lone_bundle_ceiling`].

use super::*;

use std::time::{Duration, Instant};

use futures::TryStreamExt;
use helios_persistence::backends::mongodb::DeferredIndexStepTotals;
use mongodb::bson::Timestamp;
use mongodb::bson::oid::ObjectId;
use serde_json::Value;

use crate::bulk_submit::FailPoint;

/// The deferral threshold of every test (except where stated): a Bundle of 5 or
/// more entries defers its rows.
pub(super) const THRESHOLD: usize = 5;

pub(super) const MRN_SYSTEM: &str = "http://example.org/mrn";

// ---------------------------------------------------------------------------
// Backends
// ---------------------------------------------------------------------------

/// A backend on the shared replica set whose driver connections carry `app`
/// (for failpoints), with `transaction_bundle_deferred_index_entries` set to
/// `min_entries` (`Some(0)` = never defer, `None` = the gate's room).
/// `configure` adjusts the config just before the backend is built.
pub(super) async fn deferred_backend(
    test: &str,
    app: &str,
    min_entries: Option<usize>,
    configure: impl FnOnce(&mut MongoBackendConfig),
) -> Option<MongoBackend> {
    let connection_string = shared_mongo::connection_string().await?;
    deferred_backend_at(&connection_string, test, app, min_entries, configure).await
}

/// [`deferred_backend`] on the server at `connection_string` instead of the
/// shared replica set, for a test that runs on a mongod of its own.
pub(super) async fn deferred_backend_at(
    connection_string: &str,
    test: &str,
    app: &str,
    min_entries: Option<usize>,
    configure: impl FnOnce(&mut MongoBackendConfig),
) -> Option<MongoBackend> {
    let connection_string = append_query_param(connection_string, "retryWrites=false");
    let mut config = MongoBackendConfig {
        connection_string,
        database_name: build_test_database_name(test),
        app_name: Some(app.to_string()),
        data_dir: Some(repo_data_dir()),
        transaction_bundle_deferred_index_entries: min_entries,
        ..Default::default()
    };
    configure(&mut config);
    build_backend(config).await
}

/// Has `backend` record the `missing_params` fingerprints (#1999) of every
/// type a [`patient_bundle`] writes, and waits until the catalog holds them.
/// The first write of a type records its fingerprint with a background
/// `update` upsert; an `update` failpoint enabled before that would be spent
/// (or counted) on the catalog write instead of the post-commit batch. The
/// resources go to a tenant of their own.
async fn record_missing_fingerprints(backend: &MongoBackend) {
    let tenant = create_tenant("missing-fp-record");
    let resources = [
        patient_json("Recorded", "MRN-RECORDED"),
        observation_json("Patient/recorded", 0),
        medication_request_json("Patient/recorded"),
        json!({"resourceType": "Medication"}),
    ];
    for content in resources {
        let resource_type = content["resourceType"].as_str().unwrap().to_string();
        backend
            .seed_create(&tenant, &resource_type, content, FhirVersion::default())
            .await
            .expect("create a resource to record its fingerprint");
    }
    let waited = Instant::now();
    while count_docs(backend, "missing_params_fingerprints", doc! {}).await < 4 {
        assert!(
            waited.elapsed() < Duration::from_secs(10),
            "the missing_params fingerprints were never recorded"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A second backend on `backend`'s database under another `appName`, with the
/// default config: a restarted server, or another instance, that runs the
/// repair.
async fn same_db_backend(backend: &MongoBackend, app: &str) -> Option<MongoBackend> {
    let config = MongoBackendConfig {
        connection_string: backend.config().connection_string.clone(),
        database_name: backend.config().database_name.clone(),
        app_name: Some(app.to_string()),
        data_dir: Some(repo_data_dir()),
        ..Default::default()
    };
    build_backend(config).await
}

/// True when the topology cannot run transactions and the test must skip (only
/// possible against an external standalone `HFS_TEST_MONGODB_URL`).
pub(super) fn lacks_transactions<T>(result: &Result<T, TransactionError>) -> bool {
    if !matches!(
        result,
        Err(TransactionError::UnsupportedIsolationLevel { .. })
    ) {
        return false;
    }
    assert!(
        !transactions_required(),
        "the harness's own Mongo container is a replica set and must support transactions"
    );
    eprintln!("Skipping (MongoDB topology does not support transactions)");
    true
}

// ---------------------------------------------------------------------------
// Bundles
// ---------------------------------------------------------------------------

pub(super) fn post(url: &str, resource: Value, full_url: &str) -> BundleEntry {
    BundleEntry {
        method: BundleMethod::Post,
        url: url.to_string(),
        resource: Some(resource),
        full_url: Some(full_url.to_string()),
        ..Default::default()
    }
}

pub(super) fn post_if_none_exist(
    url: &str,
    resource: Value,
    full_url: &str,
    criteria: &str,
) -> BundleEntry {
    BundleEntry {
        if_none_exist: Some(criteria.to_string()),
        ..post(url, resource, full_url)
    }
}

pub(super) fn patient_json(family: &str, mrn: &str) -> Value {
    json!({
        "resourceType": "Patient",
        "identifier": [{"system": MRN_SYSTEM, "value": mrn}],
        "name": [{"family": family}],
    })
}

pub(super) fn observation_json(subject: &str, n: usize) -> Value {
    json!({
        "resourceType": "Observation",
        "status": "final",
        "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4"}]},
        "subject": {"reference": subject},
        "valueQuantity": {
            "value": 60 + n,
            "unit": "/min",
            "system": "http://unitsofmeasure.org",
            "code": "/min",
        },
    })
}

/// A MedicationRequest whose `contained` holds the Medication its
/// `medicationReference` points at, so it has `search_index_contained` rows.
pub(super) fn medication_request_json(subject: &str) -> Value {
    json!({
        "resourceType": "MedicationRequest",
        "status": "active",
        "intent": "order",
        "medicationReference": {"reference": "#med"},
        "subject": {"reference": subject},
        "contained": [{
            "resourceType": "Medication",
            "id": "med",
            "code": {
                "coding": [{
                    "system": "http://www.nlm.nih.gov/research/umls/rxnorm",
                    "code": "314076"
                }],
                "text": "Lisinopril"
            }
        }],
    })
}

/// One Patient (identifier `MRN_SYSTEM|<mrn>`, name `family`) under a `urn:uuid`,
/// `n_obs` Observations whose subject is that urn, and one MedicationRequest
/// with a contained Medication for the same patient: `n_obs + 2` POST entries,
/// in that order.
pub(super) fn patient_bundle(n_obs: usize, family: &str, mrn: &str) -> Vec<BundleEntry> {
    let urn = format!("urn:uuid:{}", uuid::Uuid::new_v4());
    let mut entries = vec![post("Patient", patient_json(family, mrn), &urn)];
    for n in 0..n_obs {
        entries.push(post(
            "Observation",
            observation_json(&urn, n),
            &format!("urn:uuid:{}", uuid::Uuid::new_v4()),
        ));
    }
    entries.push(post(
        "MedicationRequest",
        medication_request_json(&urn),
        &format!("urn:uuid:{}", uuid::Uuid::new_v4()),
    ));
    entries
}

/// `(resource type, id)` of every entry of a result, from its `location`.
pub(super) fn located(result: &BundleResult) -> Vec<(String, String)> {
    result
        .entries
        .iter()
        .map(|entry| {
            let location = entry
                .location
                .as_deref()
                .expect("every entry of these Bundles has a location");
            let path = location.split("/_history").next().unwrap_or(location);
            let mut parts = path.rsplit('/');
            let id = parts.next().expect("a location names an id");
            let resource_type = parts.next().expect("a location names a type");
            (resource_type.to_string(), id.to_string())
        })
        .collect()
}

// ---------------------------------------------------------------------------
// What the database holds
// ---------------------------------------------------------------------------

pub(super) async fn raw_db(backend: &MongoBackend) -> mongodb::Database {
    raw_test_client(&backend.config().connection_string)
        .await
        .expect("raw client")
        .database(&backend.config().database_name)
}

/// Documents in the `search_index_pending` ledger.
pub(super) async fn ledger_count(backend: &MongoBackend) -> u64 {
    count_docs(backend, "search_index_pending", doc! {}).await
}

/// `resources` documents of the tenant still carrying `search_rows_pending`.
pub(super) async fn marker_count(backend: &MongoBackend, tenant_id: &str) -> u64 {
    count_docs(
        backend,
        "resources",
        doc! { "tenant_id": tenant_id, "search_rows_pending": { "$exists": true } },
    )
    .await
}

/// `(search_index, search_index_contained)` rows of one resource.
pub(super) async fn row_counts(
    backend: &MongoBackend,
    tenant_id: &str,
    resource_type: &str,
    id: &str,
) -> (u64, u64) {
    let key = doc! {
        "tenant_id": tenant_id,
        "resource_type": resource_type,
        "resource_id": id,
    };
    (
        count_docs(backend, "search_index", key.clone()).await,
        count_docs(backend, "search_index_contained", key).await,
    )
}

async fn counts_for(
    backend: &MongoBackend,
    tenant_id: &str,
    resources: &[(String, String)],
) -> Vec<(u64, u64)> {
    let mut counts = Vec::new();
    for (resource_type, id) in resources {
        counts.push(row_counts(backend, tenant_id, resource_type, id).await);
    }
    counts
}

/// `value` as JSON with every object's keys sorted.
fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap(),
                        canonical(&map[key])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical).collect();
            format!("[{}]", parts.join(","))
        }
        other => other.to_string(),
    }
}

/// Every row of one resource in both row collections, minus `_id`, `resource_id`
/// and `tenant_id`, as canonical JSON, sorted. Two resources with equal
/// fingerprints have the same rows (a duplicate row set would differ).
async fn row_fingerprints(
    backend: &MongoBackend,
    tenant_id: &str,
    resource_type: &str,
    id: &str,
) -> Vec<String> {
    let db = raw_db(backend).await;
    let mut out = Vec::new();
    for collection in ["search_index", "search_index_contained"] {
        let rows: Vec<Document> = db
            .collection::<Document>(collection)
            .find(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "resource_id": id,
            })
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        for mut row in rows {
            row.remove("_id");
            row.remove("resource_id");
            row.remove("tenant_id");
            let value = Bson::Document(row).into_relaxed_extjson();
            out.push(format!("{collection}:{}", canonical(&value)));
        }
    }
    out.sort();
    out
}

/// [`row_fingerprints`] of each resource, with the Bundle's own ids replaced by
/// `<idN>` (N = the resource's position), so Bundles run on different backends
/// compare equal when their rows do.
pub(super) async fn normalized_fingerprints(
    backend: &MongoBackend,
    tenant_id: &str,
    resources: &[(String, String)],
) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for (resource_type, id) in resources {
        let mut rows = row_fingerprints(backend, tenant_id, resource_type, id).await;
        for row in &mut rows {
            for (n, (_, known)) in resources.iter().enumerate() {
                *row = row.replace(known.as_str(), &format!("<id{n}>"));
            }
        }
        rows.sort();
        out.push(rows);
    }
    out
}

/// `(type, id)` of every `resources` document of the tenant, in no set order.
async fn stored_refs(backend: &MongoBackend, tenant_id: &str) -> Vec<(String, String)> {
    let rows: Vec<Document> = raw_db(backend)
        .await
        .collection::<Document>("resources")
        .find(doc! { "tenant_id": tenant_id })
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    rows.iter()
        .map(|row| {
            (
                row.get_str("resource_type").unwrap().to_string(),
                row.get_str("id").unwrap().to_string(),
            )
        })
        .collect()
}

async fn search_ids(
    backend: &MongoBackend,
    tenant: &TenantContext,
    query: SearchQuery,
) -> Vec<String> {
    let mut ids: Vec<String> = backend
        .search(tenant, &query)
        .await
        .expect("search")
        .resources
        .items
        .iter()
        .map(|resource| resource.id().to_string())
        .collect();
    ids.sort();
    ids
}

fn param(
    name: &str,
    param_type: SearchParamType,
    value: &str,
) -> helios_persistence::types::SearchParameter {
    SearchParameter {
        name: name.to_string(),
        param_type,
        modifier: None,
        values: vec![SearchValue::eq(value)],
        chain: vec![],
        components: vec![],
    }
}

fn token_param(name: &str, value: &str) -> SearchParameter {
    param(name, SearchParamType::Token, value)
}

fn string_param(name: &str, value: &str) -> SearchParameter {
    param(name, SearchParamType::String, value)
}

pub(super) fn reference_param(name: &str, value: &str) -> SearchParameter {
    param(name, SearchParamType::Reference, value)
}

/// Ids of the Patients with identifier `MRN_SYSTEM|<mrn>`.
pub(super) async fn patients_by_mrn(
    backend: &MongoBackend,
    tenant: &TenantContext,
    mrn: &str,
) -> Vec<String> {
    search_ids(
        backend,
        tenant,
        SearchQuery::new("Patient")
            .with_parameter(token_param("identifier", &format!("{MRN_SYSTEM}|{mrn}"))),
    )
    .await
}

pub(super) async fn patients_by_family(
    backend: &MongoBackend,
    tenant: &TenantContext,
    family: &str,
) -> Vec<String> {
    search_ids(
        backend,
        tenant,
        SearchQuery::new("Patient").with_parameter(string_param("family", family)),
    )
    .await
}

/// The `missing_params` array of one `resources` document (#1984), or `None`
/// when the document has none: a failed extraction removes it.
async fn missing_params_of(
    backend: &MongoBackend,
    tenant_id: &str,
    resource_type: &str,
    id: &str,
) -> Option<Vec<String>> {
    let stored = raw_db(backend)
        .await
        .collection::<Document>("resources")
        .find_one(doc! { "tenant_id": tenant_id, "resource_type": resource_type, "id": id })
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("{resource_type}/{id} is stored"));
    let names = stored.get_array("missing_params").ok()?;
    Some(
        names
            .iter()
            .map(|name| name.as_str().expect("a parameter name").to_string())
            .collect(),
    )
}

/// The `missing_params_fp` stamp of one `resources` document (#1999), or `None`
/// when the document has none. The stamp depends only on the active definitions
/// of the resource's type, so two backends with the same definitions give equal
/// stamps. A deferred create has none until its batch (or the repair) writes it.
async fn missing_params_fp_of(
    backend: &MongoBackend,
    tenant_id: &str,
    resource_type: &str,
    id: &str,
) -> Option<String> {
    let stored = raw_db(backend)
        .await
        .collection::<Document>("resources")
        .find_one(doc! { "tenant_id": tenant_id, "resource_type": resource_type, "id": id })
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("{resource_type}/{id} is stored"));
    stored.get_str("missing_params_fp").ok().map(str::to_string)
}

/// `name:missing=<missing>` as a search parameter.
fn missing_param(name: &str, param_type: SearchParamType, missing: bool) -> SearchParameter {
    SearchParameter {
        modifier: Some(SearchModifier::Missing),
        ..param(name, param_type, if missing { "true" } else { "false" })
    }
}

/// Ids of the resources of `resource_type` that `name:missing=<missing>` finds.
async fn ids_missing(
    backend: &MongoBackend,
    tenant: &TenantContext,
    resource_type: &str,
    name: &str,
    param_type: SearchParamType,
    missing: bool,
) -> Vec<String> {
    search_ids(
        backend,
        tenant,
        SearchQuery::new(resource_type).with_parameter(missing_param(name, param_type, missing)),
    )
    .await
}

async fn observations_of(
    backend: &MongoBackend,
    tenant: &TenantContext,
    patient_id: &str,
) -> Vec<String> {
    search_ids(
        backend,
        tenant,
        SearchQuery::new("Observation")
            .with_parameter(reference_param("subject", &format!("Patient/{patient_id}"))),
    )
    .await
}

/// Everything a [`patient_bundle`] is searched by finds it, and every resource
/// of it has rows. `resources` is the Bundle's `located` result.
async fn assert_bundle_searchable(
    backend: &MongoBackend,
    tenant: &TenantContext,
    resources: &[(String, String)],
    family: &str,
    mrn: &str,
    n_obs: usize,
) {
    let patient_id = &resources[0].1;
    assert_eq!(
        patients_by_mrn(backend, tenant, mrn).await,
        vec![patient_id.clone()],
        "Patient?identifier"
    );
    assert_eq!(
        patients_by_family(backend, tenant, family).await,
        vec![patient_id.clone()],
        "Patient?family"
    );
    assert_eq!(
        observations_of(backend, tenant, patient_id).await.len(),
        n_obs,
        "Observation?subject"
    );
    let tenant_id = tenant.tenant_id().as_str();
    for (resource_type, id) in resources {
        let (own, _) = row_counts(backend, tenant_id, resource_type, id).await;
        assert!(own > 0, "{resource_type}/{id} has search rows");
    }
}

async fn assert_no_rows(backend: &MongoBackend, tenant_id: &str, resources: &[(String, String)]) {
    for (resource_type, id) in resources {
        assert_eq!(
            row_counts(backend, tenant_id, resource_type, id).await,
            (0, 0),
            "{resource_type}/{id} has no search rows yet"
        );
    }
}

/// The first repair pass (no minimum age) after which the ledger is empty. A
/// pass can lose a write conflict to a transaction the test left behind and
/// leave its chunk for the next one, so this retries for a few seconds.
async fn repair_until_clear(
    backend: &MongoBackend,
) -> helios_persistence::backends::mongodb::DeferredIndexRepairReport {
    for _ in 0..20 {
        let report = backend
            .repair_deferred_search_index(Duration::ZERO, 10)
            .await
            .expect("repair pass");
        if report.remaining == 0 {
            return report;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("the repair did not clear the ledger in 10 s");
}

// ---------------------------------------------------------------------------
// The oplog
// ---------------------------------------------------------------------------

/// The newest oplog timestamp, or `None` when the oplog cannot be read (an
/// external standalone server).
async fn oplog_head(client: &Client) -> Option<Timestamp> {
    let head = client
        .database("local")
        .collection::<Document>("oplog.rs")
        .find_one(doc! {})
        .sort(doc! { "$natural": -1_i32 })
        .await
        .ok()??;
    head.get_timestamp("ts").ok()
}

/// The `applyOps` operations of every transaction committed after `since` that
/// touched `db_name`, oldest first, one entry per committed transaction.
async fn committed_txns(client: &Client, db_name: &str, since: Timestamp) -> Vec<Vec<Document>> {
    let entries: Vec<Document> = client
        .database("local")
        .collection::<Document>("oplog.rs")
        .find(doc! {
            "ts": { "$gt": since },
            "op": "c",
            "o.applyOps.ns": { "$regex": format!("^{db_name}\\.") },
        })
        .sort(doc! { "ts": 1_i32 })
        .await
        .expect("read the oplog")
        .try_collect()
        .await
        .expect("read the oplog");
    entries
        .iter()
        .filter_map(|entry| {
            let ops = entry.get_document("o").ok()?.get_array("applyOps").ok()?;
            Some(
                ops.iter()
                    .filter_map(|op| op.as_document().cloned())
                    .collect(),
            )
        })
        .collect()
}

/// A window on the oplog that opens when it is taken.
struct Oplog {
    client: Client,
    since: Timestamp,
}

impl Oplog {
    /// Marks the current end of the oplog. On the harness's own replica set the
    /// oplog must be readable, and a failure to read it fails the test: the
    /// oplog assertions are the proof of what the transaction wrote, and they
    /// must not vanish quietly. Against an external `HFS_TEST_MONGODB_URL`,
    /// which may be a standalone server, it returns `None` (after saying so)
    /// and the caller skips its oplog assertions.
    async fn begin(backend: &MongoBackend) -> Option<Oplog> {
        let client = raw_test_client(&backend.config().connection_string)
            .await
            .ok();
        let since = match &client {
            Some(client) => oplog_head(client).await,
            None => None,
        };
        match (client, since) {
            (Some(client), Some(since)) => Some(Oplog { client, since }),
            _ => {
                assert!(
                    !transactions_required(),
                    "the harness's own Mongo replica set must expose local.oplog.rs to the \
                     test client; the oplog assertions would otherwise be skipped silently"
                );
                eprintln!("the oplog cannot be read here; skipping the oplog assertions");
                None
            }
        }
    }

    /// The transactions committed on `backend`'s database since [`Oplog::begin`].
    async fn committed(&self, backend: &MongoBackend) -> Vec<Vec<Document>> {
        committed_txns(&self.client, &backend.config().database_name, self.since).await
    }
}

fn count_ops(ops: &[Document], db: &str, collection: &str, op: &str) -> usize {
    let ns = format!("{db}.{collection}");
    ops.iter()
        .filter(|entry| {
            entry.get_str("ns").is_ok_and(|v| v == ns) && entry.get_str("op").is_ok_and(|v| v == op)
        })
        .count()
}

/// The inserted documents of a transaction's `resources` inserts.
fn resource_inserts<'a>(ops: &'a [Document], db: &str) -> Vec<&'a Document> {
    let ns = format!("{db}.resources");
    ops.iter()
        .filter(|entry| {
            entry.get_str("ns").is_ok_and(|v| v == ns)
                && entry.get_str("op").is_ok_and(|v| v == "i")
        })
        .filter_map(|entry| entry.get_document("o").ok())
        .collect()
}

/// The transaction that inserted into `resources`: the Bundle's own. The
/// post-commit batches only update `resources`.
fn bundle_txn<'a>(txns: &'a [Vec<Document>], db: &str) -> &'a [Document] {
    txns.iter()
        .find(|ops| count_ops(ops, db, "resources", "i") > 0)
        .expect("the oplog holds the Bundle's transaction")
}

// ---------------------------------------------------------------------------
// Below the threshold, and with the deferral off: unchanged
// ---------------------------------------------------------------------------

/// A Bundle that does not defer: its transaction holds exactly the search rows
/// that exist afterwards, no ledger and no marker, and nothing else commits.
async fn assert_inline_bundle(test: &str, min_entries: Option<usize>, n_obs: usize) {
    let Some(backend) = deferred_backend(test, test, min_entries, |_| {}).await else {
        eprintln!("Skipping {test} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-inline");
    let tenant_id = tenant.tenant_id().as_str();
    let oplog = Oplog::begin(&backend).await;

    let entries = patient_bundle(n_obs, "Inline", "MRN-INLINE");
    let count = entries.len();
    let Some(result) = process_transaction_or_skip(&backend, &tenant, entries, test).await else {
        return;
    };
    assert_eq!(result.entries.len(), count);
    let resources = located(&result);

    assert_eq!(ledger_count(&backend).await, 0, "no ledger");
    assert_eq!(marker_count(&backend, tenant_id).await, 0, "no marker");
    assert_bundle_searchable(&backend, &tenant, &resources, "Inline", "MRN-INLINE", n_obs).await;

    let own = count_docs(&backend, "search_index", doc! { "tenant_id": tenant_id }).await;
    let contained = count_docs(
        &backend,
        "search_index_contained",
        doc! { "tenant_id": tenant_id },
    )
    .await;
    assert!(own > 0 && contained > 0);

    if let Some(oplog) = &oplog {
        let db = backend.config().database_name.clone();
        let txns = oplog.committed(&backend).await;
        assert_eq!(txns.len(), 1, "one transaction: the Bundle's, no batches");
        let ops = bundle_txn(&txns, &db);
        assert_eq!(count_ops(ops, &db, "search_index", "i") as u64, own);
        assert_eq!(
            count_ops(ops, &db, "search_index_contained", "i") as u64,
            contained
        );
        assert_eq!(count_ops(ops, &db, "search_index_pending", "i"), 0);
        assert!(
            resource_inserts(ops, &db)
                .iter()
                .all(|inserted| !inserted.contains_key("search_rows_pending")),
            "no resource carries a marker"
        );
    }
}

/// Four entries are below the threshold of 5: the rows are written inside the
/// transaction, as before #1975.
#[tokio::test]
async fn a_bundle_below_the_threshold_writes_its_search_rows_inside_the_transaction() {
    assert_inline_bundle("def_below", Some(THRESHOLD), 2).await;
}

/// `Some(0)` turns the deferral off: even a 6-entry Bundle keeps today's
/// operations.
#[tokio::test]
async fn a_bundle_with_the_deferral_off_writes_its_search_rows_inside_the_transaction() {
    assert_inline_bundle("def_off", Some(0), 4).await;
}

// ---------------------------------------------------------------------------
// Above the threshold
// ---------------------------------------------------------------------------

/// The deferred path: the Bundle's transaction writes `resources`, history and
/// one ledger document and no search row, and no `missing_params` or
/// `missing_params_fp` on the resources it creates (#1975); each of the three
/// batches writes one type's rows and then, in one update statement per
/// resource, clears its marker and writes its `missing_params`; afterwards
/// everything is searchable.
#[tokio::test]
async fn a_deferred_bundle_commits_without_search_writes_and_is_searchable_after_the_response() {
    const NAME: &str = "a_deferred_bundle_commits_without_search_writes";
    let Some(backend) = deferred_backend("def_commit", "def-commit", Some(THRESHOLD), |_| {}).await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-commit");
    let tenant_id = tenant.tenant_id().as_str();
    let oplog = Oplog::begin(&backend).await;

    let entries = patient_bundle(4, "Deferred", "MRN-T2");
    assert_eq!(entries.len(), 6);
    let Some(result) = process_transaction_or_skip(&backend, &tenant, entries, NAME).await else {
        return;
    };
    let resources = located(&result);

    // The response is not sent before the rows are there.
    assert_eq!(ledger_count(&backend).await, 0, "the ledger is cleared");
    assert_eq!(marker_count(&backend, tenant_id).await, 0, "no marker left");
    assert_bundle_searchable(&backend, &tenant, &resources, "Deferred", "MRN-T2", 4).await;

    let patient_id = &resources[0].1;
    // The Patient has a family and no gender: `:missing=true` is answered by
    // its `missing_params`, `:missing=false` by its rows.
    assert_eq!(
        ids_missing(
            &backend,
            &tenant,
            "Patient",
            "gender",
            SearchParamType::Token,
            true
        )
        .await,
        vec![patient_id.clone()],
        "Patient?gender:missing=true"
    );
    assert_eq!(
        ids_missing(
            &backend,
            &tenant,
            "Patient",
            "family",
            SearchParamType::String,
            false
        )
        .await,
        vec![patient_id.clone()],
        "Patient?family:missing=false"
    );
    let medication_request = &resources[5];
    assert!(
        row_counts(
            &backend,
            tenant_id,
            &medication_request.0,
            &medication_request.1
        )
        .await
        .1 > 0,
        "the contained Medication has rows in search_index_contained"
    );

    // _include and _revinclude find the Bundle's references.
    let observations = backend
        .search(
            &tenant,
            &SearchQuery::new("Observation")
                .with_parameter(reference_param("subject", &format!("Patient/{patient_id}"))),
        )
        .await
        .unwrap()
        .resources
        .items;
    let forward = IncludeDirective {
        include_type: IncludeType::Include,
        source_type: "Observation".to_string(),
        search_param: "subject".to_string(),
        target_type: Some("Patient".to_string()),
        iterate: false,
    };
    let included = backend
        .resolve_includes(&tenant, &observations[..1], &[forward])
        .await
        .expect("_include");
    assert_eq!(included.len(), 1);
    assert_eq!(included[0].id(), patient_id);

    let reverse = IncludeDirective {
        include_type: IncludeType::Revinclude,
        source_type: "Observation".to_string(),
        search_param: "subject".to_string(),
        target_type: None,
        iterate: false,
    };
    let with_revinclude = backend
        .search(
            &tenant,
            &SearchQuery::new("Patient")
                .with_parameter(token_param("identifier", &format!("{MRN_SYSTEM}|MRN-T2")))
                .with_include(reverse),
        )
        .await
        .expect("_revinclude");
    assert_eq!(
        with_revinclude
            .included
            .iter()
            .filter(|r| r.resource_type() == "Observation")
            .count(),
        4,
        "_revinclude brings the four Observations"
    );

    // The transaction wrote no `missing_params`; the batches have by now.
    for (resource_type, id) in &resources {
        assert!(
            missing_params_of(&backend, tenant_id, resource_type, id)
                .await
                .is_some(),
            "{resource_type}/{id} has missing_params once its batch has run"
        );
    }

    let Some(oplog) = oplog else { return };
    let db = backend.config().database_name.clone();
    let txns = oplog.committed(&backend).await;
    let ops = bundle_txn(&txns, &db);
    assert_eq!(count_ops(ops, &db, "search_index", "i"), 0);
    assert_eq!(count_ops(ops, &db, "search_index_contained", "i"), 0);
    // No assertion on deletes here: a `delete_many` that matches no document
    // writes no oplog entry, with or without the skip, and these resources are
    // new. `deferred_updates_and_deletes_cut_before_indexing_...` proves the
    // skipped deletes: with the post-commit step cut, the rows of the updated
    // and the deleted Patient are still there until the repair.
    assert_eq!(
        count_ops(ops, &db, "search_index_pending", "i"),
        1,
        "one ledger document for six resources"
    );
    assert_eq!(count_ops(ops, &db, "resource_history", "i"), 6);
    let inserted = resource_inserts(ops, &db);
    assert_eq!(inserted.len(), 6);
    assert!(
        inserted
            .iter()
            .all(|resource| resource.get_str("search_rows_pending").is_ok()),
        "every resource of the Bundle is marked"
    );
    assert!(
        inserted.iter().all(|resource| {
            !resource.contains_key("missing_params") && !resource.contains_key("missing_params_fp")
        }),
        "a deferred create's metadata is written by its batch, not by the transaction"
    );

    // One batch transaction per type (Patient, Observation, MedicationRequest);
    // each writes its type's rows and then, in one update statement per
    // resource, clears the marker and rewrites `missing_params`: still one `u`
    // op per resource.
    assert_eq!(txns.len(), 4, "the Bundle plus three batches");
    let mut rows = 0;
    let mut cleared = 0;
    for batch in txns
        .iter()
        .filter(|candidate| count_ops(candidate, &db, "resources", "i") == 0)
    {
        assert_eq!(count_ops(batch, &db, "resource_history", "i"), 0);
        assert!(count_ops(batch, &db, "search_index", "i") > 0);
        rows += count_ops(batch, &db, "search_index", "i");
        cleared += count_ops(batch, &db, "resources", "u");
    }
    assert_eq!(cleared, 6, "the batches clear six markers");
    assert_eq!(
        rows as u64,
        count_docs(&backend, "search_index", doc! { "tenant_id": tenant_id }).await
    );
}

/// The rule is `entries >= N`: a Bundle of exactly 5 entries defers.
#[tokio::test]
async fn a_bundle_of_exactly_the_threshold_defers() {
    const NAME: &str = "a_bundle_of_exactly_the_threshold_defers";
    let Some(backend) = deferred_backend("def_exact", "def-exact", Some(THRESHOLD), |_| {}).await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-exact");
    let oplog = Oplog::begin(&backend).await;

    let entries = patient_bundle(3, "Exact", "MRN-EXACT");
    assert_eq!(entries.len(), THRESHOLD);
    let Some(result) = process_transaction_or_skip(&backend, &tenant, entries, NAME).await else {
        return;
    };
    assert_bundle_searchable(
        &backend,
        &tenant,
        &located(&result),
        "Exact",
        "MRN-EXACT",
        3,
    )
    .await;

    if let Some(oplog) = oplog {
        let db = backend.config().database_name.clone();
        let txns = oplog.committed(&backend).await;
        let ops = bundle_txn(&txns, &db);
        assert_eq!(count_ops(ops, &db, "search_index", "i"), 0);
        assert_eq!(count_ops(ops, &db, "search_index_pending", "i"), 1);
    }
}

/// The deferred rows are the rows the inline path writes: the same Bundle on an
/// inline backend and on a deferred one leaves equal rows for every entry, own
/// and contained, with ids and references normalized.
#[tokio::test]
async fn deferred_rows_match_inline_rows() {
    const NAME: &str = "deferred_rows_match_inline_rows";
    let Some(inline) =
        deferred_backend("def_twin_inline", "def-twin-inline", Some(0), |_| {}).await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let Some(deferred) = deferred_backend(
        "def_twin_deferred",
        "def-twin-deferred",
        Some(THRESHOLD),
        |_| {},
    )
    .await
    else {
        return;
    };
    let tenant_a = create_tenant("def-twin-a");
    let tenant_b = create_tenant("def-twin-b");

    let Some(inline_result) = process_transaction_or_skip(
        &inline,
        &tenant_a,
        patient_bundle(4, "Twin", "MRN-TWIN"),
        NAME,
    )
    .await
    else {
        return;
    };
    let Some(deferred_result) = process_transaction_or_skip(
        &deferred,
        &tenant_b,
        patient_bundle(4, "Twin", "MRN-TWIN"),
        NAME,
    )
    .await
    else {
        return;
    };
    assert_eq!(ledger_count(&deferred).await, 0);

    let inline_resources = located(&inline_result);
    let deferred_resources = located(&deferred_result);
    let inline_rows = normalized_fingerprints(&inline, "def-twin-a", &inline_resources).await;
    let deferred_rows = normalized_fingerprints(&deferred, "def-twin-b", &deferred_resources).await;
    assert_eq!(inline_rows.len(), 6);
    for (n, (a, b)) in inline_rows.iter().zip(&deferred_rows).enumerate() {
        assert!(!a.is_empty(), "entry {n} has rows");
        assert_eq!(a, b, "entry {n}: deferred rows equal inline rows");
    }
    assert!(
        inline_rows
            .last()
            .unwrap()
            .iter()
            .any(|row| row.starts_with("search_index_contained:")),
        "the MedicationRequest's contained rows are compared too"
    );

    // The same extraction gives both paths the same `missing_params` (#1984).
    for (n, ((inline_type, inline_id), (deferred_type, deferred_id))) in
        inline_resources.iter().zip(&deferred_resources).enumerate()
    {
        let inline_missing = missing_params_of(&inline, "def-twin-a", inline_type, inline_id).await;
        let deferred_missing =
            missing_params_of(&deferred, "def-twin-b", deferred_type, deferred_id).await;
        assert!(inline_missing.is_some(), "entry {n} has missing_params");
        assert_eq!(
            inline_missing, deferred_missing,
            "entry {n}: deferred missing_params equal inline missing_params"
        );
        // The transaction writes no stamp for a deferred create, so the batch
        // is the stamp's only writer (#1975).
        let inline_fp = missing_params_fp_of(&inline, "def-twin-a", inline_type, inline_id).await;
        let deferred_fp =
            missing_params_fp_of(&deferred, "def-twin-b", deferred_type, deferred_id).await;
        assert!(
            deferred_fp.is_some(),
            "entry {n}: the batch stamps missing_params_fp on a deferred create (#1975)"
        );
        assert_eq!(
            inline_fp, deferred_fp,
            "entry {n}: deferred missing_params_fp equals inline missing_params_fp"
        );
        if n == 0 {
            // The Patient has a family and no gender.
            let names = deferred_missing.unwrap();
            assert!(names.iter().any(|name| name == "gender"), "{names:?}");
            assert!(!names.iter().any(|name| name == "family"), "{names:?}");
        }
    }
}

/// The Bundle's transaction writes neither the rows nor the `missing_params` of
/// the resources it creates; its batch writes both (#1975, #1984). With the step
/// cut by a 1 ms deadline both are absent until the repair. A created resource
/// still carries the `search_rows_pending` marker, so `:missing=true` leaves it
/// out instead of listing it as missing every parameter (it would otherwise
/// find the Patient for `family` although it has a family), and `:missing=false`
/// finds nothing yet: the resource is not yet searchable either way, the
/// documented lag (README, Consistency). The repair writes the rows and the
/// `missing_params`, and all four answers are right.
#[tokio::test]
async fn a_deferred_bundle_leaves_its_creates_out_of_missing_until_its_batch_writes_metadata() {
    const NAME: &str = "a_deferred_bundle_leaves_its_creates_out_of_missing";
    let Some(backend) = deferred_backend(
        "def_missing_lag",
        "def-missing-lag",
        Some(THRESHOLD),
        |config| config.bundle_transaction_deadline = Some(Duration::from_millis(1)),
    )
    .await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    // `:missing=true` takes the `missing_params` route only once its index is
    // built; before that it reads rows, and this test would prove nothing.
    assert!(
        matches!(
            backend.wait_for_missing_index_build().await,
            Some(BuildOutcome::UpToDate | BuildOutcome::Built { .. })
        ),
        "idx_resources_missing_params is built"
    );
    let tenant = create_tenant("def-missing-lag");
    let tenant_id = tenant.tenant_id().as_str();

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        patient_bundle(4, "MissingLag", "MRN-MISSING-LAG"),
        NAME,
    )
    .await
    else {
        return;
    };
    let resources = located(&result);
    let patient_id = resources[0].1.clone();
    assert_eq!(ledger_count(&backend).await, 1, "the step was cut");
    assert_eq!(marker_count(&backend, tenant_id).await, 6);
    assert_no_rows(&backend, tenant_id, &resources).await;

    for (resource_type, id) in &resources {
        assert_eq!(
            missing_params_of(&backend, tenant_id, resource_type, id).await,
            None,
            "{resource_type}/{id} has no missing_params from the transaction"
        );
    }

    // Before the rows: with no metadata and no rows, the marked Patient is
    // left out of `:missing=true`, not listed as missing every parameter.
    let found = |name: &'static str, param_type: SearchParamType, missing: bool| {
        ids_missing(&backend, &tenant, "Patient", name, param_type, missing)
    };
    assert!(
        found("gender", SearchParamType::Token, true)
            .await
            .is_empty(),
        "Patient?gender:missing=true before the rows: the Patient is not searchable yet"
    );
    assert!(
        found("family", SearchParamType::String, true)
            .await
            .is_empty(),
        "Patient?family:missing=true before the rows must not list a Patient that has a family"
    );
    assert!(
        found("family", SearchParamType::String, false)
            .await
            .is_empty(),
        "Patient?family:missing=false reads rows, which the repair has yet to write"
    );

    let repair = same_db_backend(&backend, "def-missing-lag-repair")
        .await
        .unwrap();
    repair_until_clear(&repair).await;

    assert_eq!(marker_count(&backend, tenant_id).await, 0);
    assert_eq!(
        found("family", SearchParamType::String, false).await,
        vec![patient_id.clone()],
        "Patient?family:missing=false after the rows"
    );
    assert_eq!(
        found("gender", SearchParamType::Token, true).await,
        vec![patient_id.clone()],
        "Patient?gender:missing=true after the rows"
    );
    assert!(
        found("gender", SearchParamType::Token, false)
            .await
            .is_empty(),
        "Patient?gender:missing=false after the rows"
    );
    assert!(
        found("family", SearchParamType::String, true)
            .await
            .is_empty(),
        "Patient?family:missing=true after the rows"
    );
    for (resource_type, id) in &resources {
        assert!(
            missing_params_of(&backend, tenant_id, resource_type, id)
                .await
                .is_some(),
            "{resource_type}/{id}: the repair writes missing_params"
        );
    }
    let names = missing_params_of(&backend, tenant_id, "Patient", &patient_id)
        .await
        .unwrap();
    assert!(names.iter().any(|name| name == "gender"), "{names:?}");
    assert!(!names.iter().any(|name| name == "family"), "{names:?}");
}

/// A SearchParameter created by a deferred Bundle applies to the rows and to
/// the `missing_params` of the Patients created beside it: the cache is
/// reloaded after the commit and before the post-commit step, and the step
/// writes both from the committed registry. The transaction itself writes no
/// `missing_params` for a create (#1975); an extraction there would have used
/// the registry as it was, which knew nothing of the new parameter, and the
/// Patients that lack the value would not list it as missing and would match
/// neither `:missing=true` nor `:missing=false`.
///
/// There is no inline twin: an inline Bundle extracts its entries before the
/// reload too. A `$reindex` of the same Patients is the reference instead: it
/// extracts with the committed registry, so it must change nothing.
#[tokio::test]
async fn a_search_parameter_created_in_a_deferred_bundle_applies_to_its_missing_params() {
    use helios_persistence::search::ReindexTarget;

    const NAME: &str =
        "a_search_parameter_created_in_a_deferred_bundle_applies_to_its_missing_params";
    let Some(backend) =
        deferred_backend("def_sp_missing", "def-sp-missing", Some(THRESHOLD), |_| {}).await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-sp-missing");
    let tenant_id = tenant.tenant_id().as_str();

    let nickname_patient = json!({
        "resourceType": "Patient",
        "name": [{"family": "SpWith"}, {"use": "nickname", "given": ["Nick"]}],
    });
    let plain_patient = || {
        json!({
            "resourceType": "Patient",
            "name": [{"family": "SpWithout"}],
        })
    };
    let entries = vec![
        post(
            "SearchParameter",
            json!({
                "resourceType": "SearchParameter",
                "url": "http://example.org/fhir/SearchParameter/def-nickname",
                "name": "DefNickname",
                "status": "active",
                "code": "def-nickname",
                "base": ["Patient"],
                "type": "string",
                "expression": "Patient.name.where(use='nickname').given",
            }),
            &format!("urn:uuid:{}", uuid::Uuid::new_v4()),
        ),
        post(
            "Patient",
            nickname_patient,
            &format!("urn:uuid:{}", uuid::Uuid::new_v4()),
        ),
        post(
            "Patient",
            plain_patient(),
            &format!("urn:uuid:{}", uuid::Uuid::new_v4()),
        ),
        post(
            "Patient",
            plain_patient(),
            &format!("urn:uuid:{}", uuid::Uuid::new_v4()),
        ),
        post(
            "Patient",
            plain_patient(),
            &format!("urn:uuid:{}", uuid::Uuid::new_v4()),
        ),
    ];
    assert_eq!(entries.len(), THRESHOLD);
    let Some(result) = process_transaction_or_skip(&backend, &tenant, entries, NAME).await else {
        return;
    };
    let resources = located(&result);
    assert_eq!(ledger_count(&backend).await, 0);
    assert_eq!(marker_count(&backend, tenant_id).await, 0);
    let patients: Vec<String> = resources[1..].iter().map(|(_, id)| id.clone()).collect();
    let (with_nickname, without_nickname) = (&patients[0], &patients[1..]);

    // The Patients without a nickname list the new parameter as missing, the
    // one with a nickname does not.
    let listed = |names: &Option<Vec<String>>| {
        names
            .as_ref()
            .expect("the Patient has missing_params")
            .iter()
            .any(|name| name == "def-nickname")
    };
    assert!(
        !listed(&missing_params_of(&backend, tenant_id, "Patient", with_nickname).await),
        "the Patient with a nickname"
    );
    for id in without_nickname {
        assert!(
            listed(&missing_params_of(&backend, tenant_id, "Patient", id).await),
            "Patient/{id} lacks a nickname and lists def-nickname as missing"
        );
    }

    let mut expected_missing = without_nickname.to_vec();
    expected_missing.sort();
    assert_eq!(
        ids_missing(
            &backend,
            &tenant,
            "Patient",
            "def-nickname",
            SearchParamType::String,
            true
        )
        .await,
        expected_missing,
        "Patient?def-nickname:missing=true"
    );
    assert_eq!(
        ids_missing(
            &backend,
            &tenant,
            "Patient",
            "def-nickname",
            SearchParamType::String,
            false
        )
        .await,
        vec![with_nickname.clone()],
        "Patient?def-nickname:missing=false"
    );
    assert_eq!(
        search_ids(
            &backend,
            &tenant,
            SearchQuery::new("Patient").with_parameter(string_param("def-nickname", "Nick"))
        )
        .await,
        vec![with_nickname.clone()],
        "Patient?def-nickname=Nick"
    );

    // A $reindex of the same Patients extracts with the committed registry and
    // so rewrites nothing: rows and missing_params are already what it makes.
    let mut before = Vec::new();
    let mut stored = Vec::new();
    for id in &patients {
        before.push((
            row_fingerprints(&backend, tenant_id, "Patient", id).await,
            missing_params_of(&backend, tenant_id, "Patient", id).await,
        ));
        stored.push(
            backend
                .read(&tenant, "Patient", id)
                .await
                .unwrap()
                .expect("the Patient"),
        );
    }
    let outcomes = backend.write_search_entries_page(&tenant, &stored).await;
    assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    for (id, (rows, missing)) in patients.iter().zip(&before) {
        assert_eq!(
            &row_fingerprints(&backend, tenant_id, "Patient", id).await,
            rows,
            "Patient/{id}: a reindex leaves the deferred rows as they are"
        );
        assert_eq!(
            &missing_params_of(&backend, tenant_id, "Patient", id).await,
            missing,
            "Patient/{id}: a reindex leaves missing_params as the step wrote them"
        );
    }
}

/// A type with more resources than one batch holds is written in several
/// batches: 300 Observations are two (256 and 44), the Patient one. The oplog
/// shows the Bundle's transaction and exactly those three batch transactions.
#[tokio::test]
async fn a_deferred_bundle_indexes_a_type_in_several_batches() {
    const NAME: &str = "a_deferred_bundle_indexes_a_type_in_several_batches";
    let Some(backend) =
        deferred_backend("def_batches", "def-batches", Some(THRESHOLD), |_| {}).await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-batches");
    let tenant_id = tenant.tenant_id().as_str();
    let oplog = Oplog::begin(&backend).await;

    let urn = "urn:uuid:def-batches-patient";
    let mut entries = vec![post("Patient", patient_json("Batches", "MRN-BATCH"), urn)];
    for n in 0..300 {
        entries.push(post(
            "Observation",
            observation_json(urn, n),
            &format!("urn:uuid:def-batches-{n}"),
        ));
    }
    let Some(result) = process_transaction_or_skip(&backend, &tenant, entries, NAME).await else {
        return;
    };
    let resources = located(&result);
    let patient_id = &resources[0].1;

    let found = search_ids(
        &backend,
        &tenant,
        SearchQuery::new("Observation")
            .with_parameter(reference_param("subject", &format!("Patient/{patient_id}")))
            .with_count(500),
    )
    .await;
    assert_eq!(found.len(), 300, "every Observation is found by subject");
    assert_eq!(marker_count(&backend, tenant_id).await, 0);
    assert_eq!(ledger_count(&backend).await, 0);

    let Some(oplog) = oplog else { return };
    let db = backend.config().database_name.clone();
    let txns = oplog.committed(&backend).await;
    assert_eq!(
        txns.len(),
        4,
        "the Bundle, one Patient batch, two Observation batches"
    );
    let mut cleared: Vec<usize> = txns
        .iter()
        .filter(|ops| count_ops(ops, &db, "resources", "i") == 0)
        .map(|batch| count_ops(batch, &db, "resources", "u"))
        .collect();
    cleared.sort_unstable();
    assert_eq!(cleared, vec![1, 44, 256], "markers cleared per batch");

    // A typical Bundle is cut by its resource count alone (#2031): the rows of
    // an ordinary batch stay under the row budget, so the budget leaves the
    // batch boundaries as they were. The Observations are the weight of the
    // benchmark's average resource or more.
    let rows = batch_txns(&oplog, &backend).await;
    assert!(
        rows.iter().all(|(_, rows)| *rows < ROW_BUDGET),
        "no ordinary batch reaches the row budget: {rows:?}"
    );
}

// ---------------------------------------------------------------------------
// The row budget and a cache overflow (#2031)
// ---------------------------------------------------------------------------

/// The rows a batch transaction may reach before it takes no further resource
/// (`DEFERRED_INDEX_BATCH_ROWS`, which the test crate cannot read). The
/// resource that reaches it is the last one the transaction takes.
const ROW_BUDGET: usize = 5_000;

/// A Patient with `identifiers` identifiers `H<tag>-<k>`: about that many
/// search rows and a few dozen bytes of payload each.
fn heavy_patient(tag: &str, identifiers: usize) -> Value {
    let identifiers: Vec<Value> = (0..identifiers)
        .map(|k| json!({"system": MRN_SYSTEM, "value": format!("H{tag}-{k}")}))
        .collect();
    json!({
        "resourceType": "Patient",
        "identifier": identifiers,
        "name": [{"family": format!("Heavy{tag}")}],
    })
}

/// `n` POST entries of [`heavy_patient`]s, each of its own tag.
fn heavy_patients(n: usize, identifiers: usize) -> Vec<BundleEntry> {
    (0..n)
        .map(|k| {
            post(
                "Patient",
                heavy_patient(&k.to_string(), identifiers),
                &format!("urn:uuid:{}", uuid::Uuid::new_v4()),
            )
        })
        .collect()
}

/// The rows (own and contained) of a [`heavy_patient`] with `identifiers`
/// identifiers, measured on a twin tenant, so a test computes where the budget
/// cuts instead of hard-coding it.
async fn rows_of_heavy_patient(backend: &MongoBackend, identifiers: usize) -> usize {
    let twin = create_tenant("def-heavy-twin");
    let lone = backend
        .seed_create(
            &twin,
            "Patient",
            heavy_patient("twin", identifiers),
            FhirVersion::default(),
        )
        .await
        .expect("create the twin Patient");
    let (own, contained) =
        row_counts(backend, twin.tenant_id().as_str(), "Patient", lone.id()).await;
    (own + contained) as usize
}

/// `(resources cleared, search rows inserted)` of every post-commit batch
/// transaction committed since the oplog window opened, in commit order: the
/// transactions that insert no resource. A transaction that was aborted, or
/// that found nothing to write, is not in the oplog.
async fn batch_txns(oplog: &Oplog, backend: &MongoBackend) -> Vec<(usize, usize)> {
    let db = backend.config().database_name.clone();
    oplog
        .committed(backend)
        .await
        .iter()
        .filter(|ops| count_ops(ops, &db, "resources", "i") == 0)
        .map(|ops| {
            (
                count_ops(ops, &db, "resources", "u"),
                count_ops(ops, &db, "search_index", "i")
                    + count_ops(ops, &db, "search_index_contained", "i"),
            )
        })
        .collect()
}

/// The ids of the tenant's resources of `resource_type` that still carry the
/// marker.
async fn marked_ids(backend: &MongoBackend, tenant_id: &str, resource_type: &str) -> Vec<String> {
    let rows: Vec<Document> = raw_db(backend)
        .await
        .collection::<Document>("resources")
        .find(doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "search_rows_pending": { "$exists": true },
        })
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    sorted(
        rows.iter()
            .map(|row| row.get_str("id").unwrap().to_string())
            .collect(),
    )
}

/// Every resource of `stored` has exactly `per` rows and no marker, and the
/// ledger is gone.
async fn assert_every_patient_indexed(
    backend: &MongoBackend,
    tenant_id: &str,
    stored: &[(String, String)],
    per: usize,
) {
    assert_eq!(marker_count(backend, tenant_id).await, 0, "no marker");
    assert_eq!(ledger_count(backend).await, 0, "no ledger document");
    for (resource_type, id) in stored {
        assert_eq!(
            row_counts(backend, tenant_id, resource_type, id).await,
            (per as u64, 0),
            "{resource_type}/{id} has one row set"
        );
    }
}

/// The single ledger document.
async fn the_ledger_document(backend: &MongoBackend) -> Document {
    raw_db(backend)
        .await
        .collection::<Document>("search_index_pending")
        .find_one(doc! {})
        .await
        .unwrap()
        .expect("the ledger document is kept")
}

/// A transaction takes resources until their rows reach the budget, and the
/// resource that reaches it is the last: `ceil(budget / rows)` Patients of
/// `per` rows each. The Bundle's 2 * cut + 1 Patients are three batch
/// transactions of `cut`, `cut` and 1 resources. The oplog is the proof: each
/// committed batch holds its resources' rows, and without its last resource it
/// was under the budget. Before the fix they were one transaction of all of
/// them.
#[tokio::test]
async fn a_deferred_bundle_of_heavy_resources_is_indexed_in_row_budgeted_batches() {
    const NAME: &str = "a_deferred_bundle_of_heavy_resources_is_indexed_in_row_budgeted_batches";
    let Some(backend) = deferred_backend("def_rows", "def-rows", Some(THRESHOLD), |_| {}).await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-rows");
    let tenant_id = tenant.tenant_id().as_str();
    const IDENTIFIERS: usize = 1_200;
    let per = rows_of_heavy_patient(&backend, IDENTIFIERS).await;
    let cut = ROW_BUDGET.div_ceil(per);
    eprintln!("{NAME}: {per} rows per Patient; a batch takes {cut} of them");
    assert!(
        (2..40).contains(&cut),
        "{per} rows per Patient: the budget cuts after {cut}, which must be more than one and \
         well under the 256 of a full batch"
    );
    let oplog = Oplog::begin(&backend).await;

    let n = 2 * cut + 1;
    let Some(result) =
        process_transaction_or_skip(&backend, &tenant, heavy_patients(n, IDENTIFIERS), NAME).await
    else {
        return;
    };
    let stored = located(&result);
    assert_eq!(stored.len(), n);

    assert_every_patient_indexed(&backend, tenant_id, &stored, per).await;
    for k in [0, n - 1] {
        assert_eq!(
            search_ids(
                &backend,
                &tenant,
                SearchQuery::new("Patient")
                    .with_parameter(string_param("family", &format!("Heavy{k}")))
            )
            .await
            .len(),
            1,
            "Patient?family=Heavy{k} finds its Patient"
        );
    }

    let Some(oplog) = oplog else { return };
    let batches = batch_txns(&oplog, &backend).await;
    assert_eq!(
        batches
            .iter()
            .map(|(cleared, _)| *cleared)
            .collect::<Vec<_>>(),
        vec![cut, cut, 1],
        "three batch transactions: the budget cuts the {n} Patients after {cut}, {cut} and 1; \
         rows per batch: {batches:?}"
    );
    for (cleared, rows) in &batches {
        assert_eq!(*rows, cleared * per, "the batch holds its resources' rows");
        assert!(
            rows - per < ROW_BUDGET,
            "without its last resource a batch is under the budget: {rows} rows"
        );
    }
}

/// What a Bundle of six Patients of about 500 rows each ran through when the
/// batch's first `delete` (its first write) fails `times` times with
/// `error_code`.
struct SixPatients {
    backend: MongoBackend,
    tenant: TenantContext,
    stored: Vec<(String, String)>,
    per: usize,
    /// How often the failpoint fired.
    entered: i64,
    /// `(resources cleared, rows)` of each committed batch, when the oplog is
    /// readable.
    batches: Option<Vec<(usize, usize)>>,
}

/// Six Patients of about 500 rows are 3,000 rows, under the budget: without a
/// failure one batch transaction takes all six. The batch's first write, its
/// stale-row `delete`, is failed `times` times with `error_code`. (A deferred
/// POST-only Bundle sends no `delete` of its own, so the failpoint meets
/// batches only.)
async fn six_patients_through_a_failing_batch(
    test: &str,
    error_code: i32,
    times: i64,
) -> Option<SixPatients> {
    let app = format!("fp-{test}");
    let Some(backend) = deferred_backend(test, &app, Some(THRESHOLD), |_| {}).await else {
        eprintln!("Skipping {test} (requires Docker or HFS_TEST_MONGODB_URL)");
        return None;
    };
    let tenant = create_tenant(test);
    const IDENTIFIERS: usize = 500;
    let per = rows_of_heavy_patient(&backend, IDENTIFIERS).await;
    assert!(
        6 * per < ROW_BUDGET,
        "{per} rows per Patient: six of them must fit the budget"
    );
    let oplog = Oplog::begin(&backend).await;
    let fail_point = FailPoint::enable(
        &app,
        doc! { "failCommands": ["delete"], "errorCode": error_code },
        doc! { "times": times },
    )
    .await?;
    let result = backend
        .process_transaction(
            &tenant,
            heavy_patients(6, IDENTIFIERS),
            FhirVersion::default(),
        )
        .await;
    let entered = fail_point.off_and_count().await;
    if lacks_transactions(&result) {
        return None;
    }
    let result = result.expect("a committed Bundle is not failed by its post-commit step");
    let batches = match &oplog {
        Some(oplog) => Some(batch_txns(oplog, &backend).await),
        None => None,
    };
    Some(SixPatients {
        stored: located(&result),
        backend,
        tenant,
        per,
        entered,
        batches,
    })
}

fn cleared_per_batch(batches: &[(usize, usize)]) -> Vec<usize> {
    batches.iter().map(|(cleared, _)| *cleared).collect()
}

/// A batch whose transaction the server refuses as too large for the cache is
/// not tried again as it was: the retry takes half of the resources (a replay
/// of the same writes meets the same cache). Failed once, the six Patients are
/// two batches of three; every resource ends with one row set. Before the fix
/// the second attempt took all six again.
async fn assert_a_failed_batch_is_retried_smaller(test: &str, error_code: i32) {
    let Some(run) = six_patients_through_a_failing_batch(test, error_code, 1).await else {
        return;
    };
    let tenant_id = run.tenant.tenant_id().as_str();
    assert_eq!(run.entered, 1, "the failpoint fired once");
    assert_every_patient_indexed(&run.backend, tenant_id, &run.stored, run.per).await;
    let Some(batches) = run.batches else { return };
    assert_eq!(
        cleared_per_batch(&batches),
        vec![3, 3],
        "the retry took three of the six Patients, then the other three: {batches:?}"
    );
}

/// `TransactionTooLargeForCache` (388).
#[tokio::test]
async fn a_batch_too_large_for_the_cache_is_retried_smaller() {
    assert_a_failed_batch_is_retried_smaller("def_shrink_388", 388).await;
}

/// `TemporarilyUnavailable` (365), the code of a rollback for cache pressure
/// (`is_eviction_rollback`; mongod also words it as a labelled 112).
#[tokio::test]
async fn a_batch_rolled_back_for_cache_pressure_is_retried_smaller() {
    assert_a_failed_batch_is_retried_smaller("def_shrink_365", 365).await;
}

/// Failed twice the batch shrinks twice, 6, 3, 1: the six Patients end as six
/// transactions of one, and the whole chunk is indexed. The smaller size is
/// kept for the rest of the chunk.
#[tokio::test]
async fn a_batch_that_keeps_overflowing_the_cache_shrinks_to_one_resource() {
    let Some(run) = six_patients_through_a_failing_batch("def_shrink_two", 388, 2).await else {
        return;
    };
    let tenant_id = run.tenant.tenant_id().as_str();
    assert_eq!(run.entered, 2);
    assert_every_patient_indexed(&run.backend, tenant_id, &run.stored, run.per).await;
    let Some(batches) = run.batches else { return };
    assert_eq!(cleared_per_batch(&batches), vec![1; 6], "{batches:?}");
}

/// A failure that says nothing about the cache is tried again as it was: the
/// second attempt is the same six resources in one transaction. (The attempt
/// count of such a failure is pinned by
/// `interrupted_post_commit_indexing_is_repaired_at_startup`.)
#[tokio::test]
async fn a_batch_that_fails_for_another_reason_is_retried_at_the_same_size() {
    let Some(run) = six_patients_through_a_failing_batch("def_same_size", 2, 1).await else {
        return;
    };
    let tenant_id = run.tenant.tenant_id().as_str();
    assert_eq!(run.entered, 1);
    assert_every_patient_indexed(&run.backend, tenant_id, &run.stored, run.per).await;
    let Some(batches) = run.batches else { return };
    assert_eq!(
        cleared_per_batch(&batches),
        vec![6],
        "the retry takes the same six resources: {batches:?}"
    );
}

/// One resource of a chunk whose own rows overflow the cache, as the live step
/// (`via_repair` false) or the repair (true) meets it. Five Patients of about
/// 2,000 rows are a batch of three (6,000 rows reach the budget) and one of
/// two; a failpoint refuses the first two batch transactions as too large for
/// the cache: the first of three Patients, then the first of those on its own.
/// A resource that fails alone cannot be split (its stale-row delete, its row
/// insert and its marker clear are one transaction), so it is the one left:
/// the other four are indexed, one transaction each (the shrunken size is
/// kept), and the failure names it.
///
/// Three Observations follow the Patients in the Bundle, in a chunk of their
/// own. The live step stops at the failed chunk and leaves them (it keeps its
/// contract: the repair finishes later); the repair goes on past it.
///
/// Before the fix the first batch took the five Patients in one transaction,
/// which the failpoint refused, and five identical attempts later the whole
/// chunk was left.
async fn assert_one_resource_too_large_is_left_alone(test: &str, via_repair: bool) {
    let app = format!("fp-{test}");
    let Some(backend) = deferred_backend(test, &app, Some(THRESHOLD), |config| {
        if via_repair {
            // The live step starts no batch, and the ledger is the repair's.
            config.bundle_transaction_deadline = Some(Duration::from_millis(1));
        }
    })
    .await
    else {
        eprintln!("Skipping {test} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant(test);
    let tenant_id = tenant.tenant_id().as_str();
    const IDENTIFIERS: usize = 2_000;
    let per = rows_of_heavy_patient(&backend, IDENTIFIERS).await;
    assert!(
        2 * per < ROW_BUDGET && 3 * per >= ROW_BUDGET,
        "{per} rows per Patient: the budget must cut after three"
    );
    let mut entries = heavy_patients(5, IDENTIFIERS);
    for n in 0..3 {
        entries.push(post(
            "Observation",
            observation_json("Patient/def-big", n),
            &format!("urn:uuid:def-big-{n}"),
        ));
    }
    let oplog = Oplog::begin(&backend).await;

    let repair_app = format!("fp-{test}-repair");
    // The first failpoint is armed before the Bundle on the live path, whose
    // step is the one refused; after it, for the repair's own client, on the
    // repair path.
    let first_app = if via_repair { &repair_app } else { &app };
    let mut fail_point = None;
    if !via_repair {
        fail_point = FailPoint::enable(
            first_app,
            doc! { "failCommands": ["delete"], "errorCode": 388 },
            doc! { "times": 2 },
        )
        .await;
        if fail_point.is_none() {
            return;
        }
    }
    let result = backend
        .process_transaction(&tenant, entries, FhirVersion::default())
        .await;
    if lacks_transactions(&result) {
        if let Some(fail_point) = fail_point {
            fail_point.off().await;
        }
        return;
    }
    let result = result.expect("a committed Bundle is not failed by its post-commit step");
    let stored = located(&result);
    let patients: Vec<(String, String)> = stored[..5].to_vec();
    let observations: Vec<(String, String)> = stored[5..].to_vec();
    assert_eq!(patients[0].0, "Patient");
    assert_eq!(observations[0].0, "Observation");

    let repair = same_db_backend(&backend, &repair_app).await.unwrap();
    if via_repair {
        assert_eq!(marker_count(&backend, tenant_id).await, 8);
        fail_point = FailPoint::enable(
            first_app,
            doc! { "failCommands": ["delete"], "errorCode": 388 },
            doc! { "times": 2 },
        )
        .await;
        if fail_point.is_none() {
            return;
        }
        let report = repair
            .repair_deferred_search_index(Duration::ZERO, 10)
            .await
            .unwrap();
        let entered = fail_point.take().unwrap().off_and_count().await;
        assert_eq!(entered, 2, "the first batch, then its first resource alone");
        // The repair goes on past the chunk with the resource that does not fit.
        assert_eq!(
            (
                report.examined,
                report.reindexed,
                report.cleared,
                report.failed,
                report.remaining
            ),
            (1, 7, 0, 1, 1),
            "{report:?}"
        );
        assert_eq!(marker_count(&backend, tenant_id).await, 1);
    } else {
        let entered = fail_point.take().unwrap().off_and_count().await;
        assert_eq!(entered, 2, "the first batch, then its first resource alone");
        // The live step stops at the chunk that failed: the Observations stay.
        assert_eq!(marker_count(&backend, tenant_id).await, 4);
        assert_eq!(ledger_count(&backend).await, 1);
        for observation in &observations {
            assert_eq!(
                row_counts(&backend, tenant_id, &observation.0, &observation.1).await,
                (0, 0),
                "the live step left the next chunk to the repair"
            );
        }
    }

    // Exactly one Patient is left, with no rows; the other four have theirs.
    let left = marked_ids(&backend, tenant_id, "Patient").await;
    assert_eq!(left.len(), 1, "one Patient does not fit: {left:?}");
    let big = ("Patient".to_string(), left[0].clone());
    assert_eq!(
        row_counts(&backend, tenant_id, &big.0, &big.1).await,
        (0, 0)
    );
    for patient in patients.iter().filter(|patient| **patient != big) {
        assert_eq!(
            row_counts(&backend, tenant_id, &patient.0, &patient.1).await,
            (per as u64, 0),
            "{}/{} is indexed",
            patient.0,
            patient.1
        );
    }
    if let Some(oplog) = &oplog {
        let batches = batch_txns(oplog, &backend).await;
        let patient_batches: Vec<_> = batches.iter().filter(|(_, rows)| *rows == per).collect();
        assert_eq!(
            patient_batches.len(),
            4,
            "the other four Patients are one transaction each: {batches:?}"
        );
    }

    // The repair writes the failure on the ledger document and names the
    // resource. The live step only logs it, so the live path runs the repair
    // once more, with one failure left in the failpoint: it meets the Patient
    // alone, and the Observations are done with the repair's pass.
    if !via_repair {
        let fail_point = FailPoint::enable(
            &repair_app,
            doc! { "failCommands": ["delete"], "errorCode": 388 },
            doc! { "times": 1 },
        )
        .await
        .expect("the failpoint was available a moment ago");
        let report = repair
            .repair_deferred_search_index(Duration::ZERO, 10)
            .await
            .unwrap();
        let entered = fail_point.off_and_count().await;
        assert_eq!(
            entered, 1,
            "a lone resource that overflows the cache is not tried again as it was"
        );
        assert_eq!(
            (
                report.examined,
                report.reindexed,
                report.cleared,
                report.failed,
                report.remaining
            ),
            (1, 3, 0, 1, 1),
            "the repair indexes the Observations the live step left: {report:?}"
        );
    }
    let ledger = the_ledger_document(&backend).await;
    assert_eq!(ledger.get_i32("attempts").unwrap(), 1);
    let last_error = ledger.get_str("last_error").unwrap();
    assert!(
        last_error.contains(&format!("{}/{}", big.0, big.1))
            && last_error.contains(&format!("{per} rows"))
            && last_error.contains("too large for one transaction"),
        "the ledger names the resource and its rows: {last_error}"
    );
    assert!(
        ledger.get_datetime("not_before").unwrap() > ledger.get_datetime("created_at").unwrap(),
        "the chunk waits another minimum age"
    );
    assert_eq!(marker_count(&backend, tenant_id).await, 1);
    for observation in &observations {
        assert!(
            row_counts(&backend, tenant_id, &observation.0, &observation.1)
                .await
                .0
                > 0,
            "the Observations are indexed"
        );
    }

    // Nothing is lost for good: with the cache clear, the next pass writes it.
    let report = repair_until_clear(&repair).await;
    assert_eq!((report.cleared, report.failed), (1, 0));
    assert_every_patient_indexed(&backend, tenant_id, &patients, per).await;
}

#[tokio::test]
async fn one_resource_too_large_for_one_transaction_is_left_alone_by_the_live_step() {
    assert_one_resource_too_large_is_left_alone("def_big_live", false).await;
}

#[tokio::test]
async fn one_resource_too_large_for_one_transaction_is_left_alone_by_the_repair() {
    assert_one_resource_too_large_is_left_alone("def_big_repair", true).await;
}

/// A deferred Bundle whose first chunk is ONE resource: an ordinary Patient of
/// about 400 rows, then four Observations in the next chunk. The batch's first
/// `fail_command` is failed `times` times with `error_code` on the live step.
struct LonePatient {
    backend: MongoBackend,
    tenant: TenantContext,
    patient: (String, String),
    observations: Vec<(String, String)>,
    per: usize,
    /// How often the failpoint fired.
    entered: i64,
    /// `(resources cleared, rows)` of each committed batch, when the oplog is
    /// readable.
    batches: Option<Vec<(usize, usize)>>,
    repair_app: String,
}

/// Run a [`LonePatient`] Bundle with `fail_command` failed `times` times with
/// `error_code`. A deferred POST-only Bundle sends no `delete` of its own, so a
/// `delete` failpoint meets batches only; a `find` one may meet the Bundle's
/// own reads first, which the caller's assertions would show.
async fn lone_patient_through_a_failing_batch(
    test: &str,
    fail_command: &str,
    error_code: i32,
    times: i64,
) -> Option<LonePatient> {
    let app = format!("fp-{test}");
    let Some(backend) = deferred_backend(test, &app, Some(THRESHOLD), |_| {}).await else {
        eprintln!("Skipping {test} (requires Docker or HFS_TEST_MONGODB_URL)");
        return None;
    };
    let tenant = create_tenant(test);
    const IDENTIFIERS: usize = 400;
    let per = rows_of_heavy_patient(&backend, IDENTIFIERS).await;
    assert!(per < ROW_BUDGET, "{per} rows: an ordinary resource");
    let mut entries = vec![post(
        "Patient",
        heavy_patient("lone", IDENTIFIERS),
        "urn:uuid:def-lone-patient",
    )];
    for n in 0..4 {
        entries.push(post(
            "Observation",
            observation_json("Patient/def-lone", n),
            &format!("urn:uuid:def-lone-{n}"),
        ));
    }
    let oplog = Oplog::begin(&backend).await;
    let fail_point = FailPoint::enable(
        &app,
        doc! { "failCommands": [fail_command], "errorCode": error_code },
        doc! { "times": times },
    )
    .await?;
    let result = backend
        .process_transaction(&tenant, entries, FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if lacks_transactions(&result) {
        return None;
    }
    let result = result.expect("a committed Bundle is not failed by its post-commit step");
    let stored = located(&result);
    let batches = match &oplog {
        Some(oplog) => Some(batch_txns(oplog, &backend).await),
        None => None,
    };
    Some(LonePatient {
        patient: stored[0].clone(),
        observations: stored[1..].to_vec(),
        repair_app: format!("{app}-repair"),
        backend,
        tenant,
        per,
        entered,
        batches,
    })
}

/// One repair pass, by a backend of its own, with the batch's `delete` failed
/// `times` times with `error_code`. Returns the backend (for later passes), the
/// report and how often the failpoint fired.
async fn repair_with_failing_batch(
    run: &LonePatient,
    error_code: i32,
    times: i64,
) -> Option<(
    MongoBackend,
    helios_persistence::backends::mongodb::DeferredIndexRepairReport,
    i64,
)> {
    let repair = same_db_backend(&run.backend, &run.repair_app)
        .await
        .unwrap();
    let fail_point = FailPoint::enable(
        &run.repair_app,
        doc! { "failCommands": ["delete"], "errorCode": error_code },
        doc! { "times": times },
    )
    .await?;
    let report = repair
        .repair_deferred_search_index(Duration::ZERO, 10)
        .await
        .unwrap();
    let entered = fail_point.off_and_count().await;
    Some((repair, report, entered))
}

/// The Patient and every Observation are indexed, nothing is marked and there
/// is no ledger document.
async fn assert_lone_patient_indexed(run: &LonePatient) {
    let tenant_id = run.tenant.tenant_id().as_str();
    assert_eq!(marker_count(&run.backend, tenant_id).await, 0, "no marker");
    assert_eq!(ledger_count(&run.backend).await, 0, "no ledger document");
    assert_eq!(
        row_counts(&run.backend, tenant_id, &run.patient.0, &run.patient.1).await,
        (run.per as u64, 0),
        "the Patient has one row set"
    );
    for observation in &run.observations {
        assert!(
            row_counts(&run.backend, tenant_id, &observation.0, &observation.1)
                .await
                .0
                > 0,
            "{}/{} is indexed",
            observation.0,
            observation.1
        );
    }
}

/// The Patient and the four Observations are all still marked, with no rows,
/// and the ledger document is kept.
async fn assert_lone_patient_left_to_the_repair(run: &LonePatient) {
    let tenant_id = run.tenant.tenant_id().as_str();
    assert_eq!(marker_count(&run.backend, tenant_id).await, 5);
    assert_eq!(ledger_count(&run.backend).await, 1);
    for (resource_type, id) in std::iter::once(&run.patient).chain(&run.observations) {
        assert_eq!(
            row_counts(&run.backend, tenant_id, resource_type, id).await,
            (0, 0),
            "{resource_type}/{id} has no rows yet"
        );
    }
}

/// A chunk of ONE resource has nothing to shrink, and a rollback for cache
/// pressure (365) says something about the cache's load at that moment, not
/// about the resource: an ordinary Patient hit once by it is run again at the
/// same size, like any other failure, and the live step indexes it. Before the
/// follow-up of #2031 it was refused at once, written off as too large and the
/// step stopped at its chunk.
#[tokio::test]
async fn a_lone_resource_rolled_back_once_for_cache_pressure_is_retried_at_the_same_size() {
    let Some(run) = lone_patient_through_a_failing_batch("def_lone_once", "delete", 365, 1).await
    else {
        return;
    };
    assert_eq!(run.entered, 1, "the failpoint fired once");
    assert_lone_patient_indexed(&run).await;
    if let Some(batches) = &run.batches {
        assert_eq!(
            batches.first(),
            Some(&(1, run.per)),
            "the Patient is a batch of one, committed by the retry: {batches:?}"
        );
    }
    // A step that needed a retry still completed: it left nothing to the repair.
    let step = run.backend.deferred_index_step_totals();
    assert_eq!((step.steps, step.incomplete), (1, 0), "{step:?}");
    assert!(step.rows > run.per as u64, "{step:?}");
}

/// The same lone resource rolled back for cache pressure on every attempt: it
/// is tried five times (`DEFERRED_INDEX_BATCH_ATTEMPTS`), then left marked, and
/// the live step stops at its chunk. The repair, with the same refusal on its
/// five attempts, indexes the Observations the step left and keeps the ledger
/// document, whose `last_error` says what happened: a cache-pressure rollback of
/// a transaction of its own, not that the resource is too large.
#[tokio::test]
async fn a_lone_resource_rolled_back_for_cache_pressure_every_time_is_left_after_five_attempts() {
    let Some(run) =
        lone_patient_through_a_failing_batch("def_lone_always", "delete", 365, 100).await
    else {
        return;
    };
    assert_eq!(
        run.entered, 5,
        "five attempts at the same size, then the step stops at the chunk"
    );
    assert_lone_patient_left_to_the_repair(&run).await;
    // The step ended by a failure, not the deadline, and wrote no row.
    let step = run.backend.deferred_index_step_totals();
    assert_eq!(
        (step.steps, step.rows, step.incomplete),
        (1, 0, 1),
        "{step:?}"
    );

    let Some((repair, report, entered)) = repair_with_failing_batch(&run, 365, 5).await else {
        return;
    };
    assert_eq!(entered, 5, "the repair also tries the Patient five times");
    assert_eq!(
        (
            report.examined,
            report.reindexed,
            report.cleared,
            report.failed,
            report.remaining
        ),
        (1, 4, 0, 1, 1),
        "the Observations are written, the Patient is left: {report:?}"
    );
    let ledger = the_ledger_document(&run.backend).await;
    let last_error = ledger.get_str("last_error").unwrap();
    assert!(
        last_error.starts_with(&format!(
            "{}/{} with {} rows",
            run.patient.0, run.patient.1, run.per
        )) && last_error.contains("rolled back for cache pressure")
            && !last_error.contains("too large"),
        "the ledger names the resource and the cache pressure, and does not call it too large: \
         {last_error}"
    );

    // Nothing is lost: once the cache is clear the next pass writes it.
    let report = repair_until_clear(&repair).await;
    assert_eq!((report.cleared, report.failed), (1, 0));
    assert_lone_patient_indexed(&run).await;
}

/// `TransactionTooLargeForCache` (388) on a lone resource is different: the
/// same writes meet the same cache, so it is refused after ONE attempt, by the
/// step and by the repair alike, and the ledger says it is too large for one
/// transaction.
#[tokio::test]
async fn a_lone_resource_refused_as_too_large_for_the_cache_is_tried_once() {
    let Some(run) = lone_patient_through_a_failing_batch("def_lone_388", "delete", 388, 100).await
    else {
        return;
    };
    assert_eq!(
        run.entered, 1,
        "one attempt, then the step stops at the chunk"
    );
    assert_lone_patient_left_to_the_repair(&run).await;

    let Some((repair, report, entered)) = repair_with_failing_batch(&run, 388, 100).await else {
        return;
    };
    // The persistent failpoint also refuses the Observations' batch, in turn:
    // what matters here is the Patient's one attempt, the first of the pass.
    assert!(entered >= 1, "{entered}");
    assert_eq!((report.examined, report.cleared, report.failed), (1, 0, 1));
    let ledger = the_ledger_document(&run.backend).await;
    let last_error = ledger.get_str("last_error").unwrap();
    assert!(
        last_error.starts_with(&format!(
            "{}/{} with {} rows is too large for one transaction",
            run.patient.0, run.patient.1, run.per
        )) && !last_error.contains("cache pressure"),
        "{last_error}"
    );
    let report = repair_until_clear(&repair).await;
    assert_eq!((report.cleared, report.failed), (1, 0));
    assert_lone_patient_indexed(&run).await;
}

/// A rollback for cache pressure before the batch has read its resources (the
/// `find` of its first read) leaves nothing held and nothing to shrink: it is
/// run again at the same size, and the chunk is indexed by the live step.
/// Before the follow-up of #2031 it ended the chunk with no retry and the step
/// left the whole Bundle to the repair.
#[tokio::test]
async fn a_cache_rollback_before_the_batch_has_read_its_resources_is_retried() {
    let Some(run) = lone_patient_through_a_failing_batch("def_lone_find", "find", 365, 1).await
    else {
        return;
    };
    assert_eq!(run.entered, 1, "the failpoint fired once");
    assert_lone_patient_indexed(&run).await;
}

// ---------------------------------------------------------------------------
// Interruption, repair, idempotence
// ---------------------------------------------------------------------------

/// Every post-commit batch fails (an `update` failpoint; a POST-only Bundle
/// sends no `update` of its own), so the Bundle commits with its ledger and its
/// markers and no rows. A restarted server's repair, which honours its minimum
/// age, then writes the rows and clears the ledger.
#[tokio::test]
async fn interrupted_post_commit_indexing_is_repaired_at_startup() {
    const NAME: &str = "interrupted_post_commit_indexing_is_repaired_at_startup";
    let app = "fp-def-startup";
    let Some(backend) = deferred_backend("def_startup", app, Some(THRESHOLD), |_| {}).await else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-startup");
    let tenant_id = tenant.tenant_id().as_str();
    record_missing_fingerprints(&backend).await;
    let Some(fail_point) = FailPoint::enable(
        app,
        doc! { "failCommands": ["update"], "errorCode": 2 },
        doc! { "times": 100 },
    )
    .await
    else {
        return;
    };

    let result = backend
        .process_transaction(
            &tenant,
            patient_bundle(4, "Startup", "MRN-START"),
            FhirVersion::default(),
        )
        .await;
    let entered = fail_point.off_and_count().await;
    if lacks_transactions(&result) {
        return;
    }
    let result = result.expect("a committed Bundle is not failed by its post-commit step");
    let resources = located(&result);
    assert_eq!(entered, 5, "the first batch is tried five times, then left");

    assert_eq!(ledger_count(&backend).await, 1);
    assert_eq!(marker_count(&backend, tenant_id).await, 6);
    assert_no_rows(&backend, tenant_id, &resources).await;
    assert!(
        patients_by_mrn(&backend, &tenant, "MRN-START")
            .await
            .is_empty()
    );

    // The ledger document as the transaction wrote it.
    let ledger: Document = raw_db(&backend)
        .await
        .collection::<Document>("search_index_pending")
        .find_one(doc! {})
        .await
        .unwrap()
        .expect("the ledger document");
    assert_eq!(ledger.get_str("tenant_id").unwrap(), tenant_id);
    assert!(ledger.get_str("bundle_id").is_ok());
    assert_eq!(ledger.get_i32("chunk").unwrap(), 0);
    assert_eq!(ledger.get_i32("chunks").unwrap(), 1);
    assert_eq!(ledger.get_i64("entries").unwrap(), 6);
    assert_eq!(ledger.get_i32("attempts").unwrap(), 0);
    assert_eq!(ledger.get_array("refs").unwrap().len(), 6);
    assert!(ledger.get_datetime("not_before").is_ok());

    let Some(restarted) = same_db_backend(&backend, "def-startup-restarted").await else {
        return;
    };
    let young = restarted
        .repair_deferred_search_index(Duration::from_secs(3600), 10)
        .await
        .unwrap();
    assert_eq!(
        young.examined, 0,
        "the chunk is younger than the minimum age"
    );
    assert_eq!(young.remaining, 1);
    assert_eq!(
        restarted
            .count_deferred_search_index_chunks()
            .await
            .unwrap(),
        1
    );

    let report = restarted
        .repair_deferred_search_index(Duration::ZERO, 10)
        .await
        .unwrap();
    assert_eq!(report.examined, 1);
    assert_eq!(report.resources, 6);
    assert_eq!(report.reindexed, 6);
    assert_eq!(report.cleared, 1);
    assert_eq!(report.failed, 0);
    assert_eq!(report.remaining, 0);
    assert!(report.rows > 0);

    assert_eq!(marker_count(&backend, tenant_id).await, 0);
    assert_bundle_searchable(&backend, &tenant, &resources, "Startup", "MRN-START", 4).await;
}

/// The request is dropped while a batch is blocked inside the server (the client
/// went away): the half-done batch is not visible, and the repair finishes the
/// Bundle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropping_the_request_during_post_commit_indexing_is_repaired() {
    const NAME: &str = "dropping_the_request_during_post_commit_indexing_is_repaired";
    let app = "fp-def-drop";
    let Some(backend) = deferred_backend("def_drop", app, Some(THRESHOLD), |_| {}).await else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let backend = Arc::new(backend);
    let tenant = create_tenant("def-drop");
    let tenant_id = tenant.tenant_id().as_str();
    record_missing_fingerprints(&backend).await;
    let Some(fail_point) = FailPoint::enable(
        app,
        doc! { "failCommands": ["update"], "blockConnection": true, "blockTimeMS": 3000_i64 },
        doc! { "times": 1 },
    )
    .await
    else {
        return;
    };

    let task = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move {
            backend
                .process_transaction(
                    &create_tenant("def-drop"),
                    patient_bundle(4, "Dropped", "MRN-DROP"),
                    FhirVersion::default(),
                )
                .await
        })
    };

    // The Bundle has committed (its ledger is there) and its first batch is
    // blocked in the server.
    let waited = Instant::now();
    while ledger_count(&backend).await == 0 {
        assert!(
            waited.elapsed() < Duration::from_secs(10),
            "the Bundle never committed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    fail_point.wait_until_entered(1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !task.is_finished(),
        "the request is inside its blocked batch"
    );
    task.abort();
    let _ = task.await;

    let resources = stored_refs(&backend, tenant_id).await;
    assert_eq!(resources.len(), 6);
    assert_no_rows(&backend, tenant_id, &resources).await;
    assert_eq!(ledger_count(&backend).await, 1);

    // Past the block (and the abort of the dropped transaction behind it).
    tokio::time::sleep(Duration::from_millis(3500)).await;
    fail_point.off().await;
    let repair = same_db_backend(&backend, "def-drop-repair").await.unwrap();
    let report = repair_until_clear(&repair).await;
    assert_eq!(report.cleared, 1);

    assert_eq!(marker_count(&backend, tenant_id).await, 0);
    for (resource_type, id) in &resources {
        assert!(
            row_counts(&backend, tenant_id, resource_type, id).await.0 > 0,
            "{resource_type}/{id} is indexed"
        );
    }
    assert_eq!(
        patients_by_mrn(&backend, &tenant, "MRN-DROP").await.len(),
        1
    );
}

/// With a 1 ms `bundle_transaction_deadline` the post-commit step starts no
/// batch: the Bundle is answered and the ledger is left to the repair.
#[tokio::test]
async fn post_commit_indexing_cut_by_the_deadline_is_left_to_the_repair() {
    const NAME: &str = "post_commit_indexing_cut_by_the_deadline_is_left_to_the_repair";
    let Some(backend) = deferred_backend("def_deadline", "def-deadline", Some(THRESHOLD), |c| {
        c.bundle_transaction_deadline = Some(Duration::from_millis(1));
    })
    .await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-deadline");
    let tenant_id = tenant.tenant_id().as_str();

    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        patient_bundle(4, "Deadline", "MRN-DEADLINE"),
        NAME,
    )
    .await
    else {
        return;
    };
    let resources = located(&result);
    assert_eq!(ledger_count(&backend).await, 1);
    assert_eq!(marker_count(&backend, tenant_id).await, 6);
    assert_no_rows(&backend, tenant_id, &resources).await;

    let repair = same_db_backend(&backend, "def-deadline-repair")
        .await
        .unwrap();
    let report = repair
        .repair_deferred_search_index(Duration::ZERO, 10)
        .await
        .unwrap();
    assert_eq!(
        (
            report.examined,
            report.reindexed,
            report.cleared,
            report.failed,
            report.remaining
        ),
        (1, 6, 1, 0, 0)
    );
    assert_bundle_searchable(&backend, &tenant, &resources, "Deadline", "MRN-DEADLINE", 4).await;
}

/// Plants one ledger document naming `refs`, due now.
async fn plant_chunk(
    db: &mongodb::Database,
    tenant_id: &str,
    bundle_id: &str,
    chunk: i32,
    chunks: i32,
    refs: &[(String, String)],
) {
    let now = mongodb::bson::DateTime::now();
    db.collection::<Document>("search_index_pending")
        .insert_one(doc! {
            "_id": ObjectId::new(),
            "tenant_id": tenant_id,
            "bundle_id": bundle_id,
            "chunk": chunk,
            "chunks": chunks,
            "entries": refs.len() as i64,
            "created_at": now,
            "not_before": now,
            "attempts": 0_i32,
            "refs": refs
                .iter()
                .map(|(resource_type, id)| format!("{resource_type}/{id}"))
                .collect::<Vec<_>>(),
        })
        .await
        .unwrap();
}

/// Plants the state a deferred Bundle leaves: `search_rows_pending` on each
/// resource and one ledger document naming them all.
async fn replant_ledger(
    backend: &MongoBackend,
    tenant_id: &str,
    resources: &[(String, String)],
    stamp_markers: bool,
) {
    let db = raw_db(backend).await;
    if stamp_markers {
        db.collection::<Document>("resources")
            .update_many(
                doc! { "tenant_id": tenant_id },
                doc! { "$set": { "search_rows_pending": "replay" } },
            )
            .await
            .unwrap();
    }
    plant_chunk(&db, tenant_id, "replay", 0, 1, resources).await;
}

/// Running the rewrite again is a no-op or a faithful redo: with the markers and
/// a ledger document planted for an already indexed Bundle the repair leaves
/// exactly one row set per resource, and a ledger document whose resources carry
/// no marker is cleared without touching a row.
#[tokio::test]
async fn repair_and_post_commit_indexing_are_idempotent() {
    const NAME: &str = "repair_and_post_commit_indexing_are_idempotent";
    let Some(backend) = deferred_backend("def_idem", "def-idem", Some(THRESHOLD), |_| {}).await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-idem");
    let tenant_id = tenant.tenant_id().as_str();
    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        patient_bundle(4, "Idem", "MRN-IDEM"),
        NAME,
    )
    .await
    else {
        return;
    };
    let resources = located(&result);
    let snapshot = normalized_fingerprints(&backend, tenant_id, &resources).await;
    assert!(snapshot.iter().all(|rows| !rows.is_empty()));

    // 1. Markers and a ledger document again: the rows are rewritten, once.
    replant_ledger(&backend, tenant_id, &resources, true).await;
    let report = backend
        .repair_deferred_search_index(Duration::ZERO, 10)
        .await
        .unwrap();
    assert_eq!(
        (report.examined, report.reindexed, report.cleared),
        (1, 6, 1)
    );
    assert_eq!(
        normalized_fingerprints(&backend, tenant_id, &resources).await,
        snapshot,
        "exactly one row set per resource"
    );
    assert_eq!(marker_count(&backend, tenant_id).await, 0);

    // 2. Nothing left to do.
    let again = backend
        .repair_deferred_search_index(Duration::ZERO, 10)
        .await
        .unwrap();
    assert_eq!((again.examined, again.remaining), (0, 0));

    // 3. A ledger document with no marker behind it is cleared and rewrites nothing.
    replant_ledger(&backend, tenant_id, &resources, false).await;
    let report = backend
        .repair_deferred_search_index(Duration::ZERO, 10)
        .await
        .unwrap();
    assert_eq!(
        (
            report.examined,
            report.reindexed,
            report.rows,
            report.cleared
        ),
        (1, 0, 0, 1)
    );
    assert_eq!(
        normalized_fingerprints(&backend, tenant_id, &resources).await,
        snapshot
    );
}

/// A repair that cannot write a chunk keeps it: the failure is recorded on the
/// document, which waits another minimum age, and a later pass finishes it.
#[tokio::test]
async fn a_failed_repair_keeps_the_chunk_and_records_the_failure() {
    const NAME: &str = "a_failed_repair_keeps_the_chunk_and_records_the_failure";
    let Some(backend) =
        deferred_backend("def_repair_fail", "def-repair-fail", Some(THRESHOLD), |c| {
            c.bundle_transaction_deadline = Some(Duration::from_millis(1));
        })
        .await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-repair-fail");
    let tenant_id = tenant.tenant_id().as_str();
    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        patient_bundle(4, "Failing", "MRN-FAIL"),
        NAME,
    )
    .await
    else {
        return;
    };
    let resources = located(&result);
    assert_eq!(ledger_count(&backend).await, 1);

    let app = "fp-def-repair-fail";
    let Some(repair) = same_db_backend(&backend, app).await else {
        return;
    };
    // The batch's row inserts fail. (An `update` failpoint would also fail the
    // `update` that records the failure on the ledger document.)
    let Some(fail_point) = FailPoint::enable(
        app,
        doc! { "failCommands": ["insert"], "errorCode": 2 },
        doc! { "times": 100 },
    )
    .await
    else {
        return;
    };
    let failed = repair
        .repair_deferred_search_index(Duration::ZERO, 10)
        .await
        .unwrap();
    fail_point.off().await;
    assert_eq!(
        (
            failed.examined,
            failed.cleared,
            failed.failed,
            failed.remaining
        ),
        (1, 0, 1, 1)
    );
    assert_eq!(marker_count(&backend, tenant_id).await, 6);

    let ledger: Document = raw_db(&backend)
        .await
        .collection::<Document>("search_index_pending")
        .find_one(doc! {})
        .await
        .unwrap()
        .expect("the chunk is kept");
    assert_eq!(ledger.get_i32("attempts").unwrap(), 1);
    assert!(!ledger.get_str("last_error").unwrap().is_empty());
    assert!(
        ledger.get_datetime("not_before").unwrap() > ledger.get_datetime("created_at").unwrap(),
        "the chunk waits another minimum age"
    );
    // Not yet due again for a long minimum age.
    let waiting = repair
        .repair_deferred_search_index(Duration::from_secs(3600), 10)
        .await
        .unwrap();
    assert_eq!((waiting.examined, waiting.remaining), (0, 1));

    let report = repair_until_clear(&repair).await;
    assert_eq!((report.cleared, report.failed), (1, 0));
    assert_bundle_searchable(&backend, &tenant, &resources, "Failing", "MRN-FAIL", 4).await;
}

/// A repair works through every batch of a ledger document it claimed: one
/// resource the repair cannot read (its `data` is a string) fails its own batch
/// only. The other batches, including the other type in the same document, are
/// written; the document with the poisoned resource is kept, with the failure
/// recorded, while the two healthy documents are cleared.
#[tokio::test]
async fn a_repair_finishes_every_healthy_batch_and_keeps_a_chunk_with_a_poisoned_one() {
    const NAME: &str =
        "a_repair_finishes_every_healthy_batch_and_keeps_a_chunk_with_a_poisoned_one";
    let Some(backend) = deferred_backend("def_poison", "def-poison", Some(THRESHOLD), |c| {
        c.bundle_transaction_deadline = Some(Duration::from_millis(1));
    })
    .await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-poison");
    let tenant_id = tenant.tenant_id().as_str();
    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        patient_bundle(4, "Poison", "MRN-POISON"),
        NAME,
    )
    .await
    else {
        return;
    };
    // Patient, four Observations, one MedicationRequest.
    let resources = located(&result);
    assert_eq!(resources.len(), 6);
    assert_eq!(
        ledger_count(&backend).await,
        1,
        "the 1 ms deadline cut the step"
    );
    assert_eq!(marker_count(&backend, tenant_id).await, 6);

    // The one ledger document is replaced by three: the Patient; three
    // Observations; and the poisoned Observation followed by the
    // MedicationRequest, so a repair that stopped at its first failure would
    // never reach the MedicationRequest.
    let poisoned = resources[3].clone();
    let db = raw_db(&backend).await;
    db.collection::<Document>("search_index_pending")
        .delete_many(doc! {})
        .await
        .unwrap();
    plant_chunk(&db, tenant_id, "poison-0", 0, 3, &[resources[0].clone()]).await;
    plant_chunk(
        &db,
        tenant_id,
        "poison-1",
        1,
        3,
        &[
            resources[1].clone(),
            resources[2].clone(),
            resources[4].clone(),
        ],
    )
    .await;
    plant_chunk(
        &db,
        tenant_id,
        "poison-2",
        2,
        3,
        &[poisoned.clone(), resources[5].clone()],
    )
    .await;
    db.collection::<Document>("resources")
        .update_one(
            doc! { "tenant_id": tenant_id, "resource_type": "Observation", "id": &poisoned.1 },
            doc! { "$set": { "data": "not a document" } },
        )
        .await
        .unwrap();

    let repair = same_db_backend(&backend, "def-poison-repair")
        .await
        .unwrap();
    let report = repair
        .repair_deferred_search_index(Duration::ZERO, 10)
        .await
        .unwrap();
    assert_eq!(
        (
            report.examined,
            report.skipped,
            report.cleared,
            report.failed,
            report.remaining
        ),
        (3, 0, 2, 1, 1),
        "{report:?}"
    );

    for resource in resources.iter().filter(|resource| **resource != poisoned) {
        let (own, _) = row_counts(&backend, tenant_id, &resource.0, &resource.1).await;
        assert!(own > 0, "{}/{} has rows", resource.0, resource.1);
    }
    assert_eq!(
        row_counts(&backend, tenant_id, &poisoned.0, &poisoned.1).await,
        (0, 0),
        "the poisoned resource has no rows"
    );
    assert_eq!(
        marker_count(&backend, tenant_id).await,
        1,
        "only the poisoned resource keeps its marker"
    );
    assert_eq!(
        count_docs(
            &backend,
            "resources",
            doc! {
                "tenant_id": tenant_id,
                "id": &poisoned.1,
                "search_rows_pending": { "$exists": true },
            }
        )
        .await,
        1
    );

    let kept: Document = db
        .collection::<Document>("search_index_pending")
        .find_one(doc! {})
        .await
        .unwrap()
        .expect("the poisoned chunk is kept");
    assert_eq!(kept.get_str("bundle_id").unwrap(), "poison-2");
    assert_eq!(kept.get_i32("attempts").unwrap(), 1);
    assert!(
        kept.get_str("last_error").unwrap().contains(&poisoned.1),
        "the failure names the resource: {kept:?}"
    );
}

/// Two repairs (two instances, or a call that overlaps another) that read the
/// same ledger document do not both work on it: the claim lets one through and
/// the other skips it. Either way the Bundle ends with one row set per resource.
///
/// The claim moves `not_before` to now, so it only keeps the other repair out
/// for `min_age`: with a zero minimum age a repair that lists the ledger after
/// the claim finds the document due again and runs it a second time. The
/// ledger document is backdated and both repairs run with a real lease.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_concurrent_repairs_write_one_row_set() {
    const NAME: &str = "two_concurrent_repairs_write_one_row_set";
    let Some(backend) = deferred_backend(
        "def_two_repairs",
        "def-two-repairs-a",
        Some(THRESHOLD),
        |_| {},
    )
    .await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let Some(other) = same_db_backend(&backend, "def-two-repairs-b").await else {
        return;
    };
    let tenant = create_tenant("def-two-repairs");
    let tenant_id = tenant.tenant_id().as_str();
    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        patient_bundle(4, "Twice", "MRN-TWICE"),
        NAME,
    )
    .await
    else {
        return;
    };
    let resources = located(&result);
    let snapshot = normalized_fingerprints(&backend, tenant_id, &resources).await;
    assert!(snapshot.iter().all(|rows| !rows.is_empty()));

    replant_ledger(&backend, tenant_id, &resources, true).await;
    const LEASE: Duration = Duration::from_secs(600);
    let due = mongodb::bson::DateTime::from_millis(
        mongodb::bson::DateTime::now().timestamp_millis() - 2 * LEASE.as_millis() as i64,
    );
    raw_db(&backend)
        .await
        .collection::<Document>("search_index_pending")
        .update_many(doc! {}, doc! { "$set": { "not_before": due } })
        .await
        .unwrap();
    let (first, second) = tokio::join!(
        backend.repair_deferred_search_index(LEASE, 10),
        other.repair_deferred_search_index(LEASE, 10),
    );
    let (first, second) = (first.unwrap(), second.unwrap());
    assert_eq!(
        first.cleared + second.cleared,
        1,
        "{first:?} {second:?}: the document is finished once"
    );
    assert_eq!(first.examined + second.examined, 1, "{first:?} {second:?}");
    assert_eq!(first.failed + second.failed, 0, "{first:?} {second:?}");
    assert_eq!(ledger_count(&backend).await, 0);
    assert_eq!(marker_count(&backend, tenant_id).await, 0);
    assert_eq!(
        normalized_fingerprints(&backend, tenant_id, &resources).await,
        snapshot,
        "exactly one row set per resource"
    );
}

/// The live step ends at the Bundle deadline even when a batch is stuck inside
/// the server: the attempt in flight is cut, the committed Bundle is answered
/// (not left to time out and be resubmitted), and the repair finishes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_live_step_does_not_outlive_the_bundle_deadline() {
    const NAME: &str = "the_live_step_does_not_outlive_the_bundle_deadline";
    let app = "fp-def-live-deadline";
    let Some(backend) = deferred_backend("def_live_deadline", app, Some(THRESHOLD), |c| {
        c.bundle_transaction_deadline = Some(Duration::from_secs(3));
    })
    .await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-live-deadline");
    let tenant_id = tenant.tenant_id().as_str();
    // A POST-only Bundle sends no `update` of its own: the one the failpoint
    // blocks for ten seconds is the first batch's, clearing its markers.
    record_missing_fingerprints(&backend).await;
    let Some(fail_point) = FailPoint::enable(
        app,
        doc! { "failCommands": ["update"], "blockConnection": true, "blockTimeMS": 10_000_i64 },
        doc! { "times": 1 },
    )
    .await
    else {
        return;
    };

    let started = Instant::now();
    let result = backend
        .process_transaction(
            &tenant,
            patient_bundle(4, "Deadline3", "MRN-DL3"),
            FhirVersion::default(),
        )
        .await;
    let elapsed = started.elapsed();
    if lacks_transactions(&result) {
        fail_point.off().await;
        return;
    }
    let result = result.expect("a committed Bundle is not failed by its post-commit step");
    let resources = located(&result);
    assert!(
        elapsed < Duration::from_secs(7),
        "answered at the 3 s deadline, not after the 10 s block: {elapsed:?}"
    );
    // The live step's clock starts at the call, so on a loaded server the
    // commit alone can spend the 3 s and the step then starts no batch at all:
    // the same outcome (answered, nothing written, left to the repair) without
    // a batch to cut. Then the deadline must really have passed; a step that
    // skipped its batches early would still fail here.
    let batch_was_cut = fail_point.entered_within(1, 10_000).await;
    if !batch_was_cut {
        assert!(
            elapsed >= Duration::from_secs(3),
            "the live step started no batch although the deadline had not passed: {elapsed:?}"
        );
        eprintln!("{NAME}: the commit spent the deadline ({elapsed:?}); no batch to cut");
    }

    assert_eq!(ledger_count(&backend).await, 1);
    assert_eq!(marker_count(&backend, tenant_id).await, 6);
    assert_no_rows(&backend, tenant_id, &resources).await;

    // Past the block, and the abort of the cut batch's transaction behind it.
    if batch_was_cut {
        tokio::time::sleep(Duration::from_secs(11).saturating_sub(started.elapsed())).await;
    }
    fail_point.off().await;
    let repair = same_db_backend(&backend, "def-live-deadline-repair")
        .await
        .unwrap();
    let report = repair_until_clear(&repair).await;
    assert_eq!(report.cleared, 1);
    assert_eq!(marker_count(&backend, tenant_id).await, 0);
    assert_bundle_searchable(&backend, &tenant, &resources, "Deadline3", "MRN-DL3", 4).await;
}

// ---------------------------------------------------------------------------
// Aborts and replays
// ---------------------------------------------------------------------------

/// A Bundle that fails (the last entry's `If-Match` is wrong) rolls back with
/// everything it wrote: no resources, no ledger document, no marker, and the
/// rows of a resource it would have updated are untouched.
#[tokio::test]
async fn an_aborted_deferred_bundle_leaves_no_ledger_and_no_rows() {
    const NAME: &str = "an_aborted_deferred_bundle_leaves_no_ledger_and_no_rows";
    let Some(backend) = deferred_backend("def_abort", "def-abort", Some(THRESHOLD), |_| {}).await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-abort");
    let tenant_id = tenant.tenant_id().as_str();
    let seed = backend
        .seed_create(
            &tenant,
            "Patient",
            patient_json("Seed", "MRN-SEED"),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let rows_before = row_fingerprints(&backend, tenant_id, "Patient", seed.id()).await;
    assert!(!rows_before.is_empty());

    let urn = "urn:uuid:def-abort-patient";
    let mut entries: Vec<BundleEntry> = (0..5)
        .map(|n| {
            post(
                "Observation",
                observation_json(urn, n),
                &format!("urn:uuid:def-abort-{n}"),
            )
        })
        .collect();
    entries.push(BundleEntry {
        method: BundleMethod::Put,
        url: format!("Patient/{}", seed.id()),
        resource: Some(json!({
            "resourceType": "Patient",
            "id": seed.id(),
            "name": [{"family": "Changed"}],
        })),
        if_match: Some("W/\"99\"".to_string()),
        ..Default::default()
    });
    let result = backend
        .process_transaction(&tenant, entries, FhirVersion::default())
        .await;
    if lacks_transactions(&result) {
        return;
    }
    assert!(result.is_err(), "the wrong If-Match fails the Bundle");

    assert_eq!(ledger_count(&backend).await, 0);
    assert_eq!(marker_count(&backend, tenant_id).await, 0);
    assert_eq!(
        backend.count(&tenant, Some("Observation")).await.unwrap(),
        0
    );
    assert_eq!(
        row_fingerprints(&backend, tenant_id, "Patient", seed.id()).await,
        rows_before
    );
}

/// The server aborts the first attempt with a transient error; the replay
/// commits. Each attempt builds its own ledger, so the aborted one leaves
/// nothing: one committed Bundle transaction, no leftover ledger document, and
/// the rows an inline twin has.
#[tokio::test]
async fn a_replayed_deferred_bundle_commits_once_with_the_rows_of_an_inline_twin() {
    const NAME: &str = "a_replayed_deferred_bundle_commits_once_with_the_rows_of_an_inline_twin";
    let app = "fp-def-replay";
    let Some(backend) = deferred_backend("def_replay", app, Some(THRESHOLD), |_| {}).await else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let Some(twin) = deferred_backend("def_replay_twin", "def-replay-twin", Some(0), |_| {}).await
    else {
        return;
    };
    let tenant = create_tenant("def-replay");
    let tenant_id = tenant.tenant_id().as_str();

    let Some(twin_result) = process_transaction_or_skip(
        &twin,
        &tenant,
        patient_bundle(4, "Replay", "MRN-REPLAY"),
        NAME,
    )
    .await
    else {
        return;
    };
    let twin_counts = counts_for(&twin, tenant_id, &located(&twin_result)).await;

    let oplog = Oplog::begin(&backend).await;
    let Some(fail_point) = FailPoint::enable(
        app,
        doc! {
            "failCommands": ["insert"],
            "errorCode": 112,
            "errorLabels": ["TransientTransactionError"],
        },
        doc! { "times": 1 },
    )
    .await
    else {
        return;
    };
    let result = backend
        .process_transaction(
            &tenant,
            patient_bundle(4, "Replay", "MRN-REPLAY"),
            FhirVersion::default(),
        )
        .await;
    let entered = fail_point.off_and_count().await;
    if lacks_transactions(&result) {
        return;
    }
    let result = result.expect("a transient abort is replayed");
    assert_eq!(entered, 1);
    let resources = located(&result);

    assert_eq!(ledger_count(&backend).await, 0);
    assert_eq!(marker_count(&backend, tenant_id).await, 0);
    assert_eq!(
        counts_for(&backend, tenant_id, &resources).await,
        twin_counts
    );
    assert_bundle_searchable(&backend, &tenant, &resources, "Replay", "MRN-REPLAY", 4).await;

    if let Some(oplog) = oplog {
        let db = backend.config().database_name.clone();
        let txns = oplog.committed(&backend).await;
        let bundles = txns
            .iter()
            .filter(|ops| count_ops(ops, &db, "resources", "i") > 0)
            .count();
        assert_eq!(bundles, 1, "the aborted attempt committed nothing");
    }
}

// ---------------------------------------------------------------------------
// ifNoneExist
// ---------------------------------------------------------------------------

/// The ledger is written inside the transaction, so a failure to write it rolls
/// the whole Bundle back, and as a server-side error: nothing the client sent
/// is at fault. A `collMod` validator no document satisfies makes every ledger
/// insert fail with a non-transient `DocumentValidationFailure` (121), whatever
/// the insert count.
#[tokio::test]
async fn a_deferred_bundle_whose_ledger_insert_fails_rolls_back_as_a_server_error() {
    const NAME: &str = "a_deferred_bundle_whose_ledger_insert_fails_rolls_back_as_a_server_error";
    let Some(backend) = deferred_backend(
        "def_ledger_fail",
        "def-ledger-fail",
        Some(THRESHOLD),
        |_| {},
    )
    .await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-ledger-fail");
    let tenant_id = tenant.tenant_id().as_str();
    raw_db(&backend)
        .await
        .run_command(doc! {
            "collMod": "search_index_pending",
            "validator": { "$jsonSchema": { "required": ["never_present"] } },
            "validationLevel": "strict",
            "validationAction": "error",
        })
        .await
        .expect("collMod");

    let result = backend
        .process_transaction(
            &tenant,
            patient_bundle(4, "LedgerFail", "MRN-LEDGER"),
            FhirVersion::default(),
        )
        .await;
    if lacks_transactions(&result) {
        return;
    }
    match result {
        Err(TransactionError::RolledBack { reason }) => {
            assert!(
                reason.contains("ledger"),
                "the reason names the ledger: {reason}"
            );
        }
        other => panic!("expected TransactionError::RolledBack, got {other:?}"),
    }
    assert_eq!(ledger_count(&backend).await, 0);
    assert_eq!(marker_count(&backend, tenant_id).await, 0);
    assert_eq!(
        stored_refs(&backend, tenant_id).await.len(),
        0,
        "no resource of the Bundle was applied"
    );
    assert_eq!(
        count_docs(
            &backend,
            "resource_history",
            doc! { "tenant_id": tenant_id }
        )
        .await,
        0
    );
}

/// Patient A, four Observations, then two Patient POSTs whose `ifNoneExist`
/// finds A by identifier and by family.
fn if_none_exist_bundle() -> Vec<BundleEntry> {
    let urn = "urn:uuid:def-ine-patient-a";
    let mut entries = vec![post("Patient", patient_json("Dup", "X"), urn)];
    for n in 0..4 {
        entries.push(post(
            "Observation",
            observation_json(urn, n),
            &format!("urn:uuid:def-ine-obs-{n}"),
        ));
    }
    entries.push(post_if_none_exist(
        "Patient",
        patient_json("Dup", "X"),
        "urn:uuid:def-ine-patient-b",
        &format!("identifier={MRN_SYSTEM}|X"),
    ));
    entries.push(post_if_none_exist(
        "Patient",
        patient_json("Dup", "X"),
        "urn:uuid:def-ine-patient-c",
        "family=Dup",
    ));
    entries
}

/// The statuses of an `if_none_exist_bundle` result and whether the two
/// conditional entries resolved to the first entry's resource.
async fn run_if_none_exist(
    backend: &MongoBackend,
    tenant: &TenantContext,
    name: &str,
) -> Option<(Vec<u16>, Vec<(String, String)>)> {
    let result = process_transaction_or_skip(backend, tenant, if_none_exist_bundle(), name).await?;
    let statuses: Vec<u16> = result.entries.iter().map(|entry| entry.status).collect();
    let resources = located(&result);
    assert_eq!(
        resources[5], resources[0],
        "the identifier criterion matches Patient A, created earlier in the same Bundle"
    );
    assert_eq!(
        resources[6], resources[0],
        "the family criterion matches Patient A, created earlier in the same Bundle"
    );
    assert_eq!(backend.count(tenant, Some("Patient")).await.unwrap(), 1);
    Some((statuses, resources))
}

/// A deferred Bundle still matches `ifNoneExist` against its own earlier
/// creates, like the inline path: the target type (Patient) keeps its rows in
/// the transaction. A deadline-cut run shows which resources were deferred:
/// the ledger names the Observations only.
#[tokio::test]
async fn deferred_if_none_exist_matches_an_earlier_same_bundle_create_like_inline() {
    const NAME: &str = "deferred_if_none_exist_matches_an_earlier_same_bundle_create_like_inline";
    let Some(inline) = deferred_backend("def_ine_inline", "def-ine-inline", Some(0), |_| {}).await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let Some(deferred) = deferred_backend(
        "def_ine_deferred",
        "def-ine-deferred",
        Some(THRESHOLD),
        |_| {},
    )
    .await
    else {
        return;
    };
    let tenant = create_tenant("def-ine");

    let Some((inline_statuses, _)) = run_if_none_exist(&inline, &tenant, NAME).await else {
        return;
    };
    let Some((deferred_statuses, _)) = run_if_none_exist(&deferred, &tenant, NAME).await else {
        return;
    };
    assert_eq!(inline_statuses, vec![201, 201, 201, 201, 201, 200, 200]);
    assert_eq!(deferred_statuses, inline_statuses);
    assert_eq!(ledger_count(&deferred).await, 0);

    // The same Bundle with the post-commit step cut by the deadline.
    let Some(cut) = deferred_backend("def_ine_cut", "def-ine-cut", Some(THRESHOLD), |c| {
        c.bundle_transaction_deadline = Some(Duration::from_millis(1));
    })
    .await
    else {
        return;
    };
    let tenant_id = tenant.tenant_id().as_str();
    let Some((cut_statuses, resources)) = run_if_none_exist(&cut, &tenant, NAME).await else {
        return;
    };
    assert_eq!(cut_statuses, inline_statuses);
    assert_eq!(ledger_count(&cut).await, 1);
    let ledger: Document = raw_db(&cut)
        .await
        .collection::<Document>("search_index_pending")
        .find_one(doc! {})
        .await
        .unwrap()
        .expect("the ledger document");
    let refs: Vec<&str> = ledger
        .get_array("refs")
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap())
        .collect();
    assert_eq!(
        refs.len(),
        4,
        "only the Observations are deferred: {refs:?}"
    );
    assert!(
        refs.iter().all(|r| r.starts_with("Observation/")),
        "{refs:?}"
    );
    assert_eq!(marker_count(&cut, tenant_id).await, 4);
    assert!(
        row_counts(&cut, tenant_id, "Patient", &resources[0].1)
            .await
            .0
            > 0,
        "Patient A's rows were written inside the transaction"
    );
    for (resource_type, id) in &resources[1..5] {
        assert_eq!(row_counts(&cut, tenant_id, resource_type, id).await, (0, 0));
    }
}

// ---------------------------------------------------------------------------
// Updates and deletes
// ---------------------------------------------------------------------------

/// Seeds two Patients, then runs a Bundle that updates the first, deletes the
/// second and creates four Observations. With `cut` the post-commit step is
/// stopped by the deadline and the repair finishes it; either way no stale row
/// is left.
async fn updates_and_deletes_leave_no_stale_rows(test: &str, cut: bool) {
    let Some(backend) = deferred_backend(test, test, Some(THRESHOLD), |c| {
        if cut {
            c.bundle_transaction_deadline = Some(Duration::from_millis(1));
        }
    })
    .await
    else {
        eprintln!("Skipping {test} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    // `:missing=true` takes the `missing_params` route only once its index is
    // built; before that it reads rows, and the cut variant would prove nothing.
    assert!(
        matches!(
            backend.wait_for_missing_index_build().await,
            Some(BuildOutcome::UpToDate | BuildOutcome::Built { .. })
        ),
        "idx_resources_missing_params is built"
    );
    let tenant = create_tenant("def-upd-del");
    let tenant_id = tenant.tenant_id().as_str();
    let p1 = backend
        .seed_create(
            &tenant,
            "Patient",
            patient_json("Old", "MRN-P1"),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let p2 = backend
        .seed_create(
            &tenant,
            "Patient",
            patient_json("Gone", "Y"),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        patients_by_family(&backend, &tenant, "Old").await,
        vec![p1.id().to_string()]
    );
    assert_eq!(
        patients_by_mrn(&backend, &tenant, "Y").await,
        vec![p2.id().to_string()]
    );
    // Neither Patient has a gender, so both are listed as missing it.
    for patient in [&p1, &p2] {
        let missing = missing_params_of(&backend, tenant_id, "Patient", patient.id()).await;
        assert!(
            missing.is_some_and(|names| names.iter().any(|name| name == "gender")),
            "Patient/{} lacks a gender",
            patient.id()
        );
    }
    let mut both = vec![p1.id().to_string(), p2.id().to_string()];
    both.sort();
    assert_eq!(
        ids_missing(
            &backend,
            &tenant,
            "Patient",
            "gender",
            SearchParamType::Token,
            true
        )
        .await,
        both
    );

    // The update gives the first Patient a gender.
    let mut entries = vec![
        BundleEntry {
            method: BundleMethod::Put,
            url: format!("Patient/{}", p1.id()),
            resource: Some(json!({
                "resourceType": "Patient",
                "id": p1.id(),
                "identifier": [{"system": MRN_SYSTEM, "value": "MRN-P1"}],
                "name": [{"family": "New"}],
                "gender": "female",
            })),
            ..Default::default()
        },
        BundleEntry {
            method: BundleMethod::Delete,
            url: format!("Patient/{}", p2.id()),
            ..Default::default()
        },
    ];
    for n in 0..4 {
        entries.push(post(
            "Observation",
            observation_json(&format!("Patient/{}", p1.id()), n),
            &format!("urn:uuid:def-upd-del-{n}"),
        ));
    }
    let Some(_) = process_transaction_or_skip(&backend, &tenant, entries, test).await else {
        return;
    };

    if cut {
        // The post-commit step did not run: the old rows are still there.
        assert_eq!(ledger_count(&backend).await, 1);
        assert_eq!(marker_count(&backend, tenant_id).await, 6);
        assert_eq!(
            patients_by_family(&backend, &tenant, "Old").await,
            vec![p1.id().to_string()],
            "stale until the repair"
        );
        assert!(row_counts(&backend, tenant_id, "Patient", p2.id()).await.0 > 0);
        // The delete's transaction wrote `missing_params: []` (a delete
        // extracts nothing). The update's transaction extracted nothing either
        // (#2035): it removed the old array, so the first Patient carries the
        // marker and no `missing_params` until its batch, like a created one.
        assert_eq!(
            missing_params_of(&backend, tenant_id, "Patient", p1.id()).await,
            None,
            "the update's transaction wrote no missing_params"
        );
        assert_eq!(
            missing_params_of(&backend, tenant_id, "Patient", p2.id()).await,
            Some(Vec::<String>::new()),
            "the delete's transaction emptied missing_params"
        );
        // The first Patient's rows are still the old ones, with no gender row,
        // so a rows route would list it as missing a gender. It is marked and
        // has no `missing_params`, so the metadata route leaves it out until
        // its batch (the documented lag), and the second Patient is deleted.
        assert!(
            ids_missing(
                &backend,
                &tenant,
                "Patient",
                "gender",
                SearchParamType::Token,
                true
            )
            .await
            .is_empty(),
            "gender:missing=true leaves the marked Patient out before the repair"
        );
        let repair = same_db_backend(&backend, "def-upd-del-repair")
            .await
            .unwrap();
        let report = repair_until_clear(&repair).await;
        assert_eq!((report.cleared, report.failed), (1, 0));
    }

    assert!(
        patients_by_family(&backend, &tenant, "Old")
            .await
            .is_empty()
    );
    assert_eq!(
        patients_by_family(&backend, &tenant, "New").await,
        vec![p1.id().to_string()]
    );
    assert!(patients_by_mrn(&backend, &tenant, "Y").await.is_empty());
    assert_eq!(
        row_counts(&backend, tenant_id, "Patient", p2.id()).await,
        (0, 0)
    );
    assert_eq!(observations_of(&backend, &tenant, p1.id()).await.len(), 4);
    assert_eq!(marker_count(&backend, tenant_id).await, 0);
    assert_eq!(ledger_count(&backend).await, 0);

    // `missing_params` follows the update and the delete in both variants.
    let p1_missing = missing_params_of(&backend, tenant_id, "Patient", p1.id()).await;
    assert!(
        p1_missing
            .as_ref()
            .is_some_and(|names| !names.iter().any(|name| name == "gender")),
        "the updated Patient has a gender: {p1_missing:?}"
    );
    assert_eq!(
        missing_params_of(&backend, tenant_id, "Patient", p2.id()).await,
        Some(Vec::<String>::new()),
        "the deleted Patient lists nothing as missing"
    );
    assert!(
        ids_missing(
            &backend,
            &tenant,
            "Patient",
            "gender",
            SearchParamType::Token,
            true
        )
        .await
        .is_empty()
    );
    assert_eq!(
        ids_missing(
            &backend,
            &tenant,
            "Patient",
            "gender",
            SearchParamType::Token,
            false
        )
        .await,
        vec![p1.id().to_string()]
    );
}

#[tokio::test]
async fn deferred_updates_and_deletes_leave_no_stale_rows() {
    updates_and_deletes_leave_no_stale_rows("def_upd_del", false).await;
}

#[tokio::test]
async fn deferred_updates_and_deletes_cut_before_indexing_leave_no_stale_rows_after_the_repair() {
    updates_and_deletes_leave_no_stale_rows("def_upd_del_cut", true).await;
}

// ---------------------------------------------------------------------------
// One extraction for a deferred update (#2035)
// ---------------------------------------------------------------------------
//
// A deferred create already writes neither its rows nor its `missing_params`
// in the transaction (#2256). An update or a restore of a deferred type does
// the same now: its transaction skips the extraction and removes the metadata
// the previous version carried, and the batch writes rows and metadata from one
// extraction. What the transaction left is read by cutting the post-commit step
// with a 1 ms deadline, as `a_deferred_bundle_leaves_its_creates_out_of_missing`
// does for creates, and reading the `resources` document.
//
// There is no test of one Bundle that creates an id and then updates or deletes
// it: the Bundle's state refuses a second write to a `Type/id` ("Transaction
// entries overlap on resource ...", `BundleTransactionState::record`), so one
// resource is written once per Bundle and the batch never sees two versions of
// it from the same Bundle.

/// A backend whose post-commit step the 1 ms deadline cuts, so the state a
/// deferred Bundle commits can be read before its batch runs. The metadata
/// route of `:missing=true` is built.
async fn cut_backend(test: &str) -> Option<MongoBackend> {
    let backend = deferred_backend(test, test, Some(THRESHOLD), |config| {
        config.bundle_transaction_deadline = Some(Duration::from_millis(1));
    })
    .await?;
    assert!(
        matches!(
            backend.wait_for_missing_index_build().await,
            Some(BuildOutcome::UpToDate | BuildOutcome::Built { .. })
        ),
        "idx_resources_missing_params is built"
    );
    Some(backend)
}

/// A Patient with a gender and a family, and no identifier.
fn old_patient() -> Value {
    json!({
        "resourceType": "Patient",
        "name": [{"family": "Old"}],
        "gender": "female",
    })
}

/// A Patient no Bundle touches: it has a gender, an identifier and a family.
fn control_patient() -> Value {
    json!({
        "resourceType": "Patient",
        "identifier": [{"system": MRN_SYSTEM, "value": "MRN-CONTROL"}],
        "name": [{"family": "Control"}],
        "gender": "male",
    })
}

/// What an update gives [`old_patient`]: an identifier is present that was
/// missing, a gender is missing that was present, and the family changes.
fn updated_patient(id: Option<&str>) -> Value {
    let mut patient = json!({
        "resourceType": "Patient",
        "identifier": [{"system": MRN_SYSTEM, "value": "MRN-ONCE"}],
        "name": [{"family": "New"}],
    });
    if let Some(id) = id {
        patient["id"] = json!(id);
    }
    patient
}

fn put_patient(id: &str, content: Value) -> BundleEntry {
    BundleEntry {
        method: BundleMethod::Put,
        url: format!("Patient/{id}"),
        resource: Some(content),
        ..Default::default()
    }
}

/// `n` POST Observations about `Patient/<id>`: padding that brings a short
/// Bundle up to [`THRESHOLD`], and rows the Bundle defers.
fn observations_about(id: &str, n: usize) -> Vec<BundleEntry> {
    (0..n)
        .map(|k| {
            post(
                "Observation",
                observation_json(&format!("Patient/{id}"), k),
                &format!("urn:uuid:{}", uuid::Uuid::new_v4()),
            )
        })
        .collect()
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

fn lists(names: &[String], name: &str) -> bool {
    names.iter().any(|listed| listed == name)
}

/// The raw `resources` document of one resource, deleted or not.
async fn resource_document(
    backend: &MongoBackend,
    tenant_id: &str,
    resource_type: &str,
    id: &str,
) -> Document {
    raw_db(backend)
        .await
        .collection::<Document>("resources")
        .find_one(doc! { "tenant_id": tenant_id, "resource_type": resource_type, "id": id })
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("{resource_type}/{id} is stored"))
}

/// Every ref the ledger names, sorted.
async fn ledger_refs(backend: &MongoBackend) -> Vec<String> {
    let documents: Vec<Document> = raw_db(backend)
        .await
        .collection::<Document>("search_index_pending")
        .find(doc! {})
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    let mut refs: Vec<String> = documents
        .iter()
        .flat_map(|document| {
            document
                .get_array("refs")
                .expect("a ledger document has refs")
                .iter()
                .map(|entry| entry.as_str().expect("a ref is text").to_string())
                .collect::<Vec<_>>()
        })
        .collect();
    refs.sort();
    refs
}

/// What a deferred Bundle's transaction leaves of a resource it wrote: the
/// marker, and neither `missing_params` nor its fingerprint stamp. Returns the
/// stored document for further checks.
async fn assert_marked_without_metadata(
    backend: &MongoBackend,
    tenant_id: &str,
    resource_type: &str,
    id: &str,
    what: &str,
) -> Document {
    let stored = resource_document(backend, tenant_id, resource_type, id).await;
    assert!(
        stored.contains_key("search_rows_pending"),
        "{what}: {resource_type}/{id} carries the marker until its batch"
    );
    assert!(
        !stored.contains_key("missing_params"),
        "{what}: the transaction wrote no missing_params for {resource_type}/{id}"
    );
    assert!(
        !stored.contains_key("missing_params_fp"),
        "{what}: the transaction wrote no missing_params_fp for {resource_type}/{id}"
    );
    stored
}

/// What a batch (or the repair) leaves of a Patient with [`updated_patient`]'s
/// content: no marker, `missing_params` of that content (no gender; an
/// identifier and a family) and the fingerprint stamp, which is returned.
async fn assert_updated_patient_metadata(
    backend: &MongoBackend,
    tenant_id: &str,
    id: &str,
    what: &str,
) -> String {
    let stored = resource_document(backend, tenant_id, "Patient", id).await;
    assert!(
        !stored.contains_key("search_rows_pending"),
        "{what}: the batch cleared the marker of Patient/{id}"
    );
    let names = missing_params_of(backend, tenant_id, "Patient", id)
        .await
        .unwrap_or_else(|| panic!("{what}: the batch wrote missing_params for Patient/{id}"));
    assert!(lists(&names, "gender"), "{what}: {names:?}");
    assert!(!lists(&names, "identifier"), "{what}: {names:?}");
    assert!(!lists(&names, "family"), "{what}: {names:?}");
    missing_params_fp_of(backend, tenant_id, "Patient", id)
        .await
        .unwrap_or_else(|| panic!("{what}: the batch stamped Patient/{id}"))
}

/// The batch's result for `id` is what a Patient created with
/// [`updated_patient`]'s content outside any Bundle has: the same
/// `missing_params`, the same stamp and the same rows (a duplicate row set, or
/// a row of other content, would differ). The twin goes to a tenant of its own.
async fn assert_matches_an_inline_twin(
    backend: &MongoBackend,
    tenant_id: &str,
    id: &str,
    what: &str,
) {
    let twin_tenant = create_tenant("def-once-twin");
    let twin_tenant_id = twin_tenant.tenant_id().as_str();
    let twin = backend
        .seed_create(
            &twin_tenant,
            "Patient",
            updated_patient(None),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        missing_params_of(backend, tenant_id, "Patient", id).await,
        missing_params_of(backend, twin_tenant_id, "Patient", twin.id()).await,
        "{what}: missing_params of the inline twin"
    );
    assert_eq!(
        missing_params_fp_of(backend, tenant_id, "Patient", id).await,
        missing_params_fp_of(backend, twin_tenant_id, "Patient", twin.id()).await,
        "{what}: missing_params_fp of the inline twin"
    );
    let rows = normalized_fingerprints(
        backend,
        tenant_id,
        &[("Patient".to_string(), id.to_string())],
    )
    .await;
    assert!(!rows[0].is_empty(), "{what}: Patient/{id} has rows");
    assert_eq!(
        rows,
        normalized_fingerprints(
            backend,
            twin_tenant_id,
            &[("Patient".to_string(), twin.id().to_string())],
        )
        .await,
        "{what}: the rows of the inline twin"
    );
}

/// A deferred Bundle that updates an existing resource: its transaction writes
/// no `missing_params` and no stamp, only the marker (red before #2035: it
/// extracted and wrote both there, and the batch extracted again). The old rows
/// stay until the batch, which writes rows and metadata for the new content from
/// one extraction: a parameter that was present and is missing now, one that was
/// missing and is present now, and a value that changed.
#[tokio::test]
async fn a_deferred_update_leaves_its_search_metadata_to_its_batch() {
    const NAME: &str = "a_deferred_update_leaves_its_search_metadata_to_its_batch";
    let Some(backend) = cut_backend("def_once_update").await else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-once-update");
    let tenant_id = tenant.tenant_id().as_str();
    let seed =
        |content: Value| backend.seed_create(&tenant, "Patient", content, FhirVersion::default());
    let p1 = seed(old_patient()).await.unwrap().id().to_string();
    let p2 = seed(control_patient()).await.unwrap().id().to_string();

    // Before the Bundle: the first Patient has a gender and no identifier.
    let found = |name: &'static str, missing: bool| {
        ids_missing(
            &backend,
            &tenant,
            "Patient",
            name,
            SearchParamType::Token,
            missing,
        )
    };
    assert!(found("gender", true).await.is_empty());
    assert_eq!(found("identifier", true).await, vec![p1.clone()]);
    let rows_before = row_fingerprints(&backend, tenant_id, "Patient", &p1).await;
    assert!(!rows_before.is_empty());
    let control_rows = row_fingerprints(&backend, tenant_id, "Patient", &p2).await;
    let control_missing = missing_params_of(&backend, tenant_id, "Patient", &p2).await;
    let control_fp = missing_params_fp_of(&backend, tenant_id, "Patient", &p2)
        .await
        .expect("the control Patient is stamped");

    let mut entries = vec![put_patient(&p1, updated_patient(Some(&p1)))];
    entries.extend(observations_about(&p1, THRESHOLD - 1));
    assert_eq!(entries.len(), THRESHOLD);
    let Some(result) = process_transaction_or_skip(&backend, &tenant, entries, NAME).await else {
        return;
    };
    assert_eq!(result.entries[0].status, 200, "the PUT updates");

    // The step was cut: this is what the transaction wrote.
    assert_eq!(ledger_count(&backend).await, 1);
    assert_eq!(marker_count(&backend, tenant_id).await, THRESHOLD as u64);
    let stored = assert_marked_without_metadata(&backend, tenant_id, "Patient", &p1, NAME).await;
    assert_eq!(stored.get_str("version_id").unwrap(), "2", "the update");
    assert_eq!(
        row_fingerprints(&backend, tenant_id, "Patient", &p1).await,
        rows_before,
        "the old rows stay until the batch"
    );
    assert!(
        found("gender", true).await.is_empty(),
        "the marked Patient is left out of :missing=true until its batch"
    );
    let control = resource_document(&backend, tenant_id, "Patient", &p2).await;
    assert!(!control.contains_key("search_rows_pending"));
    assert_eq!(
        missing_params_of(&backend, tenant_id, "Patient", &p2).await,
        control_missing,
        "the control Patient keeps its metadata"
    );

    let repair = same_db_backend(&backend, "def-once-update-repair")
        .await
        .unwrap();
    let report = repair_until_clear(&repair).await;
    assert_eq!((report.cleared, report.failed), (1, 0));

    assert_eq!(marker_count(&backend, tenant_id).await, 0);
    assert_eq!(ledger_count(&backend).await, 0);
    let fp = assert_updated_patient_metadata(&backend, tenant_id, &p1, NAME).await;
    assert_eq!(fp, control_fp, "the batch stamps the current definitions");
    assert_eq!(
        found("gender", true).await,
        vec![p1.clone()],
        "gender was present and is missing now"
    );
    assert_eq!(found("gender", false).await, vec![p2.clone()]);
    assert!(
        found("identifier", true).await.is_empty(),
        "identifier was missing and is present now"
    );
    assert_eq!(
        found("identifier", false).await,
        sorted(vec![p1.clone(), p2.clone()])
    );
    assert!(
        patients_by_family(&backend, &tenant, "Old")
            .await
            .is_empty(),
        "no row of the old content"
    );
    assert_eq!(
        patients_by_family(&backend, &tenant, "New").await,
        vec![p1.clone()]
    );
    assert_eq!(
        patients_by_mrn(&backend, &tenant, "MRN-ONCE").await,
        vec![p1.clone()]
    );
    assert_matches_an_inline_twin(&backend, tenant_id, &p1, NAME).await;
    // Nothing happened to the Patient the Bundle did not name.
    assert_eq!(
        row_fingerprints(&backend, tenant_id, "Patient", &p2).await,
        control_rows
    );
    assert_eq!(
        missing_params_of(&backend, tenant_id, "Patient", &p2).await,
        control_missing
    );
}

/// A deferred Bundle's `PUT` over a deleted id restores it
/// (`restore_resource_in_bundle_transaction`, #2145), through the same writer as
/// an update: the restored document carries the marker and no `missing_params`
/// (the tombstone's `[]` is removed), and the batch writes rows, metadata and
/// the stamp for the restored content.
#[tokio::test]
async fn a_deferred_put_over_a_deleted_id_leaves_its_search_metadata_to_its_batch() {
    const NAME: &str = "a_deferred_put_over_a_deleted_id_leaves_its_search_metadata_to_its_batch";
    let Some(backend) = cut_backend("def_once_restore").await else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-once-restore");
    let tenant_id = tenant.tenant_id().as_str();
    let seeded = backend
        .seed_create(&tenant, "Patient", old_patient(), FhirVersion::default())
        .await
        .unwrap();
    let id = seeded.id().to_string();
    backend.delete(&tenant, "Patient", &id).await.unwrap();
    assert_eq!(
        missing_params_of(&backend, tenant_id, "Patient", &id).await,
        Some(Vec::<String>::new()),
        "the tombstone lists nothing as missing"
    );
    assert_eq!(
        row_counts(&backend, tenant_id, "Patient", &id).await,
        (0, 0)
    );

    let mut entries = vec![put_patient(&id, updated_patient(Some(&id)))];
    entries.extend(observations_about(&id, THRESHOLD - 1));
    assert_eq!(entries.len(), THRESHOLD);
    let Some(result) = process_transaction_or_skip(&backend, &tenant, entries, NAME).await else {
        return;
    };
    assert_eq!(result.entries[0].status, 201, "the PUT restores");

    assert_eq!(ledger_count(&backend).await, 1);
    let stored = assert_marked_without_metadata(&backend, tenant_id, "Patient", &id, NAME).await;
    assert!(!stored.get_bool("is_deleted").unwrap(), "restored");
    assert_eq!(
        stored.get_str("version_id").unwrap(),
        "3",
        "create 1, delete 2, restore 3"
    );
    assert_eq!(
        row_counts(&backend, tenant_id, "Patient", &id).await,
        (0, 0),
        "no rows until the batch"
    );

    let repair = same_db_backend(&backend, "def-once-restore-repair")
        .await
        .unwrap();
    let report = repair_until_clear(&repair).await;
    assert_eq!((report.cleared, report.failed), (1, 0));

    assert_eq!(marker_count(&backend, tenant_id).await, 0);
    assert_updated_patient_metadata(&backend, tenant_id, &id, NAME).await;
    assert!(
        patients_by_family(&backend, &tenant, "Old")
            .await
            .is_empty()
    );
    assert_eq!(
        patients_by_family(&backend, &tenant, "New").await,
        vec![id.clone()]
    );
    assert_eq!(
        ids_missing(
            &backend,
            &tenant,
            "Patient",
            "gender",
            SearchParamType::Token,
            true
        )
        .await,
        vec![id.clone()]
    );
    assert_matches_an_inline_twin(&backend, tenant_id, &id, NAME).await;
}

/// Unchanged: a Bundle below the threshold extracts in its transaction, so an
/// update writes `missing_params`, the stamp and the new rows there; it commits
/// alone (no batch, no ledger, no marker).
#[tokio::test]
async fn an_update_in_a_bundle_below_the_threshold_writes_its_metadata_in_the_transaction() {
    const NAME: &str =
        "an_update_in_a_bundle_below_the_threshold_writes_its_metadata_in_the_transaction";
    let Some(backend) =
        deferred_backend("def_once_below", "def-once-below", Some(THRESHOLD), |_| {}).await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-once-below");
    let tenant_id = tenant.tenant_id().as_str();
    let p1 = backend
        .seed_create(&tenant, "Patient", old_patient(), FhirVersion::default())
        .await
        .unwrap()
        .id()
        .to_string();
    let oplog = Oplog::begin(&backend).await;

    let mut entries = vec![put_patient(&p1, updated_patient(Some(&p1)))];
    entries.extend(observations_about(&p1, THRESHOLD - 2));
    assert_eq!(entries.len(), THRESHOLD - 1, "below the threshold");
    let Some(_) = process_transaction_or_skip(&backend, &tenant, entries, NAME).await else {
        return;
    };

    assert_eq!(ledger_count(&backend).await, 0, "no ledger");
    assert_eq!(marker_count(&backend, tenant_id).await, 0, "no marker");
    // No batch ran, so everything below was written by the Bundle's transaction.
    assert_updated_patient_metadata(&backend, tenant_id, &p1, NAME).await;
    assert!(
        patients_by_family(&backend, &tenant, "Old")
            .await
            .is_empty()
    );
    assert_eq!(
        patients_by_family(&backend, &tenant, "New").await,
        vec![p1.clone()]
    );
    if let Some(oplog) = &oplog {
        let db = backend.config().database_name.clone();
        let txns = oplog.committed(&backend).await;
        assert_eq!(txns.len(), 1, "one transaction: the Bundle's, no batches");
        let ops = bundle_txn_updating_resources(&txns, &db);
        assert!(count_ops(ops, &db, "search_index", "i") > 0);
        assert_eq!(count_ops(ops, &db, "search_index_pending", "i"), 0);
    }
}

/// The transaction that updated `resources`: the Bundle's own, when it has no
/// insert into `resources` (an update-only Bundle's creates are Observations).
fn bundle_txn_updating_resources<'a>(txns: &'a [Vec<Document>], db: &str) -> &'a [Document] {
    txns.iter()
        .find(|ops| count_ops(ops, db, "resources", "u") > 0)
        .expect("the oplog holds the Bundle's transaction")
}

/// Unchanged for a type the deferred Bundle keeps inline (the target of a POST
/// with `ifNoneExist`, which is matched in the transaction through the rows):
/// an update of such a resource extracts in the transaction, so it has
/// `missing_params`, the stamp and its new rows, and no marker, right after the
/// commit, while the Observations of the same Bundle are marked and have none.
#[tokio::test]
async fn an_update_of_an_inline_type_in_a_deferred_bundle_writes_its_metadata_in_the_transaction() {
    const NAME: &str =
        "an_update_of_an_inline_type_in_a_deferred_bundle_writes_its_metadata_in_the_transaction";
    let Some(backend) = cut_backend("def_once_inline").await else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-once-inline");
    let tenant_id = tenant.tenant_id().as_str();
    let p1 = backend
        .seed_create(&tenant, "Patient", old_patient(), FhirVersion::default())
        .await
        .unwrap()
        .id()
        .to_string();

    // Patient is an `ifNoneExist` target, so the Bundle keeps it inline; the
    // Observations are deferred.
    let new_mrn = "MRN-INLINE-NEW";
    let mut entries = vec![
        put_patient(&p1, updated_patient(Some(&p1))),
        post_if_none_exist(
            "Patient",
            patient_json("Inline", new_mrn),
            &format!("urn:uuid:{}", uuid::Uuid::new_v4()),
            &format!("identifier={MRN_SYSTEM}|{new_mrn}"),
        ),
    ];
    entries.extend(observations_about(&p1, THRESHOLD - 2));
    assert_eq!(entries.len(), THRESHOLD);
    let Some(result) = process_transaction_or_skip(&backend, &tenant, entries, NAME).await else {
        return;
    };
    assert_eq!(result.entries[0].status, 200, "the PUT updates");
    assert_eq!(
        result.entries[1].status, 201,
        "nothing matches the criteria"
    );

    // Only the Observations were deferred.
    let refs = ledger_refs(&backend).await;
    assert_eq!(refs.len(), THRESHOLD - 2, "{refs:?}");
    assert!(
        refs.iter().all(|listed| listed.starts_with("Observation/")),
        "{refs:?}"
    );
    assert_eq!(
        marker_count(&backend, tenant_id).await,
        (THRESHOLD - 2) as u64
    );
    for (resource_type, id) in refs.iter().filter_map(|listed| listed.split_once('/')) {
        assert_marked_without_metadata(&backend, tenant_id, resource_type, id, NAME).await;
    }

    // The updated Patient was written in full by the transaction, cut or not.
    assert_updated_patient_metadata(&backend, tenant_id, &p1, NAME).await;
    assert!(
        patients_by_family(&backend, &tenant, "Old")
            .await
            .is_empty()
    );
    assert_eq!(
        patients_by_family(&backend, &tenant, "New").await,
        vec![p1.clone()],
        "the new rows are there before any batch"
    );
    let created = patients_by_mrn(&backend, &tenant, new_mrn).await;
    assert_eq!(created.len(), 1);
    assert!(
        missing_params_of(&backend, tenant_id, "Patient", &created[0])
            .await
            .is_some(),
        "the inline create has its missing_params"
    );
}

// ---------------------------------------------------------------------------
// Concurrency
// ---------------------------------------------------------------------------

/// Another client updates the Patient while the Bundle's first batch is blocked
/// in the server. The batch loses its write conflict on the Patient document,
/// starts again from the current state, and the Patient ends with the rows of
/// its current content, one set of them: the same counts as a Patient created
/// inline with that content.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_concurrent_update_during_post_commit_indexing_leaves_only_current_rows() {
    const NAME: &str = "a_concurrent_update_during_post_commit_indexing_leaves_only_current_rows";
    let app = "fp-def-concurrent";
    let Some(backend_a) = deferred_backend("def_concurrent", app, Some(THRESHOLD), |_| {}).await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let Some(backend_b) = same_db_backend(&backend_a, "def-concurrent-b").await else {
        return;
    };
    let backend_a = Arc::new(backend_a);
    let tenant = create_tenant("def-concurrent");
    let tenant_id = tenant.tenant_id().as_str();
    record_missing_fingerprints(&backend_a).await;
    let Some(fail_point) = FailPoint::enable(
        app,
        doc! { "failCommands": ["update"], "blockConnection": true, "blockTimeMS": 2500_i64 },
        doc! { "times": 1 },
    )
    .await
    else {
        return;
    };

    let bundle = {
        let backend = Arc::clone(&backend_a);
        tokio::spawn(async move {
            backend
                .process_transaction(
                    &create_tenant("def-concurrent"),
                    patient_bundle(4, "Older", "MRN-CONC"),
                    FhirVersion::default(),
                )
                .await
        })
    };

    // The Patient exists once the Bundle has committed.
    let waited = Instant::now();
    let patient_id = loop {
        let patients: Vec<_> = stored_refs(&backend_b, tenant_id)
            .await
            .into_iter()
            .filter(|(resource_type, _)| resource_type == "Patient")
            .collect();
        if let Some((_, id)) = patients.first() {
            break id.clone();
        }
        assert!(
            waited.elapsed() < Duration::from_secs(20),
            "the Bundle never committed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    let mut updated = false;
    for _ in 0..10 {
        let current = backend_b
            .read(&tenant, "Patient", &patient_id)
            .await
            .unwrap()
            .expect("the Patient");
        let mut content = current.content().clone();
        content["name"] = json!([{"family": "Newer"}]);
        match backend_b.update(&tenant, &current, content).await {
            Ok(_) => {
                updated = true;
                break;
            }
            Err(StorageError::Concurrency(ConcurrencyError::VersionConflict { .. })) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(other) => panic!("update failed: {other}"),
        }
    }
    assert!(updated, "the concurrent update never went through");
    assert!(
        !bundle.is_finished(),
        "the update landed while the Bundle's batch was still blocked"
    );

    let result = bundle
        .await
        .expect("Bundle task")
        .expect("the Bundle commits");
    let entered = fail_point.off_and_count().await;
    assert_eq!(entered, 1, "the first batch was blocked once");
    let resources = located(&result);
    assert_eq!(resources[0].1, patient_id);

    assert_eq!(
        patients_by_family(&backend_a, &tenant, "Newer").await,
        vec![patient_id.clone()]
    );
    assert!(
        patients_by_family(&backend_a, &tenant, "Older")
            .await
            .is_empty()
    );
    assert_eq!(
        patients_by_mrn(&backend_a, &tenant, "MRN-CONC").await,
        vec![patient_id.clone()]
    );
    assert_eq!(marker_count(&backend_a, tenant_id).await, 0);
    assert_eq!(ledger_count(&backend_a).await, 0);

    let twin = backend_b
        .seed_create(
            &tenant,
            "Patient",
            patient_json("Newer", "MRN-CONC"),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        row_counts(&backend_a, tenant_id, "Patient", &patient_id).await,
        row_counts(&backend_a, tenant_id, "Patient", twin.id()).await,
        "one row set, as for a Patient created inline with the same content"
    );
    let twin_missing = missing_params_of(&backend_a, tenant_id, "Patient", twin.id()).await;
    assert!(twin_missing.is_some(), "the twin has missing_params");
    assert_eq!(
        missing_params_of(&backend_a, tenant_id, "Patient", &patient_id).await,
        twin_missing,
        "missing_params of the current content, as for a Patient created inline with it"
    );
}

// ---------------------------------------------------------------------------
// Other configurations
// ---------------------------------------------------------------------------

/// With search offloaded to a secondary the deferral does not exist: no ledger,
/// no marker, and the backend reports no threshold.
#[tokio::test]
async fn an_offloaded_backend_never_defers() {
    const NAME: &str = "an_offloaded_backend_never_defers";
    let Some(backend) = deferred_backend("def_offloaded", "def-offloaded", Some(THRESHOLD), |c| {
        c.search_offloaded = true;
    })
    .await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    assert_eq!(backend.deferred_search_index_min_entries(), None);
    let tenant = create_tenant("def-offloaded");
    let tenant_id = tenant.tenant_id().as_str();
    let Some(_) = process_transaction_or_skip(
        &backend,
        &tenant,
        patient_bundle(4, "Offloaded", "MRN-OFF"),
        NAME,
    )
    .await
    else {
        return;
    };
    assert_eq!(backend.count(&tenant, Some("Patient")).await.unwrap(), 1);
    assert_eq!(ledger_count(&backend).await, 0);
    assert_eq!(marker_count(&backend, tenant_id).await, 0);
    let report = backend
        .repair_deferred_search_index(Duration::ZERO, 10)
        .await
        .unwrap();
    assert_eq!((report.examined, report.remaining), (0, 0));
}

/// `purge_tenant_data` removes the tenant's ledger documents with its data.
#[tokio::test]
async fn purging_a_tenant_removes_its_ledger_documents() {
    const NAME: &str = "purging_a_tenant_removes_its_ledger_documents";
    let Some(backend) = deferred_backend("def_purge", "def-purge", Some(THRESHOLD), |c| {
        c.bundle_transaction_deadline = Some(Duration::from_millis(1));
    })
    .await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    for name in ["def-purge-a", "def-purge-b"] {
        let tenant = create_tenant(name);
        let Some(_) = process_transaction_or_skip(
            &backend,
            &tenant,
            patient_bundle(4, "Purge", "MRN-PURGE"),
            NAME,
        )
        .await
        else {
            return;
        };
    }
    assert_eq!(ledger_count(&backend).await, 2);

    backend.purge_tenant_data("def-purge-a").await.unwrap();
    assert_eq!(ledger_count(&backend).await, 1);
    assert_eq!(
        count_docs(
            &backend,
            "search_index_pending",
            doc! { "tenant_id": "def-purge-a" }
        )
        .await,
        0
    );
    assert_eq!(
        count_docs(
            &backend,
            "search_index_pending",
            doc! { "tenant_id": "def-purge-b" }
        )
        .await,
        1
    );
}

/// The collections a tenant purge empties that deferred indexing reads or
/// writes (#2259).
const PURGED_COLLECTIONS: [&str; 5] = [
    "search_index_pending",
    "resources",
    "resource_history",
    "search_index",
    "search_index_contained",
];

/// `(collection, documents of the tenant)` for every [`PURGED_COLLECTIONS`].
async fn tenant_documents(backend: &MongoBackend, tenant_id: &str) -> Vec<(&'static str, u64)> {
    let mut counts = Vec::new();
    for collection in PURGED_COLLECTIONS {
        counts.push((
            collection,
            count_docs(backend, collection, doc! { "tenant_id": tenant_id }).await,
        ));
    }
    counts
}

/// What [`tenant_documents`] returns for a tenant that was purged.
fn no_documents() -> Vec<(&'static str, u64)> {
    PURGED_COLLECTIONS.map(|c| (c, 0_u64)).to_vec()
}

/// Documents of `collection` in database `db` that match `filter`, read through an
/// already-connected `client`. Unlike `count_docs` it builds no client, so it is
/// cheap inside a failpoint hold.
async fn count_through(client: &Client, db: &str, collection: &str, filter: Document) -> u64 {
    client
        .database(db)
        .collection::<Document>(collection)
        .count_documents(filter)
        .await
        .expect("count through the pre-built client")
}

/// `n` POSTs of a MedicationRequest with a contained Medication: one deferred
/// type, so one batch, and rows in both row collections.
fn medication_requests(n: usize, subject: &str) -> Vec<BundleEntry> {
    (0..n)
        .map(|_| {
            post(
                "MedicationRequest",
                medication_request_json(subject),
                &format!("urn:uuid:{}", uuid::Uuid::new_v4()),
            )
        })
        .collect()
}

/// A ledger document of `tenant_id` that no repair takes for an hour.
async fn plant_future_chunk(backend: &MongoBackend, tenant_id: &str) {
    let later = mongodb::bson::DateTime::from_millis(
        mongodb::bson::DateTime::now().timestamp_millis() + 3_600_000,
    );
    raw_db(backend)
        .await
        .collection::<Document>("search_index_pending")
        .insert_one(doc! {
            "_id": ObjectId::new(),
            "tenant_id": tenant_id,
            "bundle_id": "kept",
            "chunk": 0_i32,
            "chunks": 1_i32,
            "entries": 0_i64,
            "created_at": later,
            "not_before": later,
            "attempts": 0_i32,
            "refs": Vec::<String>::new(),
        })
        .await
        .expect("plant a ledger document");
}

/// The operations `$currentOp` lists for connections whose `appName` is `app`.
async fn current_ops(client: &Client, app: &str) -> Vec<Document> {
    client
        .database("admin")
        .aggregate(vec![
            doc! { "$currentOp": { "allUsers": true, "idleConnections": false } },
            doc! { "$match": { "appName": app } },
        ])
        .await
        .expect("$currentOp aggregate")
        .try_collect()
        .await
        .expect("$currentOp cursor")
}

/// Pings `client` so its pool holds a connection before a failpoint hold starts.
/// A first connect the driver labels retryable is tried again: a Windows runner
/// once failed it with WSAEINVAL (os error 10022) before the test had begun.
async fn warm_raw_client(client: &Client) {
    let mut attempt = 1;
    loop {
        match client
            .database("admin")
            .run_command(doc! { "ping": 1 })
            .await
        {
            Ok(_) => return,
            Err(err) if attempt < 5 && err.contains_label(mongodb::error::RETRYABLE_ERROR) => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(err) => panic!("ping: {err:?}"),
        }
    }
}

/// Whether a delete on `ns` from a connection of `app` is running right now.
async fn delete_running(client: &Client, app: &str, ns: &str) -> bool {
    current_ops(client, app)
        .await
        .iter()
        .any(|op| op.get_str("ns") == Ok(ns) && op.get_str("op") == Ok("remove"))
}

/// #2259: a repair batch has written its rows and cleared its markers, and its
/// commit is held while a tenant purge runs. The purge's `resources` delete
/// waits for that commit, and nothing of the tenant remains afterwards. With
/// the old delete order (rows first) the batch's rows survived the purge.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tenant_purge_racing_a_held_deferred_batch_leaves_no_rows() {
    const NAME: &str = "a_tenant_purge_racing_a_held_deferred_batch_leaves_no_rows";
    const PURGE_APP: &str = "def-purge-race";
    const REPAIR_APP: &str = "fp-def-purge-race-repair";
    const PURGED: &str = "def-purge-race-a";
    const KEPT: &str = "def-purge-race-b";
    let Some(backend) = deferred_backend("def_purge_race", PURGE_APP, Some(THRESHOLD), |c| {
        c.bundle_transaction_deadline = Some(Duration::from_millis(1));
    })
    .await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let repair = same_db_backend(&backend, REPAIR_APP)
        .await
        .expect("a second backend on the same database");

    // The kept tenant is fully indexed and has a ledger document no repair takes.
    let Some(_) = process_transaction_or_skip(
        &backend,
        &create_tenant(KEPT),
        patient_bundle(4, "Kept", "MRN-KEPT"),
        NAME,
    )
    .await
    else {
        return;
    };
    repair_until_clear(&repair).await;
    plant_future_chunk(&backend, KEPT).await;
    let kept_before = tenant_documents(&backend, KEPT).await;
    assert!(
        kept_before.iter().all(|(_, n)| *n > 0),
        "the kept tenant has documents in every collection: {kept_before:?}"
    );

    // The purged tenant's Bundle committed; the 1 ms deadline left its rows to the repair.
    let Some(_) = process_transaction_or_skip(
        &backend,
        &create_tenant(PURGED),
        medication_requests(6, "Patient/race"),
        NAME,
    )
    .await
    else {
        return;
    };
    assert_eq!(marker_count(&backend, PURGED).await, 6);
    assert_eq!(
        count_docs(
            &backend,
            "search_index_pending",
            doc! { "tenant_id": PURGED }
        )
        .await,
        1
    );
    assert_eq!(
        count_docs(&backend, "search_index", doc! { "tenant_id": PURGED }).await,
        0
    );

    // Built before the hold starts, so the poll below has the whole hold to itself.
    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("raw client");
    let ns = format!("{}.resources", backend.config().database_name);
    warm_raw_client(&client).await;
    let Some(fail_point) = FailPoint::enable(
        REPAIR_APP,
        doc! { "failCommands": ["commitTransaction"], "blockConnection": true, "blockTimeMS": 10_000_i64 },
        doc! { "times": 1 },
    )
    .await
    else {
        return;
    };

    // The repair's only batch has written its rows and cleared its markers; its commit is held.
    let repair = Arc::new(repair);
    let repairing = {
        let repair = Arc::clone(&repair);
        tokio::spawn(async move {
            repair
                .repair_deferred_search_index(Duration::ZERO, 10)
                .await
        })
    };
    fail_point.wait_until_entered(1).await;
    let held = Instant::now();

    let backend = Arc::new(backend);
    let purging = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move { backend.purge_tenant_data(PURGED).await })
    };

    // The purge is waiting on `resources` while the batch is held.
    while !delete_running(&client, PURGE_APP, &ns).await {
        if held.elapsed() > Duration::from_secs(8) {
            let seen = current_ops(&client, PURGE_APP).await;
            panic!(
                "the purge never waited on resources while the batch commit was held \
                 ({:?} after the hold began); operations of {PURGE_APP}: {seen:#?}",
                held.elapsed()
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !repairing.is_finished(),
        "the batch commit is still held while the purge waits"
    );

    let removed = purging.await.unwrap().expect("purge");
    let report = repairing.await.unwrap().expect("repair pass");
    fail_point.off().await;

    assert_eq!(removed, 6);
    assert_eq!(report.reindexed, 6, "the held batch committed its rows");
    assert_eq!(report.failed, 0, "the repair pass recorded no failure");
    assert!(report.rows > 0, "the held batch inserted rows");
    assert_eq!(
        tenant_documents(&backend, PURGED).await,
        no_documents(),
        "nothing of the purged tenant remains"
    );
    assert_eq!(tenant_documents(&backend, KEPT).await, kept_before);
}

/// #2259: the post-commit batch has read its six resources and inserted their
/// rows, and its marker clear is held while a tenant purge deletes the tenant's
/// resources. The batch cannot clear markers on deleted resources, so it aborts
/// and its retry finds nothing. The test checks that the update is still held
/// when the resources are gone. It passes with either delete order and pins the
/// abort the purge order relies on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tenant_purge_after_a_deferred_batch_read_leaves_no_rows() {
    const NAME: &str = "a_tenant_purge_after_a_deferred_batch_read_leaves_no_rows";
    const APP: &str = "fp-def-purge-read";
    const PURGED: &str = "def-purge-read-a";
    const KEPT: &str = "def-purge-read-b";
    let Some(backend) = deferred_backend("def_purge_read", APP, Some(THRESHOLD), |_| {}).await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let purger = same_db_backend(&backend, "def-purge-read-purger")
        .await
        .expect("a second backend on the same database");
    // Otherwise a fingerprint upsert would take the `update` failpoint.
    record_missing_fingerprints(&backend).await;

    let Some(_) = process_transaction_or_skip(
        &backend,
        &create_tenant(KEPT),
        patient_bundle(4, "Kept", "MRN-KEPT-READ"),
        NAME,
    )
    .await
    else {
        return;
    };
    assert_eq!(marker_count(&backend, KEPT).await, 0);
    plant_future_chunk(&backend, KEPT).await;
    let kept_before = tenant_documents(&backend, KEPT).await;
    assert!(
        kept_before.iter().all(|(_, n)| *n > 0),
        "the kept tenant has documents in every collection: {kept_before:?}"
    );

    // Built and warmed before the hold, so the hold covers only the purge's own work.
    let client = raw_test_client(&backend.config().connection_string)
        .await
        .expect("raw client");
    let db_name = backend.config().database_name.clone();
    warm_raw_client(&client).await;
    purger
        .count_deferred_search_index_chunks()
        .await
        .expect("warm the purger's connections");

    let Some(fail_point) = FailPoint::enable(
        APP,
        doc! { "failCommands": ["update"], "blockConnection": true, "blockTimeMS": 10_000_i64 },
        doc! { "times": 1 },
    )
    .await
    else {
        return;
    };

    let backend = Arc::new(backend);
    let bundle = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move {
            backend
                .process_transaction(
                    &create_tenant(PURGED),
                    medication_requests(6, "Patient/read"),
                    FhirVersion::default(),
                )
                .await
        })
    };
    fail_point.wait_until_entered(1).await;
    let held = Instant::now();
    assert_eq!(
        count_through(
            &client,
            &db_name,
            "resources",
            doc! { "tenant_id": PURGED, "search_rows_pending": { "$exists": true } }
        )
        .await,
        6
    );

    let purger = Arc::new(purger);
    let purging = {
        let purger = Arc::clone(&purger);
        tokio::spawn(async move { purger.purge_tenant_data(PURGED).await })
    };
    // Only the `resources` delete has to land inside the hold: the held update then
    // meets deleted documents. The rest of the purge may finish after the hold.
    while !purging.is_finished()
        && count_through(&client, &db_name, "resources", doc! { "tenant_id": PURGED }).await > 0
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let resources_gone = held.elapsed();
    eprintln!(
        "{NAME}: the purged tenant's resources were gone {resources_gone:?} after the hold began"
    );
    assert!(
        !bundle.is_finished(),
        "the batch's marker clear was released before the purge deleted the tenant's resources \
         ({resources_gone:?} after the 10 s hold began), so its update did not meet deleted documents"
    );
    let removed = purging.await.unwrap().expect("purge");

    let result = bundle.await.unwrap();
    fail_point.off().await;
    if lacks_transactions(&result) {
        return;
    }
    result.expect("a committed Bundle is not failed by its post-commit step");

    assert_eq!(removed, 6);
    assert_eq!(
        tenant_documents(&backend, PURGED).await,
        no_documents(),
        "nothing of the purged tenant remains"
    );
    assert_eq!(tenant_documents(&backend, KEPT).await, kept_before);
}

/// Schema init creates the ledger collection with the index the repair reads
/// through, so a Bundle's transaction never has to create the collection.
#[tokio::test]
async fn schema_init_creates_the_ledger_collection_and_its_due_index() {
    let Some(backend) = create_backend("def_schema").await else {
        eprintln!("Skipping schema_init_creates_the_ledger_collection_and_its_due_index");
        return;
    };
    let db = raw_db(&backend).await;
    let collections = db.list_collection_names().await.unwrap();
    assert!(
        collections
            .iter()
            .any(|name| name == "search_index_pending"),
        "{collections:?}"
    );
    let indexes = db
        .collection::<Document>("search_index_pending")
        .list_index_names()
        .await
        .unwrap();
    assert!(
        indexes
            .iter()
            .any(|name| name == "idx_search_index_pending_due"),
        "{indexes:?}"
    );
}

/// A database at schema version 12, which has no ledger collection, gets the
/// collection and its index from `migrate()` and moves to version 13.
#[tokio::test]
async fn migrating_from_v12_creates_the_ledger_collection_and_index() {
    const NAME: &str = "migrating_from_v12_creates_the_ledger_collection_and_index";
    let Some(backend) = create_backend("def_migrate").await else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let db = raw_db(&backend).await;
    db.collection::<Document>("search_index_pending")
        .drop()
        .await
        .unwrap();
    db.collection::<Document>("schema_version")
        .update_one(
            doc! { "_id": "schema_version" },
            doc! { "$set": { "version": 12_i32 } },
        )
        .await
        .unwrap();
    assert!(
        !db.list_collection_names()
            .await
            .unwrap()
            .iter()
            .any(|name| name == "search_index_pending"),
        "the v12 database has no ledger collection"
    );

    backend.migrate().await.unwrap();

    assert!(
        db.list_collection_names()
            .await
            .unwrap()
            .iter()
            .any(|name| name == "search_index_pending"),
        "migrate creates the ledger collection"
    );
    let indexes = db
        .collection::<Document>("search_index_pending")
        .list_index_names()
        .await
        .unwrap();
    assert!(
        indexes
            .iter()
            .any(|name| name == "idx_search_index_pending_due"),
        "{indexes:?}"
    );
    let version = db
        .collection::<Document>("schema_version")
        .find_one(doc! { "_id": "schema_version" })
        .await
        .unwrap()
        .expect("schema version document");
    assert_eq!(
        version.get_i32("version").unwrap(),
        helios_persistence::backends::mongodb::SCHEMA_VERSION
    );
    const {
        assert!(
            helios_persistence::backends::mongodb::SCHEMA_VERSION >= 13,
            "the deferred-index ledger arrived in schema version 13"
        );
    }
}

// ---------------------------------------------------------------------------
// The backlog and the post-commit step as numbers (#2034, #2036)
// ---------------------------------------------------------------------------

/// Verifies that every ledger document in `db` was stamped near `now` (within
/// +/- 60 s, proving the transaction populated `created_at` and `not_before`)
/// and shifts both timestamps earlier by `by`.
///
/// Tests that assert a non-zero `oldest_pending` age and immediately follow
/// with a `Duration::ZERO` repair pass use this instead of a short wall-clock
/// sleep: if `CLOCK_REALTIME` steps backwards (for example during an NTP or VM
/// time-sync adjustment), a 250 ms-old `not_before` lands in the future,
/// clamping `oldest_pending` to `0ns` and causing `Duration::ZERO` repair to
/// skip the document.
async fn backdate_ledger_documents(db: &mongodb::Database, by: Duration) {
    let ledger = db.collection::<Document>("search_index_pending");
    let now_ms = mongodb::bson::DateTime::now().timestamp_millis();
    let shift_ms = i64::try_from(by.as_millis()).expect("backdate fits in i64 ms");
    let docs: Vec<Document> = ledger
        .find(doc! {})
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert!(
        !docs.is_empty(),
        "expected at least one ledger document to backdate"
    );
    for doc in docs {
        let id = doc.get("_id").expect("ledger document has _id").clone();
        let created_ms = doc
            .get_datetime("created_at")
            .expect("ledger document has created_at")
            .timestamp_millis();
        let not_before_ms = doc
            .get_datetime("not_before")
            .expect("ledger document has not_before")
            .timestamp_millis();
        assert!(
            (now_ms - created_ms).abs() < 60_000,
            "created_at should be stamped near now: created_ms={created_ms} now_ms={now_ms}"
        );
        assert!(
            (now_ms - not_before_ms).abs() < 60_000,
            "not_before should be stamped near now: not_before_ms={not_before_ms} now_ms={now_ms}"
        );
        ledger
            .update_one(
                doc! { "_id": id },
                doc! {
                    "$set": {
                        "created_at": mongodb::bson::DateTime::from_millis(created_ms - shift_ms),
                        "not_before": mongodb::bson::DateTime::from_millis(not_before_ms - shift_ms),
                    }
                },
            )
            .await
            .unwrap();
    }
}

/// Plants a ledger document created `age` ago and due `not_before_ago` ago,
/// naming a resource that does not exist (a repair that takes it finds nothing
/// marked and clears it).
async fn plant_aged_chunk(
    db: &mongodb::Database,
    tenant_id: &str,
    bundle_id: &str,
    age: Duration,
    not_before_ago: Duration,
) {
    let now = mongodb::bson::DateTime::now();
    let created = mongodb::bson::DateTime::from_millis(
        now.timestamp_millis() - i64::try_from(age.as_millis()).unwrap(),
    );
    let not_before = mongodb::bson::DateTime::from_millis(
        now.timestamp_millis() - i64::try_from(not_before_ago.as_millis()).unwrap(),
    );
    db.collection::<Document>("search_index_pending")
        .insert_one(doc! {
            "_id": ObjectId::new(),
            "tenant_id": tenant_id,
            "bundle_id": bundle_id,
            "chunk": 0_i32,
            "chunks": 1_i32,
            "entries": 1_i64,
            "created_at": created,
            "not_before": not_before,
            "attempts": 0_i32,
            "refs": ["Patient/planted-aged"],
        })
        .await
        .unwrap();
}

/// A backend whose Bundle deadline is 1 ms, so the post-commit step of every
/// Bundle is cut before its first batch and the ledger is left to the repair.
async fn cut_by_the_deadline(test: &str, app: &str) -> Option<MongoBackend> {
    let backend = deferred_backend(test, app, Some(THRESHOLD), |c| {
        c.bundle_transaction_deadline = Some(Duration::from_millis(1));
    })
    .await;
    if backend.is_none() {
        eprintln!("Skipping {test} (requires Docker or HFS_TEST_MONGODB_URL)");
    }
    backend
}

/// #2034: a repair pass reports the ledger it leaves: how many documents it
/// holds, due or not, and the age of the oldest by `created_at`. With a long
/// minimum age a pass takes nothing and still reports both; a pass that clears
/// the ledger reports no oldest age.
#[tokio::test]
async fn a_repair_pass_reports_the_backlog_and_the_age_of_its_oldest_document() {
    const NAME: &str = "a_repair_pass_reports_the_backlog_and_the_age_of_its_oldest_document";
    let Some(backend) = cut_by_the_deadline("def_backlog", "def-backlog").await else {
        return;
    };
    let tenant = create_tenant("def-backlog");
    let tenant_id = tenant.tenant_id().as_str();
    let one_hour = Duration::from_secs(3600);

    // An empty ledger has no oldest document.
    let report = backend
        .repair_deferred_search_index(one_hour, 10)
        .await
        .unwrap();
    assert_eq!(
        (report.examined, report.skipped, report.remaining),
        (0, 0, 0)
    );
    assert_eq!(report.oldest_pending, None, "{report:?}");

    // One Bundle's ledger document, left by the deadline. A pass whose minimum
    // age is an hour does not take it, and reports it.
    let Some(result) = process_transaction_or_skip(
        &backend,
        &tenant,
        patient_bundle(4, "Backlog", "MRN-BACKLOG"),
        NAME,
    )
    .await
    else {
        return;
    };
    let resources = located(&result);
    assert_eq!(ledger_count(&backend).await, 1);
    let db = raw_db(&backend).await;
    backdate_ledger_documents(&db, Duration::from_secs(30)).await;
    let report = backend
        .repair_deferred_search_index(one_hour, 10)
        .await
        .unwrap();
    assert_eq!(
        (report.examined, report.skipped, report.remaining),
        (0, 0, 1),
        "{report:?}"
    );
    let age = report.oldest_pending.expect("one document is owed");
    assert!(
        age >= Duration::from_secs(10) && age < Duration::from_secs(120),
        "a document aged by 30 s: {age:?}"
    );

    // An older document makes the oldest the planted one, by `created_at`:
    // its `not_before` is 15 s ago (newer than the Bundle document's 30 s), so
    // the order of the repair's own query (by `not_before`) still puts it last
    // while leaving room for backward wall-clock adjustments.
    plant_aged_chunk(
        &db,
        tenant_id,
        "backlog-old",
        one_hour,
        Duration::from_secs(15),
    )
    .await;
    let report = backend
        .repair_deferred_search_index(one_hour, 10)
        .await
        .unwrap();
    assert_eq!(
        (report.examined, report.skipped, report.remaining),
        (0, 0, 2),
        "{report:?}"
    );
    let age = report.oldest_pending.expect("two documents are owed");
    assert!(
        age >= one_hour - Duration::from_secs(15) && age < one_hour + Duration::from_secs(60),
        "the planted document is the oldest: {age:?}"
    );

    // A pass with no minimum age (a restarted server's repair) finishes both.
    let repair = same_db_backend(&backend, "def-backlog-repair")
        .await
        .unwrap();
    let report = repair
        .repair_deferred_search_index(Duration::ZERO, 10)
        .await
        .unwrap();
    assert_eq!(
        (
            report.examined,
            report.reindexed,
            report.cleared,
            report.failed,
            report.remaining
        ),
        (2, 6, 2, 0, 0),
        "{report:?}"
    );
    assert_eq!(report.oldest_pending, None, "{report:?}");
    assert_bundle_searchable(&backend, &tenant, &resources, "Backlog", "MRN-BACKLOG", 4).await;
}

/// #2036: a deferred Bundle whose step completes adds one step, the rows it
/// wrote and a time to the backend's totals, so a caller can read them without
/// parsing the step's log line.
#[tokio::test]
async fn a_completed_deferred_step_adds_to_the_backends_step_totals() {
    const NAME: &str = "a_completed_deferred_step_adds_to_the_backends_step_totals";
    let Some(backend) = deferred_backend(
        "def_step_totals",
        "def-step-totals",
        Some(THRESHOLD),
        |_| {},
    )
    .await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-step-totals");
    let tenant_id = tenant.tenant_id().as_str();
    assert_eq!(
        backend.deferred_index_step_totals(),
        DeferredIndexStepTotals::default(),
        "a new backend has run no step"
    );

    let before = backend.deferred_index_step_totals();
    let Some(_) = process_transaction_or_skip(
        &backend,
        &tenant,
        patient_bundle(4, "Totals", "MRN-TOTALS-1"),
        NAME,
    )
    .await
    else {
        return;
    };
    let rows_in_store = count_docs(&backend, "search_index", doc! { "tenant_id": tenant_id }).await
        + count_docs(
            &backend,
            "search_index_contained",
            doc! { "tenant_id": tenant_id },
        )
        .await;
    let first = backend.deferred_index_step_totals().since(&before);
    assert!(rows_in_store > 0);
    assert_eq!(first.steps, 1, "{first:?}");
    assert_eq!(first.incomplete, 0, "{first:?}");
    assert_eq!(
        first.rows, rows_in_store,
        "the step wrote every row the store holds"
    );
    assert!(first.elapsed > Duration::ZERO, "{first:?}");
    assert_eq!(ledger_count(&backend).await, 0);

    // A second Bundle adds to them.
    let before_second = backend.deferred_index_step_totals();
    let Some(_) = process_transaction_or_skip(
        &backend,
        &tenant,
        patient_bundle(4, "Totals", "MRN-TOTALS-2"),
        NAME,
    )
    .await
    else {
        return;
    };
    let second = backend.deferred_index_step_totals().since(&before_second);
    assert_eq!((second.steps, second.incomplete), (1, 0), "{second:?}");
    assert_eq!(
        backend.deferred_index_step_totals(),
        DeferredIndexStepTotals {
            steps: 2,
            rows: first.rows + second.rows,
            elapsed: first.elapsed + second.elapsed,
            incomplete: 0,
        }
    );
    assert_eq!(second.rows, first.rows, "the same Bundle again");
}

/// #2036: a Bundle that does not defer (below the threshold, or with the
/// deferral off) runs no post-commit step, so the totals do not move.
#[tokio::test]
async fn a_bundle_that_defers_nothing_adds_no_step() {
    const NAME: &str = "a_bundle_that_defers_nothing_adds_no_step";
    for (label, min_entries, n_obs) in [
        // Four entries, under the threshold of 5.
        ("below", Some(THRESHOLD), 2),
        // Six entries with the deferral off.
        ("off", Some(0), 4),
    ] {
        let test = format!("def_step_none_{label}");
        let Some(backend) = deferred_backend(&test, &test, min_entries, |_| {}).await else {
            eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
            return;
        };
        let tenant = create_tenant("def-step-none");
        let Some(_) = process_transaction_or_skip(
            &backend,
            &tenant,
            patient_bundle(n_obs, "NoStep", "MRN-NOSTEP"),
            NAME,
        )
        .await
        else {
            return;
        };
        assert_eq!(
            backend.deferred_index_step_totals(),
            DeferredIndexStepTotals::default(),
            "{label}: no step ran"
        );
        assert_eq!(ledger_count(&backend).await, 0, "{label}: no ledger");
    }
}

/// #2036: a step the Bundle's deadline cuts is a step that left work to the
/// repair; the repair is not a step.
#[tokio::test]
async fn a_step_cut_by_the_deadline_counts_as_incomplete() {
    const NAME: &str = "a_step_cut_by_the_deadline_counts_as_incomplete";
    let Some(backend) = cut_by_the_deadline("def_step_cut", "def-step-cut").await else {
        return;
    };
    let tenant = create_tenant("def-step-cut");
    let before = backend.deferred_index_step_totals();
    let Some(_) =
        process_transaction_or_skip(&backend, &tenant, patient_bundle(4, "Cut", "MRN-CUT"), NAME)
            .await
    else {
        return;
    };
    let step = backend.deferred_index_step_totals().since(&before);
    assert_eq!(
        (step.steps, step.rows, step.incomplete),
        (1, 0, 1),
        "cut before its first batch: {step:?}"
    );
    assert_eq!(ledger_count(&backend).await, 1);

    // The same backend's own repair writes the rows and is not counted as a step.
    let report = repair_until_clear(&backend).await;
    assert_eq!(report.cleared, 1, "{report:?}");
    assert_eq!(
        backend.deferred_index_step_totals().since(&before),
        step,
        "the repair does not move the step totals"
    );
}

/// The value of the series `series` (its name with its labels, as rendered)
/// in a Prometheus exposition text.
fn series_value(text: &str, series: &str) -> Option<f64> {
    text.lines()
        .filter(|line| !line.starts_with('#'))
        .find_map(|line| {
            let (name, value) = line.rsplit_once(' ')?;
            (name == series).then(|| value.parse().ok()).flatten()
        })
}

/// #2034, #2036 end to end: what a Bundle's step and a repair pass publish
/// reaches the metrics recorder. The recorder is installed for this thread
/// only, so tests running beside this one do not mix in; the runtime of a
/// `#[tokio::test]` is current-thread, so everything below records on it.
#[tokio::test]
async fn the_step_and_the_repair_publish_the_deferred_index_metrics() {
    const NAME: &str = "the_step_and_the_repair_publish_the_deferred_index_metrics";
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _installed = metrics::set_default_local_recorder(&recorder);

    let Some(backend) = cut_by_the_deadline("def_metrics", "def-metrics").await else {
        return;
    };
    let tenant = create_tenant("def-metrics");
    let Some(_) = process_transaction_or_skip(
        &backend,
        &tenant,
        patient_bundle(4, "Metrics", "MRN-METRICS"),
        NAME,
    )
    .await
    else {
        return;
    };

    // The step was cut at the deadline and wrote nothing.
    let text = handle.render();
    let value = |series: &str| series_value(&text, series);
    assert_eq!(
        value("mongodb_deferred_search_index_steps_incomplete_total{reason=\"deadline\"}"),
        Some(1.0),
        "{text}"
    );
    assert_eq!(
        value("mongodb_deferred_search_index_steps_incomplete_total{reason=\"failure\"}"),
        Some(0.0),
        "{text}"
    );
    assert_eq!(
        value("mongodb_deferred_search_index_step_seconds_count"),
        Some(1.0),
        "{text}"
    );
    assert_eq!(
        value("mongodb_deferred_search_index_step_rows_total"),
        Some(0.0),
        "{text}"
    );
    // No repair pass has run yet, so the ledger gauges are not published.
    assert_eq!(
        value("mongodb_deferred_search_index_pending_chunks"),
        None,
        "{text}"
    );

    // A pass that takes nothing publishes the backlog. Backdating the ledger
    // document by 30 s (after asserting the transaction stamped it near now)
    // keeps both the oldest-age gauge and the subsequent `Duration::ZERO`
    // repair pass immune to backward wall-clock steps.
    let db = raw_db(&backend).await;
    backdate_ledger_documents(&db, Duration::from_secs(30)).await;
    let report = backend
        .repair_deferred_search_index(Duration::from_secs(3600), 10)
        .await
        .unwrap();
    assert_eq!(report.remaining, 1, "{report:?}");
    let text = handle.render();
    assert_eq!(
        series_value(&text, "mongodb_deferred_search_index_pending_chunks"),
        Some(1.0),
        "{text}"
    );
    let oldest = series_value(
        &text,
        "mongodb_deferred_search_index_oldest_pending_seconds",
    )
    .expect("the oldest age is published");
    assert!((10.0..120.0).contains(&oldest), "{oldest}\n{text}");

    // A pass that finishes it empties both gauges and counts no failure.
    let repair = same_db_backend(&backend, "def-metrics-repair")
        .await
        .unwrap();
    let report = repair
        .repair_deferred_search_index(Duration::ZERO, 10)
        .await
        .unwrap();
    assert_eq!((report.cleared, report.remaining), (1, 0), "{report:?}");
    let text = handle.render();
    for (series, expected) in [
        ("mongodb_deferred_search_index_pending_chunks", 0.0),
        ("mongodb_deferred_search_index_oldest_pending_seconds", 0.0),
        (
            "mongodb_deferred_search_index_repair_failed_chunks_total",
            0.0,
        ),
    ] {
        assert_eq!(
            series_value(&text, series),
            Some(expected),
            "{series}\n{text}"
        );
    }
}

// ---------------------------------------------------------------------------
// A real Bundle across more than one ledger document (#2032)
// ---------------------------------------------------------------------------

/// Resources one ledger document names (`LEDGER_CHUNK_REFS` in
/// `deferred_index.rs`, which the test crate cannot read).
const LEDGER_CHUNK: usize = 5_000;

/// Resources of one post-commit batch (`DEFERRED_INDEX_BATCH_RESOURCES`): a
/// chunk of 5,000 minimal Patients is `ceil(5000 / 256)` = 20 batches, 19 of 256
/// and one of 136. Each batch sends one `update` command, which is what the
/// failpoints below count. [`a_two_chunk_bundle_writes_two_ledger_documents_and_clears_both`]
/// checks the batch sizes against the oplog, so a change of either constant
/// fails there first.
const BATCH_RESOURCES: usize = 256;

/// Post-commit batches of the first ledger document of a [`two_chunk_bundle`].
const FIRST_CHUNK_BATCHES: usize = LEDGER_CHUNK.div_ceil(BATCH_RESOURCES);

/// The Observations a [`two_chunk_bundle`] adds after its Patients: the second
/// ledger document.
const SECOND_CHUNK: usize = 40;

/// The code every Observation of a [`two_chunk_bundle`] carries.
const TWO_CHUNK_CODE: &str = "two-chunk-code";

/// The tests of a [`two_chunk_bundle`] take turns on a dedicated 1 GB replica
/// set ([`two_chunk_mongod_url`]). Each Bundle is 5,040 entries (~25+ MB of
/// dirty WiredTiger updates across `resources`, `resource_history`, indexes,
/// two ledger documents and the oplog). On the harness's shared 0.25 GB
/// WiredTiger cache, concurrent activity from the rest of the suite pushed
/// these transactions past WiredTiger's eviction triggers (`WriteConflict` 112
/// `"Cache capacity has overflown"` / `"Transaction has the oldest pinned
/// transaction ID"`), ending a lone backend's Bundle without replay (#1895).
/// Isolating them onto one dedicated 1 GB server (matching
/// `bundle_create_chunks::own_mongod`, #2377) keeps both these tests and the
/// shared 0.25 GB server free of cross-test cache pressure; `TWO_CHUNK_TURN`
/// serialises the four tests' transactions and failpoints on that server.
const TWO_CHUNK_WT_CACHE_GB: &str = "1";

struct TwoChunkMongod {
    url: String,
    /// Kept alive for the binary; removed at process exit by `container_cleanup`.
    _container: testcontainers::ContainerAsync<testcontainers_modules::mongo::Mongo>,
}

static TWO_CHUNK_MONGOD: tokio::sync::OnceCell<Option<TwoChunkMongod>> =
    tokio::sync::OnceCell::const_new();

static TWO_CHUNK_TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Returns the URL of the shared dedicated 1 GB replica set for the
/// [`two_chunk_bundle`] tests, starting it once on first use.
async fn two_chunk_mongod_url(test: &str) -> Option<String> {
    let server = TWO_CHUNK_MONGOD
        .get_or_init(|| async {
            let started = shared_mongo::start_dedicated_replica_set(
                TWO_CHUNK_WT_CACHE_GB,
                &[
                    "--oplogSize",
                    "128",
                    "--setParameter",
                    "enableTestCommands=1",
                    "--setParameter",
                    "minSnapshotHistoryWindowInSeconds=5",
                ],
            )
            .await;
            match started {
                Ok((container, url)) => {
                    eprintln!(
                        "{test}: dedicated two-chunk mongod ({TWO_CHUNK_WT_CACHE_GB} GB WiredTiger cache) at {url}"
                    );
                    Some(TwoChunkMongod {
                        url,
                        _container: container,
                    })
                }
                Err(shared_mongo::DedicatedMongodError::NotStarted(error)) => {
                    skip_or_fail_unavailable(&format!(
                        "{test}: dedicated two-chunk Mongo container did not start ({error})"
                    ));
                    None
                }
                Err(shared_mongo::DedicatedMongodError::NoAddress(error)) => {
                    skip_or_fail_unavailable(&format!(
                        "{test}: dedicated two-chunk Mongo container has no reachable address ({error})"
                    ));
                    None
                }
            }
        })
        .await;
    server.as_ref().map(|s| s.url.clone())
}

async fn two_chunk_backend(
    name: &str,
    db_prefix: &str,
    app: &str,
    configure: impl FnOnce(&mut MongoBackendConfig),
) -> Option<(String, MongoBackend)> {
    let url = two_chunk_mongod_url(name).await?;
    let backend = deferred_backend_at(&url, db_prefix, app, Some(THRESHOLD), configure)
        .await
        .unwrap_or_else(|| panic!("{name}: no backend on dedicated two-chunk mongod at {url}"));
    Some((url, backend))
}

async fn drop_two_chunk_db(backend: &MongoBackend) {
    if let Ok(db) = backend.get_database().await {
        let _ = db.drop().await;
    }
}

/// The MRN of Patient `k` of a [`two_chunk_bundle`].
fn two_chunk_mrn(k: usize) -> String {
    format!("TWO-{k}")
}

/// A Bundle of `LEDGER_CHUNK + SECOND_CHUNK` POST entries: `LEDGER_CHUNK`
/// Patients, then `SECOND_CHUNK` Observations. A deferred Bundle's ledger lists
/// its resources in the order the Bundle created them, so the first ledger
/// document names exactly the Patients and the second exactly the Observations:
/// the type tells the chunks apart. The resources are as small as a resource
/// with an ordinary search parameter gets (an `identifier`, a `code`).
fn two_chunk_bundle() -> Vec<BundleEntry> {
    let patients = (0..LEDGER_CHUNK).map(|k| {
        post(
            "Patient",
            json!({
                "resourceType": "Patient",
                "identifier": [{"system": MRN_SYSTEM, "value": two_chunk_mrn(k)}],
            }),
            &format!("urn:uuid:{}", uuid::Uuid::new_v4()),
        )
    });
    let observations = (0..SECOND_CHUNK).map(|_| {
        post(
            "Observation",
            json!({
                "resourceType": "Observation",
                "status": "final",
                "code": {"coding": [{"system": "http://loinc.org", "code": TWO_CHUNK_CODE}]},
            }),
            &format!("urn:uuid:{}", uuid::Uuid::new_v4()),
        )
    });
    patients.chain(observations).collect()
}

/// The ledger's documents, by `chunk`.
async fn ledger_documents_by_chunk(backend: &MongoBackend) -> Vec<Document> {
    let mut documents: Vec<Document> = raw_db(backend)
        .await
        .collection::<Document>("search_index_pending")
        .find(doc! {})
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    documents.sort_by_key(|document| document.get_i32("chunk").unwrap());
    documents
}

/// The `Type` of every ref of a ledger document, each type once (`Patient/<id>`
/// is `Patient`).
fn ledger_ref_types(document: &Document) -> Vec<String> {
    let mut types: Vec<String> = document
        .get_array("refs")
        .unwrap()
        .iter()
        .map(|stored| {
            let stored = stored.as_str().expect("a ref is a string");
            stored.split('/').next().unwrap().to_string()
        })
        .collect();
    types.sort();
    types.dedup();
    types
}

/// The resources of `resource_type` in the tenant with at least one
/// `search_index` row.
async fn indexed_count(backend: &MongoBackend, tenant_id: &str, resource_type: &str) -> usize {
    raw_db(backend)
        .await
        .collection::<Document>("search_index")
        .distinct(
            "resource_id",
            doc! { "tenant_id": tenant_id, "resource_type": resource_type },
        )
        .await
        .unwrap()
        .len()
}

/// Rows of the tenant in `search_index` and `search_index_contained`.
async fn tenant_row_count(backend: &MongoBackend, tenant_id: &str) -> u64 {
    count_docs(backend, "search_index", doc! { "tenant_id": tenant_id }).await
        + count_docs(
            backend,
            "search_index_contained",
            doc! { "tenant_id": tenant_id },
        )
        .await
}

/// What a search by an ordinary parameter finds of a [`two_chunk_bundle`]: how
/// many of three Patients (the first, one from the middle and the last, by
/// `identifier`) it finds, and whether the `code` finds an Observation.
async fn two_chunk_search_hits(backend: &MongoBackend, tenant: &TenantContext) -> (usize, bool) {
    let mut patients = 0;
    for k in [0, LEDGER_CHUNK / 2, LEDGER_CHUNK - 1] {
        patients += patients_by_mrn(backend, tenant, &two_chunk_mrn(k))
            .await
            .len();
    }
    let observations = search_ids(
        backend,
        tenant,
        SearchQuery::new("Observation").with_parameter(token_param(
            "code",
            &format!("http://loinc.org|{TWO_CHUNK_CODE}"),
        )),
    )
    .await;
    (patients, !observations.is_empty())
}

/// Every Patient and Observation of a [`two_chunk_bundle`] has search rows, no
/// resource carries a marker, and the ordinary searches find them.
async fn assert_two_chunk_bundle_indexed(backend: &MongoBackend, tenant: &TenantContext) {
    let tenant_id = tenant.tenant_id().as_str();
    assert_eq!(marker_count(backend, tenant_id).await, 0, "no marker");
    assert_eq!(
        indexed_count(backend, tenant_id, "Patient").await,
        LEDGER_CHUNK,
        "every Patient has rows"
    );
    assert_eq!(
        indexed_count(backend, tenant_id, "Observation").await,
        SECOND_CHUNK,
        "every Observation has rows"
    );
    assert_eq!(
        two_chunk_search_hits(backend, tenant).await,
        (3, true),
        "the ordinary parameters find the Bundle's resources"
    );
}

/// The operations of every transaction committed in the oplog window, in one
/// list. A transaction that outgrows one `applyOps` entry is several entries of
/// the oplog, so a Bundle of this size is not read one entry at a time.
async fn all_committed_ops(oplog: &Oplog, backend: &MongoBackend) -> Vec<Document> {
    oplog
        .committed(backend)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// The documents the oplog's operations inserted into `collection`.
fn inserted_into<'a>(ops: &'a [Document], db: &str, collection: &str) -> Vec<&'a Document> {
    let ns = format!("{db}.{collection}");
    ops.iter()
        .filter(|op| {
            op.get_str("ns").is_ok_and(|v| v == ns) && op.get_str("op").is_ok_and(|v| v == "i")
        })
        .filter_map(|op| op.get_document("o").ok())
        .collect()
}

/// The resources cleared by each committed post-commit batch, in commit order,
/// from the oplog. A batch commits as one transaction that updates `resources`
/// and inserts rows; the Bundle's own transaction inserts resources and the
/// ledger and is not one.
async fn cleared_per_committed_batch(oplog: &Oplog, backend: &MongoBackend) -> Vec<usize> {
    batch_txns(oplog, backend)
        .await
        .into_iter()
        .map(|(cleared, _)| cleared)
        .filter(|cleared| *cleared > 0)
        .collect()
}

/// The batch sizes a complete step of a [`two_chunk_bundle`] commits: the
/// first ledger document's Patients, in `BATCH_RESOURCES` and a remainder, then
/// the Observations.
fn two_chunk_batches() -> Vec<usize> {
    let mut batches = vec![BATCH_RESOURCES; LEDGER_CHUNK / BATCH_RESOURCES];
    batches.push(LEDGER_CHUNK % BATCH_RESOURCES);
    batches.push(SECOND_CHUNK);
    batches
}

/// Makes `tracing` weigh every dispatcher, not only the calling thread's, when
/// it decides whether a callsite is enabled.
///
/// While exactly one dispatcher exists, `tracing` registers a new callsite
/// against the default dispatcher of whichever thread hits it first. The scoped
/// subscriber of a log-capturing test is that one dispatcher until a second one
/// exists, so a callsite that another test's thread (which has no subscriber)
/// hits first is cached as disabled, and the capturing test then sees none of
/// that callsite's events. It did: the first capturing test of a run missed the
/// post-commit step's whole log, whenever the tests ran together. Two
/// dispatchers, created and kept once per process, keep that shortcut off; each
/// dispatcher created after them rebuilds every callsite's interest.
pub(super) fn keep_two_dispatchers_registered() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        for _ in 0..2 {
            std::mem::forget(tracing::Dispatch::new(
                tracing::subscriber::NoSubscriber::default(),
            ));
        }
    });
}

/// A scoped subscriber for one test that records what the post-commit step logs
/// (its INFO line and its WARN) into a fresh buffer. `set_default` is
/// thread-local and the runtime of a `#[tokio::test]` is current-thread, so the
/// step's events land here and no other test's do (see
/// [`keep_two_dispatchers_registered`] for what it takes). Keep the guard until
/// the log assertions are done.
fn capture_step_logs() -> (
    &'static std::sync::Mutex<Vec<u8>>,
    tracing::dispatcher::DefaultGuard,
) {
    keep_two_dispatchers_registered();
    let buf: &'static std::sync::Mutex<Vec<u8>> =
        Box::leak(Box::new(std::sync::Mutex::new(Vec::new())));
    let writer = tracing_test::internal::MockWriter::new(buf);
    let dispatch = tracing_test::internal::get_subscriber(
        writer,
        "helios_persistence::backends::mongodb::deferred_index=info",
    );
    let guard = tracing::dispatcher::set_default(&dispatch);
    (buf, guard)
}

/// The captured lines that contain `needle`.
fn captured_step_lines(buf: &std::sync::Mutex<Vec<u8>>, needle: &str) -> Vec<String> {
    let buf = buf.lock().unwrap();
    String::from_utf8_lossy(&buf)
        .lines()
        .filter(|line| line.contains(needle))
        .map(str::to_string)
        .collect()
}

/// The step's WARN for a step that left work to the repair.
const STEP_LEFT_WORK: &str = "search rows not all written after commit";

/// The step's INFO line.
const STEP_DONE: &str = "search rows written after commit";

/// A real Bundle of more than 5,000 resources writes one ledger document per
/// 5,000, and its post-commit step finishes both: the first document is deleted
/// after its Patients' batches, the second after the Observations'. The oplog
/// is the proof of what the transaction wrote (two ledger documents, `chunk` 0
/// and 1 of `chunks` 2, with 5,000 and 40 refs) and of what the step then
/// committed (the batches, in the order of the chunks); the search by an
/// ordinary parameter is the proof of the result.
#[tokio::test]
async fn a_two_chunk_bundle_writes_two_ledger_documents_and_clears_both() {
    const NAME: &str = "a_two_chunk_bundle_writes_two_ledger_documents_and_clears_both";
    let _turn = TWO_CHUNK_TURN.lock().await;
    let Some((_url, backend)) =
        two_chunk_backend(NAME, "def_two_chunks", "def-two-chunks", |_| {}).await
    else {
        return;
    };
    let tenant = create_tenant("def-two-chunks");
    let tenant_id = tenant.tenant_id().as_str();
    let oplog = Oplog::begin(&backend).await;
    let (logs, _guard) = capture_step_logs();
    let before = backend.deferred_index_step_totals();

    let started = Instant::now();
    let Some(result) =
        process_transaction_or_skip(&backend, &tenant, two_chunk_bundle(), NAME).await
    else {
        return;
    };
    eprintln!(
        "{NAME}: {} entries took {:?}",
        result.entries.len(),
        started.elapsed()
    );
    assert_eq!(result.entries.len(), LEDGER_CHUNK + SECOND_CHUNK);

    // The transaction wrote two ledger documents.
    if let Some(oplog) = &oplog {
        let db = backend.config().database_name.clone();
        let ops = all_committed_ops(oplog, &backend).await;
        let mut ledger = inserted_into(&ops, &db, "search_index_pending");
        ledger.sort_by_key(|document| document.get_i32("chunk").unwrap());
        assert_eq!(ledger.len(), 2, "one ledger document per 5,000 resources");
        for (n, document) in ledger.iter().enumerate() {
            assert_eq!(document.get_i32("chunk").unwrap(), n as i32);
            assert_eq!(document.get_i32("chunks").unwrap(), 2);
            assert_eq!(
                document.get_i64("entries").unwrap(),
                (LEDGER_CHUNK + SECOND_CHUNK) as i64
            );
        }
        assert_eq!(ledger[0].get_array("refs").unwrap().len(), LEDGER_CHUNK);
        assert_eq!(ledger[1].get_array("refs").unwrap().len(), SECOND_CHUNK);
        assert_eq!(ledger_ref_types(ledger[0]), vec!["Patient"]);
        assert_eq!(ledger_ref_types(ledger[1]), vec!["Observation"]);
        assert_eq!(
            cleared_per_committed_batch(oplog, &backend).await,
            two_chunk_batches(),
            "the step committed the first document's batches, then the second's"
        );
    }

    // The step finished both documents: nothing is left and everything is found.
    assert_eq!(
        ledger_count(&backend).await,
        0,
        "both documents are deleted"
    );
    assert_two_chunk_bundle_indexed(&backend, &tenant).await;
    let step = backend.deferred_index_step_totals().since(&before);
    assert_eq!(
        (step.steps, step.incomplete),
        (1, 0),
        "one step, and a complete one: {step:?}"
    );
    assert_eq!(
        step.rows,
        tenant_row_count(&backend, tenant_id).await,
        "the step wrote every row the store holds"
    );
    assert!(
        captured_step_lines(logs, STEP_LEFT_WORK).is_empty(),
        "a complete step logs no left-work WARN: {:?}",
        captured_step_lines(logs, STEP_LEFT_WORK)
    );
    let done = captured_step_lines(logs, STEP_DONE);
    assert_eq!(done.len(), 1, "one step line: {done:?}");
    assert!(
        done[0].contains(&format!("resources={}", LEDGER_CHUNK + SECOND_CHUNK)),
        "{}",
        done[0]
    );
    drop_two_chunk_db(&backend).await;
}

/// The state of a [`two_chunk_bundle`] whose step finished none of its batches:
/// both ledger documents are still there (chunk 0 of the Patients and chunk 1 of
/// the Observations, as the transaction wrote them), every resource still
/// carries its marker and nothing is found by an ordinary parameter yet.
async fn assert_both_chunks_left(backend: &MongoBackend, tenant: &TenantContext) {
    let tenant_id = tenant.tenant_id().as_str();
    let ledger = ledger_documents_by_chunk(backend).await;
    assert_eq!(
        ledger
            .iter()
            .map(|document| document.get_i32("chunk").unwrap())
            .collect::<Vec<_>>(),
        vec![0, 1],
        "both ledger documents are left"
    );
    assert_eq!(ledger_ref_types(&ledger[0]), vec!["Patient"]);
    assert_eq!(ledger_ref_types(&ledger[1]), vec!["Observation"]);
    assert_eq!(
        marker_count(backend, tenant_id).await,
        (LEDGER_CHUNK + SECOND_CHUNK) as u64,
        "every resource still carries its marker"
    );
    assert_eq!(indexed_count(backend, tenant_id, "Patient").await, 0);
    assert_eq!(indexed_count(backend, tenant_id, "Observation").await, 0);
    assert_eq!(
        two_chunk_search_hits(backend, tenant).await,
        (0, false),
        "nothing is found by an ordinary parameter yet"
    );
}

/// One repair pass with no minimum age, from a second backend on the same
/// database (a restarted server), which must take `documents` ledger documents
/// and clear them all, leaving the whole Bundle indexed.
async fn repair_finishes_the_bundle(
    backend: &MongoBackend,
    tenant: &TenantContext,
    app: &str,
    documents: usize,
    resources: usize,
) {
    let repair = same_db_backend(backend, app).await.unwrap();
    let report = repair
        .repair_deferred_search_index(Duration::ZERO, 10)
        .await
        .unwrap();
    assert_eq!(
        (
            report.examined,
            report.reindexed,
            report.cleared,
            report.failed,
            report.remaining
        ),
        (documents, resources, documents, 0, 0),
        "{report:?}"
    );
    assert_eq!(ledger_count(backend).await, 0);
    assert_two_chunk_bundle_indexed(backend, tenant).await;
    drop_two_chunk_db(backend).await;
}

/// The step's left-work WARN of the test, which must be the only one.
fn left_work_warn(logs: &std::sync::Mutex<Vec<u8>>) -> String {
    let mut lines = captured_step_lines(logs, STEP_LEFT_WORK);
    assert_eq!(lines.len(), 1, "one left-work WARN: {lines:?}");
    lines.remove(0)
}

/// A step cut by the Bundle deadline before its first batch: the transaction
/// has committed both ledger documents, and the loop leaves the chunk in hand
/// and the later one to the repair (`left_chunks` 2). Nothing is searchable by
/// an ordinary parameter yet, the step is an incomplete step, and one repair
/// pass finishes both documents.
#[tokio::test]
async fn a_two_chunk_bundle_cut_before_its_first_batch_leaves_both_documents_to_the_repair() {
    const NAME: &str =
        "a_two_chunk_bundle_cut_before_its_first_batch_leaves_both_documents_to_the_repair";
    let _turn = TWO_CHUNK_TURN.lock().await;
    let Some((_url, backend)) = two_chunk_backend(NAME, "def_two_cut", "def-two-cut", |c| {
        c.bundle_transaction_deadline = Some(Duration::from_millis(1));
    })
    .await
    else {
        return;
    };
    let tenant = create_tenant("def-two-cut");
    let (logs, _guard) = capture_step_logs();
    let before = backend.deferred_index_step_totals();

    let Some(result) =
        process_transaction_or_skip(&backend, &tenant, two_chunk_bundle(), NAME).await
    else {
        return;
    };
    assert_eq!(result.entries.len(), LEDGER_CHUNK + SECOND_CHUNK);

    assert_both_chunks_left(&backend, &tenant).await;
    let step = backend.deferred_index_step_totals().since(&before);
    assert_eq!(
        (step.steps, step.rows, step.incomplete),
        (1, 0, 1),
        "cut before its first batch: {step:?}"
    );
    let warn = left_work_warn(logs);
    for field in ["left_chunks=2", "stopped_at_deadline=true"] {
        assert!(warn.contains(field), "missing {field}: {warn}");
    }

    repair_finishes_the_bundle(
        &backend,
        &tenant,
        "def-two-cut-repair",
        2,
        LEDGER_CHUNK + SECOND_CHUNK,
    )
    .await;
}

/// The first ledger document's batches commit and the second document's first
/// batch fails for good (its `update` fails on each of five attempts): the
/// first document is deleted and the Patients are searchable and unmarked, the
/// second document (`chunk` 1) is kept with its Observations still marked, and
/// the step is an incomplete step with one document left. The failpoint lets the
/// first document's `FIRST_CHUNK_BATCHES` `update` commands through (`skip`),
/// and fails every later one, so the cut falls between the documents without a
/// timer.
#[tokio::test]
async fn a_two_chunk_bundle_whose_second_chunk_fails_keeps_only_the_second_document() {
    const NAME: &str = "a_two_chunk_bundle_whose_second_chunk_fails_keeps_only_the_second_document";
    let _turn = TWO_CHUNK_TURN.lock().await;
    let app = "fp-def-two-second";
    let Some((url, backend)) = two_chunk_backend(NAME, "def_two_second", app, |_| {}).await else {
        return;
    };
    let tenant = create_tenant("def-two-second");
    let tenant_id = tenant.tenant_id().as_str();
    // A catalog `update` of a type's first write would count against `skip`.
    record_missing_fingerprints(&backend).await;
    let Some(fail_point) = FailPoint::enable_at(
        &url,
        app,
        doc! { "failCommands": ["update"], "errorCode": 2 },
        doc! { "skip": FIRST_CHUNK_BATCHES as i64 },
    )
    .await
    else {
        return;
    };
    let (logs, _guard) = capture_step_logs();
    let before = backend.deferred_index_step_totals();

    let result = backend
        .process_transaction(&tenant, two_chunk_bundle(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if lacks_transactions(&result) {
        return;
    }
    let result = result.expect("a committed Bundle is not failed by its post-commit step");
    assert_eq!(result.entries.len(), LEDGER_CHUNK + SECOND_CHUNK);
    // The `skip`ped commands are not counted: what fired is the second
    // document's first batch, on each of its five attempts.
    assert_eq!(
        entered, 5,
        "the second document's first batch is tried five times and no other batch starts"
    );

    // The first document is gone, the second is as the transaction wrote it.
    let ledger = ledger_documents_by_chunk(&backend).await;
    assert_eq!(ledger.len(), 1, "only the second document is left");
    assert_eq!(ledger[0].get_i32("chunk").unwrap(), 1);
    assert_eq!(ledger[0].get_i32("chunks").unwrap(), 2);
    assert_eq!(ledger_ref_types(&ledger[0]), vec!["Observation"]);
    assert_eq!(ledger[0].get_array("refs").unwrap().len(), SECOND_CHUNK);

    // The Patients are indexed and unmarked; the Observations are not.
    assert_eq!(
        indexed_count(&backend, tenant_id, "Patient").await,
        LEDGER_CHUNK
    );
    assert!(marked_ids(&backend, tenant_id, "Patient").await.is_empty());
    assert_eq!(
        patients_by_mrn(&backend, &tenant, &two_chunk_mrn(LEDGER_CHUNK - 1))
            .await
            .len(),
        1,
        "the last Patient of the first document is found"
    );
    assert_eq!(indexed_count(&backend, tenant_id, "Observation").await, 0);
    assert_eq!(
        marked_ids(&backend, tenant_id, "Observation").await.len(),
        SECOND_CHUNK,
        "the second document's resources are still marked"
    );
    assert!(
        !two_chunk_search_hits(&backend, &tenant).await.1,
        "no Observation is found by its code yet"
    );

    let step = backend.deferred_index_step_totals().since(&before);
    assert_eq!(
        (step.steps, step.incomplete),
        (1, 1),
        "an incomplete step: {step:?}"
    );
    assert!(step.rows > 0, "the first document's rows were written");
    let warn = left_work_warn(logs);
    for field in ["left_chunks=1", "stopped_at_deadline=false"] {
        assert!(warn.contains(field), "missing {field}: {warn}");
    }

    repair_finishes_the_bundle(&backend, &tenant, "def-two-second-repair", 1, SECOND_CHUNK).await;
}

/// A batch of the first ledger document fails for good (its `update` fails on
/// each of five attempts): the chunk in hand and the later chunk are both left,
/// so both documents stay, nothing is written, the step is an incomplete step
/// (`left_chunks` 2, not a deadline) and one repair pass finishes both.
#[tokio::test]
async fn a_two_chunk_bundle_whose_first_batch_fails_leaves_both_documents_to_the_repair() {
    const NAME: &str =
        "a_two_chunk_bundle_whose_first_batch_fails_leaves_both_documents_to_the_repair";
    let _turn = TWO_CHUNK_TURN.lock().await;
    let app = "fp-def-two-first";
    let Some((url, backend)) = two_chunk_backend(NAME, "def_two_first", app, |_| {}).await else {
        return;
    };
    let tenant = create_tenant("def-two-first");
    record_missing_fingerprints(&backend).await;
    let Some(fail_point) = FailPoint::enable_at(
        &url,
        app,
        doc! { "failCommands": ["update"], "errorCode": 2 },
        doc! { "times": 100 },
    )
    .await
    else {
        return;
    };
    let (logs, _guard) = capture_step_logs();
    let before = backend.deferred_index_step_totals();

    let result = backend
        .process_transaction(&tenant, two_chunk_bundle(), FhirVersion::default())
        .await;
    let entered = fail_point.off_and_count().await;
    if lacks_transactions(&result) {
        return;
    }
    let result = result.expect("a committed Bundle is not failed by its post-commit step");
    assert_eq!(result.entries.len(), LEDGER_CHUNK + SECOND_CHUNK);
    assert_eq!(
        entered, 5,
        "the first batch is tried five times and no other batch starts"
    );

    assert_both_chunks_left(&backend, &tenant).await;
    let step = backend.deferred_index_step_totals().since(&before);
    assert_eq!(
        (step.steps, step.rows, step.incomplete),
        (1, 0, 1),
        "an incomplete step that wrote nothing: {step:?}"
    );
    let warn = left_work_warn(logs);
    for field in ["left_chunks=2", "stopped_at_deadline=false"] {
        assert!(warn.contains(field), "missing {field}: {warn}");
    }
    assert!(
        warn.contains("Failed to clear the deferred search rows marker"),
        "the WARN carries the last batch error: {warn}"
    );

    repair_finishes_the_bundle(
        &backend,
        &tenant,
        "def-two-first-repair",
        2,
        LEDGER_CHUNK + SECOND_CHUNK,
    )
    .await;
}

// ---------------------------------------------------------------------------
// The ceiling
// ---------------------------------------------------------------------------

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn env_usize(name: &str, default: usize) -> usize {
    env_or(name, &default.to_string())
        .parse()
        .unwrap_or_else(|_| panic!("{name} must be an unsigned integer"))
}

/// A boolean knob: anything but `0` and `false` is on.
fn env_flag(name: &str, default: bool) -> bool {
    !matches!(
        env_or(name, if default { "true" } else { "false" }).as_str(),
        "0" | "false"
    )
}

/// Where a `TooLargeForCache` reason says the Bundle ended: the digits after
/// `Entry ` (`Entry 19766 processing failed: ...`, `Entry 21100 rolled back
/// for eviction ...`), `ledger` for a reason that starts with `Deferred search
/// index ledger write`, `commit` for one that starts with `Commit`, and `na`
/// for anything else. The prefixes are written by `entry_attempt_error`,
/// `ledger_attempt_error` and `lone_eviction_failure` in `storage.rs`; the
/// harness reads them because they are all a `TooLargeForCache` carries (#2037).
fn abort_entry(reason: &str) -> String {
    if reason.starts_with("Deferred search index ledger write") {
        return "ledger".to_string();
    }
    if reason.starts_with("Commit") {
        return "commit".to_string();
    }
    if let Some(at) = reason.find("Entry ") {
        let digits: String = reason[at + "Entry ".len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if !digits.is_empty() {
            return digits;
        }
    }
    "na".to_string()
}

#[test]
fn abort_entry_is_read_from_the_reason() {
    assert_eq!(abort_entry("Entry 19766 processing failed: x"), "19766");
    assert_eq!(
        abort_entry("Entry 21100 rolled back for eviction while the Bundle ran alone; x"),
        "21100"
    );
    assert_eq!(
        abort_entry("Commit rolled back for eviction while the Bundle ran alone; x"),
        "commit"
    );
    // The ledger is written before the commit, and is no entry (#2037).
    assert_eq!(
        abort_entry("Deferred search index ledger write failed: x"),
        "ledger"
    );
    assert_eq!(
        abort_entry(
            "Deferred search index ledger write rolled back for eviction while the Bundle ran \
             alone; not replayed: Deferred search index ledger write failed: x"
        ),
        "ledger"
    );
    assert_eq!(abort_entry("x"), "na");
}

/// One way of running the ceiling Bundle. The first two are the pair #2030
/// measured; the other two isolate where the native deferred transaction
/// differs from an offloaded one (#1975).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CeilingVariant {
    /// Never defers: the rows are written inside the transaction.
    Inline,
    /// The default threshold: resources, history, markers and a ledger in the
    /// transaction; the rows after the commit.
    Deferred,
    /// `Deferred` with `missing_metadata=false`: no `missing_params` or
    /// fingerprint on any resource and no `idx_resources_missing_params`. It
    /// stands in for a deferred transaction that writes no missing metadata.
    DeferredNoMetadata,
    /// Search offloaded: the transaction holds the resource and its history.
    Offloaded,
}

impl CeilingVariant {
    const NAMES: &'static str = "inline, deferred, deferred_no_metadata, offloaded";

    fn parse(name: &str) -> Self {
        match name {
            "inline" => Self::Inline,
            "deferred" => Self::Deferred,
            "deferred_no_metadata" => Self::DeferredNoMetadata,
            "offloaded" => Self::Offloaded,
            other => panic!(
                "HFS_TEST_DEFERRED_CEILING_VARIANTS names an unknown variant {other:?}; \
                 use a comma-separated list of: {}",
                Self::NAMES
            ),
        }
    }

    fn parse_list(list: &str) -> Vec<Self> {
        let variants: Vec<Self> = list
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(Self::parse)
            .collect();
        assert!(
            !variants.is_empty(),
            "HFS_TEST_DEFERRED_CEILING_VARIANTS is empty; use a comma-separated list of: {}",
            Self::NAMES
        );
        variants
    }

    fn label(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Deferred => "deferred",
            Self::DeferredNoMetadata => "deferred_no_metadata",
            Self::Offloaded => "offloaded",
        }
    }

    /// True for the variants whose rows are written after the commit.
    fn defers(self) -> bool {
        matches!(self, Self::Deferred | Self::DeferredNoMetadata)
    }

    fn configure(self, config: &mut MongoBackendConfig) {
        match self {
            Self::Inline => config.transaction_bundle_deferred_index_entries = Some(0),
            Self::Deferred => config.transaction_bundle_deferred_index_entries = None,
            Self::DeferredNoMetadata => {
                config.transaction_bundle_deferred_index_entries = None;
                config.missing_metadata = false;
            }
            Self::Offloaded => {
                config.transaction_bundle_deferred_index_entries = Some(0);
                config.search_offloaded = true;
            }
        }
    }
}

/// A backend built directly (`build_backend` caps the pool at 4) on its own
/// database of `url`'s server, with the default gate and no deadline unless
/// `configure` sets one, so the only differences between variants are the ones
/// they set.
fn ceiling_config(
    url: &str,
    label: &str,
    configure: impl FnOnce(&mut MongoBackendConfig),
) -> MongoBackendConfig {
    let mut config = MongoBackendConfig {
        connection_string: url.to_string(),
        database_name: build_test_database_name(&format!("ceiling_{label}")),
        max_connections: Some(32),
        data_dir: Some(repo_data_dir()),
        index_build: IndexBuildMode::Inline,
        bundle_transaction_deadline: None,
        ..Default::default()
    };
    configure(&mut config);
    config
}

fn bson_f64(value: Option<&Bson>) -> f64 {
    match value {
        Some(Bson::Int32(v)) => f64::from(*v),
        Some(Bson::Int64(v)) => *v as f64,
        Some(Bson::Double(v)) => *v,
        _ => f64::NAN,
    }
}

/// Keys per index, from `validate` (`keysPerIndex`). `full` is cheap at the
/// probe's few hundred documents. Empty, with a note on stderr, if the server
/// does not report it.
async fn index_keys(db: &mongodb::Database, collection: &str) -> Vec<(String, i64)> {
    let reply = match db
        .run_command(doc! { "validate": collection, "full": true })
        .await
    {
        Ok(reply) => reply,
        Err(err) => {
            eprintln!("DEFERRED_CEILING_PROBE validate {collection} failed: {err}");
            return Vec::new();
        }
    };
    match reply.get_document("keysPerIndex") {
        Ok(keys) => keys
            .iter()
            .map(|(name, count)| (name.clone(), bson_f64(Some(count)) as i64))
            .collect(),
        Err(_) => {
            eprintln!("DEFERRED_CEILING_PROBE validate {collection} reported no keysPerIndex");
            Vec::new()
        }
    }
}

/// `(count, avg bytes)` of the tenant's documents in `collection`, and for
/// `resources` also how many carry a `missing_params` array and its average
/// length.
async fn probe_stats(db: &mongodb::Database, collection: &str, tenant: &str) -> [f64; 4] {
    let mut cursor = db
        .collection::<Document>(collection)
        .aggregate([
            doc! { "$match": { "tenant_id": tenant } },
            doc! { "$group": {
                "_id": Bson::Null,
                "count": { "$sum": 1 },
                "with_missing_params": {
                    "$sum": { "$cond": [{ "$isArray": "$missing_params" }, 1, 0] }
                },
                "avg_missing_params": {
                    "$avg": { "$size": { "$ifNull": ["$missing_params", Bson::Array(Vec::new())] } }
                },
                "avg_bytes": { "$avg": { "$bsonSize": "$$ROOT" } },
            } },
        ])
        .await
        .expect("aggregate");
    let group = cursor
        .try_next()
        .await
        .expect("aggregate cursor")
        .unwrap_or_default();
    [
        bson_f64(group.get("count")),
        bson_f64(group.get("with_missing_params")),
        bson_f64(group.get("avg_missing_params")),
        bson_f64(group.get("avg_bytes")),
    ]
}

/// The write-set probe: one copy of the fixture (267 entries) through each of
/// four modes, then what the transaction left behind, counted as index keys per
/// resource. Cheap and deterministic, unlike the ceiling, so it shows whether a
/// change moved the write set before a long run shows what that did to the
/// ceiling. `deferred_txn` cuts the post-commit step with a 1 ms deadline, so
/// its documents are the ones the transaction wrote; `deferred_no_metadata` is
/// the same with `missing_metadata=false`, for reference.
async fn run_ceiling_probe(url: &str, fixture: &Value) {
    let tenant = create_tenant("ceiling");
    for mode in [
        "inline",
        "deferred_txn",
        "deferred_no_metadata",
        "offloaded",
    ] {
        let config = ceiling_config(url, &format!("probe_{mode}"), |config| match mode {
            "inline" => config.transaction_bundle_deferred_index_entries = Some(0),
            "deferred_txn" | "deferred_no_metadata" => {
                config.transaction_bundle_deferred_index_entries = Some(1);
                config.bundle_transaction_deadline = Some(Duration::from_millis(1));
                config.missing_metadata = mode != "deferred_no_metadata";
            }
            _ => {
                config.transaction_bundle_deferred_index_entries = Some(0);
                config.search_offloaded = true;
            }
        });
        let backend = MongoBackend::new(config).unwrap();
        backend.initialize().await.unwrap();
        let entries = super::transaction_bundle_load::bundle_entries(fixture, 1);
        let count = entries.len();
        backend
            .process_transaction(&tenant, entries, FhirVersion::default())
            .await
            .unwrap_or_else(|err| panic!("the probe Bundle ({mode}) commits: {err}"));

        let db = raw_db(&backend).await;
        let [
            resources,
            with_missing_params,
            avg_missing_params,
            avg_resource_bytes,
        ] = probe_stats(&db, "resources", "ceiling").await;
        let [history, _, _, avg_history_bytes] =
            probe_stats(&db, "resource_history", "ceiling").await;
        let resource_keys = index_keys(&db, "resources").await;
        let history_keys = index_keys(&db, "resource_history").await;
        let keys_of = |keys: &[(String, i64)], name: &str| {
            keys.iter()
                .find(|(index, _)| index == name)
                .map_or(0.0, |(_, count)| *count as f64)
        };
        let per_resource = |keys: f64| {
            if resources > 0.0 {
                keys / resources
            } else {
                f64::NAN
            }
        };
        let missing_keys = per_resource(keys_of(&resource_keys, "idx_resources_missing_params"));
        let fp_keys = per_resource(keys_of(&resource_keys, "idx_resources_missing_params_fp"));
        let all_resource_keys =
            per_resource(resource_keys.iter().map(|(_, count)| *count as f64).sum());
        let all_history_keys = if history > 0.0 {
            history_keys
                .iter()
                .map(|(_, count)| *count as f64)
                .sum::<f64>()
                / history
        } else {
            f64::NAN
        };
        let rows = count_docs(&backend, "search_index", doc! { "tenant_id": "ceiling" }).await;
        let markers = marker_count(&backend, "ceiling").await;
        let ledger = ledger_count(&backend).await;

        println!(
            "DEFERRED_CEILING_PROBE mode={mode} entries={count} resources={resources:.0} \
             with_missing_params={with_missing_params:.0} \
             avg_missing_params={avg_missing_params:.1} \
             missing_keys_per_resource={missing_keys:.2} fp_keys_per_resource={fp_keys:.2} \
             resource_keys_per_resource={all_resource_keys:.2} \
             avg_resource_bytes={avg_resource_bytes:.0} avg_history_bytes={avg_history_bytes:.0} \
             rows_per_entry={:.1} markers={markers} ledger={ledger}",
            rows as f64 / count as f64
        );
        let list = |keys: &[(String, i64)]| {
            keys.iter()
                .map(|(name, count)| format!("{name}:{count}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        println!(
            "DEFERRED_CEILING_PROBE_INDEXES mode={mode} history_keys_per_resource={all_history_keys:.2} \
             resources=[{}] resource_history=[{}]",
            list(&resource_keys),
            list(&history_keys)
        );
        if matches!(mode, "deferred_txn" | "deferred_no_metadata") {
            assert!(
                markers > 0,
                "{mode}: the post-commit step was meant to be cut by the 1 ms deadline, \
                 so the documents would be as the transaction wrote them"
            );
        }

        db.drop().await.expect("drop the probe database");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// #1975: the size of Bundle a lone transaction can hold, per way of running it,
/// against a small WiredTiger cache. Ignored by default.
///
/// One synthetic Bundle of `COPIES` copies of the US Core fixture
/// `hfs/tests/inferno/uscore_bundle_patient_85.json` (267 entries each, so 15
/// copies are 4,005 entries) goes through one backend per variant, each on its
/// own database (dropped afterwards, with a 5 s pause) of a mongo:7.0 replica
/// set started with `--wiredTigerCacheSizeGB` (0.5 by default). Variants:
/// - `inline`: never defers; expected `TooLargeForCache` (as in #1895).
/// - `deferred`: the default threshold, the gate's room of 4,000 entries;
///   expected to commit, its rows written afterwards.
/// - `deferred_no_metadata`: `deferred` with `missing_metadata=false`, so no
///   resource carries `missing_params` or its fingerprint.
/// - `offloaded`: search offloaded, so the transaction holds only the
///   resources and their history (the `mongodb-elasticsearch` leg's write set).
///
/// Before the variants, a write-set probe (`PROBE`) sends one copy through
/// `inline`, `deferred_txn` (the deferral with its post-commit step cut, so the
/// documents are as the transaction wrote them), `deferred_no_metadata` and
/// `offloaded`, and counts index keys per resource with `validate`. It takes
/// under two minutes.
///
/// Output, one line each:
/// - `DEFERRED_CEILING_PROBE mode=.. entries=.. resources=.. with_missing_params=..
///   avg_missing_params=.. missing_keys_per_resource=.. fp_keys_per_resource=..
///   resource_keys_per_resource=.. avg_resource_bytes=.. avg_history_bytes=..
///   rows_per_entry=.. markers=.. ledger=..`, and a
///   `DEFERRED_CEILING_PROBE_INDEXES` line with the raw keys per index.
/// - `DEFERRED_CEILING variant=.. wt_cache_gb=.. entries=.. outcome=.. cause=..
///   abort_entry=.. secs=.. entries_per_s=.. resources=.. rows=.. ledger=..
///   markers=.. wt_rollbacks=.. step_s=..`. `outcome` is `ok`, `too_large`,
///   `transient` or `other:..`; `abort_entry` is the entry the transaction ended
///   at (or `ledger`, or `commit`, or `na` for a committed Bundle);
///   `entries_per_s` is the
///   entries written, up to the abort, per second; `step_s` is the post-commit
///   step's own time (the part of `secs` that is not the transaction), or `na`
///   when no step ran (#2036).
///
/// Run with:
/// `cargo test -p helios-persistence --features mongodb --test mongodb_tests
/// deferred_indexing_raises_the_lone_bundle_ceiling -- --ignored --nocapture`
///
/// Speed depends on the load of the host. Measured on a shared 12-core host
/// with a debug build: a committing 4,005-entry Bundle ran at 48-54 entries per
/// second (74.1 s, 79.9 s and 83.7 s), and the variants that aborted ran at
/// 51-401 entries per second up to the abort, so an aborting variant took about
/// 90-245 s at 2 GB. A 28,035-entry Bundle (105 copies) that committed at 2 GB,
/// rows included, took 351.1 s and 347.5 s in two runs (79.9 and 80.7 entries
/// per second); the first whole test took 553 s. Raise `TXN_LIFETIME_SECS` (7200 for a run that may last longer than the
/// default 900 s) or the variant ends at the server's transaction lifetime
/// instead of at the cache. Run those in the background.
///
/// `abort_entry` is accurate to about one create chunk
/// (`BUNDLE_CREATE_CHUNK_ENTRIES`, 100 entries): a failed chunk is charged to the
/// entry the server names, or else to its first entry, so it can read up to 99
/// entries low (`bundle_creates.rs`, Attribution). A failure while the ledger is
/// written reads as `abort_entry=ledger` (#2037); it read as
/// `abort_entry=<entries>` for a 388 (`ledger_attempt_error` passed the entry
/// count as an entry index) and as `abort_entry=commit` for an eviction
/// rollback, before. A ledger abort counts all the entries as written.
/// A `transient` outcome also prints a `DEFERRED_CEILING_TRANSIENT` line with
/// the last attempt's reason.
///
/// Env knobs (defaults in parentheses):
/// - `HFS_TEST_DEFERRED_CEILING_WT_CACHE_GB` ("0.5"): `--wiredTigerCacheSizeGB`.
/// - `HFS_TEST_DEFERRED_CEILING_COPIES` (15): fixture copies in the Bundle.
/// - `HFS_TEST_DEFERRED_CEILING_VARIANTS` ("inline,deferred"): the variants to
///   run, in order.
/// - `HFS_TEST_DEFERRED_CEILING_PROBE` ("true"): run the write-set probe first.
/// - `HFS_TEST_DEFERRED_CEILING_TXN_LIFETIME_SECS` (900): mongod's
///   `transactionLifetimeLimitSeconds`.
/// - `HFS_TEST_DEFERRED_CEILING_MONGODB_URL`: an external replica set; no
///   container is started and the cache size is whatever that server has.
/// - `HFS_TEST_DEFERRED_CEILING_EXPECT_INLINE_ABORT` ("true"): assert the inline
///   run ends `TooLargeForCache`; with "false" any inline outcome is accepted
///   (for a cache large enough that the inline Bundle fits).
/// - `HFS_TEST_DEFERRED_CEILING_EXPECT_COMMIT` ("true"): assert that every
///   other variant commits (a deferred one with its rows written, its ledger
///   cleared and no marker left; the offloaded one with no rows); with "false"
///   any outcome is accepted, for finding where a variant aborts. Whatever the
///   outcome, an aborted Bundle must leave no resource, ledger or marker.
///
/// Every assertion is checked after all variants have run, so a long run still
/// prints every line.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "#1975 ceiling harness; run with --ignored"]
async fn deferred_indexing_raises_the_lone_bundle_ceiling() {
    let cache_gb = env_or("HFS_TEST_DEFERRED_CEILING_WT_CACHE_GB", "0.5");
    let copies = env_usize("HFS_TEST_DEFERRED_CEILING_COPIES", 15);
    let expect_inline_abort = env_flag("HFS_TEST_DEFERRED_CEILING_EXPECT_INLINE_ABORT", true);
    let expect_commit = env_flag("HFS_TEST_DEFERRED_CEILING_EXPECT_COMMIT", true);
    let probe = env_flag("HFS_TEST_DEFERRED_CEILING_PROBE", true);
    let txn_lifetime = env_usize("HFS_TEST_DEFERRED_CEILING_TXN_LIFETIME_SECS", 900);
    let variants = CeilingVariant::parse_list(&env_or(
        "HFS_TEST_DEFERRED_CEILING_VARIANTS",
        "inline,deferred",
    ));

    // Keep the container alive (and removed on drop) for the whole test.
    let _container;
    let (url, cache_label) = match std::env::var("HFS_TEST_DEFERRED_CEILING_MONGODB_URL") {
        Ok(url) => (url, "external".to_string()),
        Err(_) => {
            // Mirrors transaction_bundle_load.rs: mongo:7.0, single-member rs0,
            // a transaction lifetime of `txn_lifetime` seconds.
            let lifetime = format!("transactionLifetimeLimitSeconds={txn_lifetime}");
            let started = shared_mongo::start_dedicated_replica_set(
                cache_gb.as_str(),
                &["--oplogSize", "1024", "--setParameter", lifetime.as_str()],
            )
            .await;
            let (container, url) = match started {
                Ok(started) => started,
                Err(shared_mongo::DedicatedMongodError::NotStarted(err)) => {
                    eprintln!("skip: could not start a Mongo container: {err}");
                    return;
                }
                Err(shared_mongo::DedicatedMongodError::NoAddress(err)) => {
                    panic!("container address: {err:?}")
                }
            };
            _container = container;
            (url, cache_gb.clone())
        }
    };

    let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../hfs/tests/inferno/uscore_bundle_patient_85.json");
    let fixture: Value =
        serde_json::from_str(&std::fs::read_to_string(fixture_path).expect("read fixture"))
            .expect("parse fixture");

    if probe {
        run_ceiling_probe(&url, &fixture).await;
    }

    let tenant = create_tenant("ceiling");
    let mut failures: Vec<String> = Vec::new();
    for variant in variants {
        let label = variant.label();
        let backend = MongoBackend::new(ceiling_config(&url, label, |config| {
            variant.configure(config)
        }))
        .unwrap();
        backend.initialize().await.unwrap();
        assert_eq!(
            backend.deferred_search_index_min_entries(),
            variant.defers().then_some(4000),
            "{label}: the resolved deferral threshold"
        );

        let entries = super::transaction_bundle_load::bundle_entries(&fixture, copies);
        let entry_count = entries.len();
        assert!(
            !variant.defers() || entry_count >= 4000,
            "{copies} copies are {entry_count} entries, below the 4,000 of the default threshold"
        );

        let before = super::transaction_bundle_load::eviction_rollbacks(&url).await;
        let step_before = backend.deferred_index_step_totals();
        let started = Instant::now();
        let result = backend
            .process_transaction(&tenant, entries, FhirVersion::default())
            .await;
        let secs = started.elapsed().as_secs_f64();
        // The post-commit step's own time (#2036), from the backend's totals:
        // `na` when no step ran (a variant that does not defer, or a Bundle
        // that aborted before it).
        let step = backend.deferred_index_step_totals().since(&step_before);
        let step_s = if step.steps > 0 {
            format!("{:.1}", step.elapsed.as_secs_f64())
        } else {
            "na".to_string()
        };

        // Words only, so the line stays `key=value` separated by spaces.
        let words = |text: String| text.split_whitespace().collect::<Vec<_>>().join("_");
        let (outcome, cause, abort) = match &result {
            Ok(_) => ("ok".to_string(), "na".to_string(), "na".to_string()),
            Err(TransactionError::TooLargeForCache { cause, reason, .. }) => (
                "too_large".to_string(),
                words(cause.to_string()),
                abort_entry(reason),
            ),
            Err(TransactionError::Transient { attempts, reason }) => {
                // Why the replays ran out, which the line itself does not say.
                eprintln!("DEFERRED_CEILING_TRANSIENT attempts={attempts} reason={reason}");
                (
                    "transient".to_string(),
                    "na".to_string(),
                    abort_entry(reason),
                )
            }
            Err(other) => (
                words(format!("other:{other}")),
                "na".to_string(),
                "na".to_string(),
            ),
        };
        // The entries written up to the end, for the rate: all of them for a
        // committed Bundle or one that aborted at the ledger (written after the
        // last entry), the abort entry for one that aborted at an entry, and
        // none (`na`) for a commit or an outcome with no abort entry.
        let written = abort
            .parse::<usize>()
            .ok()
            .or((outcome == "ok" || abort == "ledger").then_some(entry_count));
        let entries_per_s = written.map_or_else(
            || "na".to_string(),
            |written| format!("{:.1}", written as f64 / secs),
        );
        let tenant_filter = doc! { "tenant_id": "ceiling" };
        let resources = count_docs(&backend, "resources", tenant_filter.clone()).await;
        let rows = count_docs(&backend, "search_index", tenant_filter).await;
        let ledger = ledger_count(&backend).await;
        let markers = marker_count(&backend, "ceiling").await;
        let rollbacks = super::transaction_bundle_load::eviction_rollbacks(&url).await - before;

        println!(
            "DEFERRED_CEILING variant={label} wt_cache_gb={cache_label} entries={entry_count} \
             outcome={outcome} cause={cause} abort_entry={abort} secs={secs:.1} \
             entries_per_s={entries_per_s} resources={resources} rows={rows} ledger={ledger} \
             markers={markers} wt_rollbacks={rollbacks} step_s={step_s}"
        );

        if outcome != "ok" && (resources != 0 || ledger != 0 || markers != 0) {
            failures.push(format!(
                "{label}: an aborted Bundle left resources={resources} ledger={ledger} \
                 markers={markers}"
            ));
        }
        if variant == CeilingVariant::Inline {
            if expect_inline_abort && outcome != "too_large" {
                failures.push(format!(
                    "inline: the Bundle should not fit this cache: {outcome}"
                ));
            }
        } else if expect_commit {
            if outcome != "ok" {
                failures.push(format!("{label}: the Bundle should commit: {outcome}"));
            } else if variant.defers() {
                if rows == 0 {
                    failures.push(format!("{label}: the rows were not written"));
                }
                if ledger != 0 || markers != 0 {
                    failures.push(format!(
                        "{label}: left ledger={ledger} markers={markers} after the step"
                    ));
                }
            } else if rows != 0 {
                failures.push(format!("{label}: an offloaded Bundle wrote {rows} rows"));
            }
        }

        raw_db(&backend)
            .await
            .drop()
            .await
            .expect("drop the variant's database");
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// The WiredTiger cache the server at `url` runs with, in GB, for the report
/// lines.
async fn wt_cache_gb(url: &str) -> String {
    let client = raw_test_client(url).await.expect("raw client");
    let status = client
        .database("admin")
        .run_command(doc! {"serverStatus": 1})
        .await
        .expect("serverStatus");
    let bytes = status
        .get_document("wiredTiger")
        .and_then(|w| w.get_document("cache"))
        .map(|cache| bson_f64(cache.get("maximum bytes configured")))
        .unwrap_or(f64::NAN);
    format!("{:.2}", bytes / (1024.0 * 1024.0 * 1024.0))
}

/// #2036: the post-commit step of ONE deferred Bundle, timed on its own. The
/// ceiling harness above times the whole `process_transaction` call, which is
/// the transaction and the step together and cannot be split. This reads the
/// step's own time from `MongoBackend::deferred_index_step_totals` and prints
/// one line:
///
/// `DEFERRED_STEP entries=.. rows=.. bundle_s=.. step_s=.. txn_s=.. rows_per_s=..
/// wt_cache_gb=..`
///
/// `bundle_s` is the whole call, `step_s` the step's own time (the rows written
/// after the commit, before the call returns), `txn_s` is `bundle_s - step_s`
/// (the transaction and everything else the call does), `rows` the rows the
/// step wrote and `rows_per_s` is `rows / step_s`. `wt_cache_gb` is what the
/// server reports for its WiredTiger cache.
///
/// The Bundle is copies of the ceiling harness's fixture (the US Core Patient
/// 85 Bundle, 267 entries and about 16 rows per entry each), so its rows per
/// entry are comparable with `DEFERRED_CEILING`. The backend is built as the
/// ceiling's `deferred` variant is: the default threshold (4,000 entries), 32
/// connections and no Bundle deadline, so the step runs to its end. Ignored: a
/// 30,000-entry Bundle takes over a minute, and it needs more cache than the
/// usual test mongod has, so run it by itself:
///
/// ```bash
/// HFS_TEST_MONGODB_URL='mongodb://localhost:27018/?directConnection=true' \
///   cargo test -p helios-persistence --features mongodb --test mongodb_tests \
///   the_post_commit_step_of_one_deferred_bundle_is_timed_on_its_own \
///   -- --ignored --nocapture
/// ```
///
/// `HFS_TEST_DEFERRED_STEP_ENTRIES` (default 6,000) is the Bundle's size,
/// rounded up to whole fixture copies; the line prints the real count. It must
/// reach the 4,000-entry threshold. A Bundle the server cannot commit fails the
/// test with the server's error instead of printing a line: on a mongod with
/// `--wiredTigerCacheSizeGB 0.25`, 4,005 to 4,539 entries commit, from 5,073
/// the Bundle is rolled back as `TooLargeForCache` (for cache overflow while the
/// ledger is written; 6,141 entries too), and at 30,171 the write set is
/// refused while the entries are written (entry 12,729). A server whose
/// `transactionLifetimeLimitSeconds` (60 by default) is shorter than the
/// Bundle's transaction rolls it back with a transient error instead. The
/// default of 6,000 is the size of the Bundle the README's lag figure is
/// about, which needs a larger cache than the 0.25 GB of the usual test mongod.
/// On a mongod with `--wiredTigerCacheSizeGB 2` and `--oplogSize 128`, 4,005,
/// 6,141 and 30,171 entries all committed, three runs each, with steps of 6.8 s,
/// 10.4-16.8 s and 57.3-64.1 s (the README has the lines).
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "#2036 measurement; run alone with --ignored --nocapture"]
async fn the_post_commit_step_of_one_deferred_bundle_is_timed_on_its_own() {
    const NAME: &str = "the_post_commit_step_of_one_deferred_bundle_is_timed_on_its_own";
    let Some(url) = shared_mongo::connection_string().await else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let wanted = env_usize("HFS_TEST_DEFERRED_STEP_ENTRIES", 6_000);

    let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../hfs/tests/inferno/uscore_bundle_patient_85.json");
    let fixture: Value =
        serde_json::from_str(&std::fs::read_to_string(fixture_path).expect("read fixture"))
            .expect("parse fixture");
    let per_copy = fixture["entry"].as_array().expect("entry array").len();
    let copies = wanted.div_ceil(per_copy).max(1);

    let backend = MongoBackend::new(ceiling_config(&url, "step", |config| {
        CeilingVariant::Deferred.configure(config)
    }))
    .unwrap();
    backend.initialize().await.unwrap();
    let threshold = backend
        .deferred_search_index_min_entries()
        .expect("the deferral is on");
    let entries = super::transaction_bundle_load::bundle_entries(&fixture, copies);
    let entry_count = entries.len();
    assert!(
        entry_count >= threshold,
        "{wanted} entries ({copies} copies, {entry_count} entries) are below the threshold of \
         {threshold}: raise HFS_TEST_DEFERRED_STEP_ENTRIES"
    );

    let tenant = create_tenant("def-step");
    let tenant_id = tenant.tenant_id().as_str();
    let before = backend.deferred_index_step_totals();
    let started = Instant::now();
    let result = backend
        .process_transaction(&tenant, entries, FhirVersion::default())
        .await;
    let bundle_s = started.elapsed().as_secs_f64();
    if lacks_transactions(&result) {
        return;
    }
    result.unwrap_or_else(|e| {
        panic!(
            "the {entry_count}-entry Bundle did not commit: {e:?}\n\
             (`TooLargeForCache` means this server's WiredTiger cache is too small for a \
             Bundle of this size even with its search rows deferred: lower \
             HFS_TEST_DEFERRED_STEP_ENTRIES)"
        )
    });
    let step = backend.deferred_index_step_totals().since(&before);

    let step_s = step.elapsed.as_secs_f64();
    let rows_per_s = step.rows as f64 / step_s;
    println!(
        "DEFERRED_STEP entries={entry_count} rows={} bundle_s={bundle_s:.1} step_s={step_s:.1} \
         txn_s={:.1} rows_per_s={rows_per_s:.0} wt_cache_gb={}",
        step.rows,
        bundle_s - step_s,
        wt_cache_gb(&url).await
    );

    let in_store = count_docs(&backend, "search_index", doc! { "tenant_id": tenant_id }).await
        + count_docs(
            &backend,
            "search_index_contained",
            doc! { "tenant_id": tenant_id },
        )
        .await;
    let (ledger, markers) = (
        ledger_count(&backend).await,
        marker_count(&backend, tenant_id).await,
    );
    raw_db(&backend)
        .await
        .drop()
        .await
        .expect("drop the test database");
    assert_eq!((step.steps, step.incomplete), (1, 0), "{step:?}");
    assert_eq!(step.rows, in_store, "the step wrote every row of the store");
    assert_eq!((ledger, markers), (0, 0), "nothing is left to the repair");
}

/// #2031 on a real cache: one Patient whose rows alone overflow the test
/// mongod's WiredTiger cache (`--wiredTigerCacheSizeGB 0.25`), next to four
/// Observations. Its batch transaction is refused by the server as too large
/// for the cache, with no failpoint, and it cannot be made smaller: it fails
/// alone, naming itself, and the Observations are written (by the repair, the
/// live step having stopped at the chunk that did not finish). Ignored: it
/// pushes the shared mongod's cache to its limit, so run it by itself:
///
/// ```bash
/// cargo test -p helios-persistence --features mongodb --test mongodb_tests \
///   a_resource_whose_rows_overflow_the_real_cache_fails_alone -- --ignored --nocapture
/// ```
///
/// `HFS_TEST_DEFERRED_BIG_IDENTIFIERS` (default 80,000) is the Patient's
/// identifiers, about one row each. A resource is capped at 16 MB of BSON, so
/// a cache larger than the harness's cannot be overflowed by one resource; the
/// test then says that the Patient fit and prints what it measured.
#[tokio::test]
#[ignore = "#2031: fills the test mongod's WiredTiger cache; run alone with --ignored --nocapture"]
async fn a_resource_whose_rows_overflow_the_real_cache_fails_alone() {
    const NAME: &str = "a_resource_whose_rows_overflow_the_real_cache_fails_alone";
    let Some(backend) = deferred_backend(
        "def_real_overflow",
        "def-real-overflow",
        Some(THRESHOLD),
        |_| {},
    )
    .await
    else {
        eprintln!("Skipping {NAME} (requires Docker or HFS_TEST_MONGODB_URL)");
        return;
    };
    let tenant = create_tenant("def-real-overflow");
    let tenant_id = tenant.tenant_id().as_str();
    let identifiers = env_usize("HFS_TEST_DEFERRED_BIG_IDENTIFIERS", 80_000);
    let mut entries = vec![post(
        "Patient",
        heavy_patient("big", identifiers),
        "urn:uuid:def-real-big",
    )];
    for n in 0..4 {
        entries.push(post(
            "Observation",
            observation_json("Patient/def-real", n),
            &format!("urn:uuid:def-real-{n}"),
        ));
    }

    let started = Instant::now();
    let Some(result) = process_transaction_or_skip(&backend, &tenant, entries, NAME).await else {
        return;
    };
    let live_secs = started.elapsed().as_secs_f64();
    let stored = located(&result);
    let big = stored[0].clone();
    let rows = row_counts(&backend, tenant_id, &big.0, &big.1).await;
    eprintln!(
        "{NAME}: {identifiers} identifiers, live step {live_secs:.1} s, the Patient has {rows:?} \
         rows, {} markers, {} ledger documents",
        marker_count(&backend, tenant_id).await,
        ledger_count(&backend).await
    );
    assert_eq!(
        marked_ids(&backend, tenant_id, "Patient").await,
        vec![big.1.clone()],
        "the Patient fitted the cache after all: raise HFS_TEST_DEFERRED_BIG_IDENTIFIERS \
         (rows written: {rows:?})"
    );
    assert_eq!(
        rows,
        (0, 0),
        "the Patient has no rows: its transaction was refused"
    );

    let started = Instant::now();
    let report = backend
        .repair_deferred_search_index(Duration::ZERO, 10)
        .await
        .expect("repair pass");
    eprintln!(
        "{NAME}: repair pass {:.1} s: {report:?}",
        started.elapsed().as_secs_f64()
    );
    assert_eq!(
        (
            report.examined,
            report.reindexed,
            report.cleared,
            report.failed
        ),
        (1, 4, 0, 1),
        "{report:?}"
    );
    let ledger = the_ledger_document(&backend).await;
    let last_error = ledger.get_str("last_error").unwrap();
    eprintln!("{NAME}: last_error: {last_error}");
    assert!(
        last_error.contains(&format!("{}/{}", big.0, big.1))
            && last_error.contains("too large for one transaction"),
        "{last_error}"
    );
    for observation in &stored[1..] {
        assert!(
            row_counts(&backend, tenant_id, &observation.0, &observation.1)
                .await
                .0
                > 0,
            "the Observations are indexed"
        );
    }
}
