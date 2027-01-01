# MongoDB schema version

HFS records its MongoDB schema version in the `schema_version` collection of each database it initializes. Since #2352 a build refuses to start on a database that records a newer version than its own, and there is no override. This page describes the record, what each version adds, and how to roll back to an older build on purpose.

## The schema_version record

The collection holds exactly one document:

```javascript
{ _id: "schema_version", version: 18, search_indexes: { generation: 9, completed_at: ISODate("..."), contained_rows_moved: true, references_normalized: true } }
```

`search_indexes.empty_at_generation` appears only before the first build records a generation. `search_indexes.reference_normalize_last_id` holds the resume point, per collection, of the version 17 reference backfill while it runs; `search_indexes.references_normalized` is set when it finishes.

Every boot of a build from #2352 on does this, in order:

- It reads `version`. Any whole number counts, a mongosh double included.
- If the value is above the build's `SCHEMA_VERSION`, startup fails before anything is written. The error names the database and both versions, for example "MongoDB database 'helios' has schema_version 17, newer than the 16 this HFS build supports: the database was written by a newer HFS".
- Otherwise it runs every schema step: it creates its collections and indexes and drops the indexes a later version replaced. It does this on every boot, not only for versions above the recorded one, and each step changes nothing when its result already exists.
- Then it sets `version` to its own `SCHEMA_VERSION` unless the document already records a newer one. A build from #2352 on never lowers the recorded version. A build from before it records its own version, lower or not; see [Rolling back to an older build](#rolling-back-to-an-older-build).

No step rewrites documents.

`version` and `search_indexes.generation` are separate records. `version` is what the startup check compares. `search_indexes.generation` tells the `search_index` builder which value indexes it built; a build sets it to its own generation, up or down, with no check; see [Downgrading](search-indexes.md#downgrading). Lowering `version` does not change the generation, and the generation rollback scripts do not change `version`.

A database audit sink with its own MongoDB database (`HFS_AUDIT_MONGODB_DATABASE` or `HFS_AUDIT_DATABASE_URL` set) is initialized the same way and has its own `schema_version` document.

## Schema versions

Version 4 is the first MongoDB schema; a database with no record counts as 0. Every later version adds collections or indexes or replaces an index, and none rewrites documents.

MongoDB keeps every index current on writes whichever build runs. An older build ignores indexes and collections it does not know, and an unknown index costs only its write overhead. Dropping one is optional; the newer build creates it again at its next start (one index build, at boot). The last column also names the behaviour that goes with an object, where an older build lacks it.

| Version | Adds or changes | First release | An older build without it |
|---|---|---|---|
| 4 | `resources`, `resource_history`, `search_index` and their indexes | v0.2.0 | – |
| 5 | `user_settings` (web UI settings), `idx_user_settings_key` | v0.2.2 | ignores it |
| 6 | `tenants` (tenant registry), `idx_tenants_id` | v0.2.2 | ignores it |
| 7 | `$bulk-submit` job store: `bulk_submissions`, `bulk_manifests`, `bulk_entry_results`, `bulk_submission_changes`, `bulk_submit_files` and their indexes | v0.2.2 | v0.2.0 and v0.2.1 have no MongoDB `$bulk-submit` store and ignore them |
| 8 | `idx_bulk_submit_files_manifest` (artifact identity under its manifest) replaces `idx_bulk_submit_files_part` | v0.2.2 | v0.2.0 and v0.2.1 have no `$bulk-submit` store and ignore it; no release records 7 to 9. An unreleased build at 7 would create the unique `idx_bulk_submit_files_part` again, which cannot be built if two manifests of one submission share a part, and the build then fails at boot. |
| 9 | `resources.idx_resources_type_scan` replaces `idx_resources_type_deleted` (#1021) | v0.2.2 | v0.2.0 and v0.2.1 create `idx_resources_type_deleted` again at boot (one `resources` index build before it serves); the newer build drops it again at its next start |
| 10 | `bulk_entry_results.idx_bulk_entry_results_outcome_line` replaces `idx_bulk_entry_results_outcome` (#1046) | v0.2.2 | v0.2.0 and v0.2.1 ignore it; no release records 7 to 9. An unreleased build at 9 or lower would create `idx_bulk_entry_results_outcome` again (a plain index, write overhead only); the newer build drops it again. |
| 11 | `login_sessions` (web UI login sessions, #1481), `idx_login_sessions_expires` | v0.2.4 | ignores it. v0.2.0 to v0.2.3 have no interactive web UI login (it arrived in v0.2.4), so no user signs in with it while one runs. The stored sessions stay as they are and are valid again after the re-upgrade until their `expires_at`; `db.login_sessions.deleteMany({})` before restarting the newer build signs everyone out. |
| 12 | `resources.idx_resources_live_tenant` (#1910, see [tenant-count-index.md](tenant-count-index.md)) | v0.2.5 | ignores it |
| 13 | `search_index_pending`, the ledger of a large transaction Bundle's deferred search rows, and `idx_search_index_pending_due` (#1975); such resources carry `search_rows_pending` | v0.2.5 | runs no deferred-index repair. Resources named by a ledger document left by a crash, a cancelled request or a failed batch have no search rows while it runs; check before rolling back. The newer build's repair finishes what is left after the re-upgrade. |
| 14 | `sof_terminology_registry` and `sof_terminology_rows`, the stored ValueSet and ConceptMap tables of SQL-on-FHIR Libraries (#2185) | v0.2.6 | does not read or write them. While it runs, `$sql-run` and `$sql-export` of a SQLQuery or SQLView Library that depends on a ValueSet or ConceptMap fail, even if the newer build already stored tables for it: v0.2.5 answers `501` (the MongoDB terminology store is new in v0.2.6, #2185), and v0.2.4 and earlier do not accept such a dependency at all. Library writes still succeed but store no tables. |
| 15 | `bulk_manifests.idx_bulk_manifests_index_pending` (#1283); a manifest whose deferred search-index rebuild is unfinished carries `index_pending: true` and `index_pending_types` | v0.2.6 | neither sets nor reads the marker, so it does not resume a rebuild a stopped server left outstanding; check before rolling back. The newer build resumes marked rebuilds at its next start. |
| 16 | `bulk_submission_changes.idx_bulk_changes_resource`, used by a resource or type purge (#2279) | after v0.2.6 | ignores the index, but not the purge behaviour that arrived with it (#2279): a build that records a version below 16 (every release up to v0.2.6) purges less. Its resource purge (`DELETE /{type}/{id}/$purge`) and type purge (`POST /{type}/$purge`) leave the prior resource bodies that a `$bulk-submit` kept in `bulk_submission_changes.previous_content` and the `secondary_sync_failures` records of what they purged. Its tenant purge (`DELETE /admin/tenants/{id}?purge=true`) also leaves the tenant's documents in `bulk_submission_changes`, `bulk_entry_results`, `bulk_submit_files`, `bulk_manifests` and `bulk_submissions`, its `secondary_sync_failures` records and its bulk export and submit output files. The newer build's instance `$purge` cannot finish the job afterwards: it answers NotFound for a resource with no `resources` or `resource_history` rows. Run no purge while the older build serves; if one ran, follow [Crossed 16](#crossed-16-after-a-purge). |
| 17 | Reference normalization (#2394): `search_index.value_reference` is stored without `/_history/N`, absolute `http(s)` references also carry `value_reference_target` (`Type/id`), and the partial index `idx_search_reference_target_v2` (search-index generation 5) serves it. A background backfill rewrites existing rows in `search_index` and `search_index_contained`; `search_indexes.references_normalized` marks it done. Until the marker and the index exist, readers keep the regex arms. | after v0.2.6 | refuses to start where it is from #2352 on (it knows only 16), so lower `version` as in [Rolling back](#rolling-back-to-an-older-build). Normalized rows still match exact `Type/id` references. Any reference an older build writes with `/_history/N` is not normalized, and the older build's own `_history` arms find it; the newer build finds it only in legacy mode. Follow [Crossed 17](#crossed-17-reference-normalization). |
| 18 | `value_quantity_high` on quantity rows (#2602): a quantity row is the interval `[value_quantity_value, value_quantity_high]`, `idx_search_quantity_high` and `idx_search_quantity_range` (search-index generation 8, the latter over the sparse `value_quantity_range_high` of proper Ranges) serve it, and every boot sets the high on rows that lack it, in `search_index` and `search_index_contained`. | after v0.2.9 | refuses to start where it is from #2352 on (it knows only 17), so lower `version` with `crates/persistence/mongodb/quantity-high-rollback.mongosh.js` (it also lowers generation 8 to 7 and drops both indexes). From a generation-9 database, first return to generation 8 with the generation-9 rollback script (see [Downgrading](search-indexes.md#downgrading)): the pre-#2602 build also needs `idx_search_composite_tuple_qty`, which generation 9 dropped. The older build ignores `value_quantity_high` and writes rows without it; the newer build sets it at its next boot and logs a `warn!` with the number of rows it healed. |

A change that raises `SCHEMA_VERSION` adds its row here. A change that only adds a `search_index` index raises `search_indexes.generation` instead, as the `SCHEMA_VERSION` doc comment says; those changes are listed under [search_index generations after v0.2.6](#search_index-generations-after-v026). The `SCHEMA_VERSION` doc comment in `crates/persistence/src/backends/mongodb/schema.rs` lists the versions from 7 on too.

The version does not cover:

- The `search_index` generations and the contained-row move; see [Downgrading](search-indexes.md#downgrading). A build of generation 3 or lower (v0.2.3 or earlier) that takes writes also leaves date and composite rows the newer build cannot match until a full `$reindex`; see [Upgrading again](#upgrading-again).
- `missing_params` (from v0.2.5) and `missing_params_fp` (from v0.2.6) on `resources`, and the `missing_params_fingerprints` collection. An older writer can leave stale metadata ([Upgrade and definition maintenance](search-indexes.md#upgrade-and-definition-maintenance)), so after re-upgrading from v0.2.4 or v0.2.5, if it took writes, run the [metadata-only reindex](search-indexes.md#metadata-only-reindex) without `skipExistingMetadata`, which rewrites every resource's metadata (native `mongodb` only). After v0.2.3 or earlier the full `$reindex` above rewrites it too.

- `search_reindex_checkpoints` (#4342): at most one document per tenant, `_id: { tenant_id }`, with how far its automatic search-index rebuild got. Its cursors hold resource ids. MongoDB creates the collection on the first write, and it needs no index. A document only saves work: deleting it makes an interrupted rebuild start over. The newer build deletes the ones no pending rebuild needs at each start. An older build ignores the collection, so its purges, `clearOnly` runs and new rebuild markers leave the documents in place; see [Upgrading again](#upgrading-again). Upgrading to a build that has it needs no migration, no index and no manual step. A database role that lists its collections one by one needs `find`, `insert`, `update` and `remove` on it (`readWrite` on the database covers them). Without them everything else works, and an interrupted rebuild starts over, as before #4342.

### Releases

| Release | `version` | `search_indexes.generation` | Refuses a newer `version` |
|---|---|---|---|
| v0.2.0, v0.2.1 | 4 | not recorded (generation 1) | no |
| v0.2.2, v0.2.3 | 10 | 3 | no |
| v0.2.4 | 11 | 4 | no |
| v0.2.5 | 13 | 4 | no |
| v0.2.6 | 15 | 4 | no |

### search_index generations after v0.2.6

| Change | `version` | `search_indexes.generation` | Adds |
|---|---|---|---|
| #2352 | 16 | 4 | – |
| #2394 | 17 | 5 | `idx_search_reference_target_v2`, reference backfill |
| cq-p3 | 17 | 6 | `idx_search_composite_tuple_qty`, `tuple_code` on token+quantity composite rows, the `search_layout` markers |
| #2588 | 17 | 7 | `idx_search_date_end` |
| #2602 | 18 | 8 | `idx_search_quantity_high`, `idx_search_quantity_range`, `value_quantity_high` backfill (at every boot) |
| #3438 | 18 | 9 | `idx_search_composite_tuple_qty_v2` (same keys, partial on composite quantity rows), replacing `idx_search_composite_tuple_qty`, which it drops |

cq-p3 keeps `SCHEMA_VERSION` at 17 on purpose. Everything it adds is guarded by the generation, not the version: a build at generation 5 (or lower) that starts on the database records its own generation, every generation-6 instance then stops trusting the `tuple_code` markers within 30 seconds, and the next generation-6 boot deletes them before it records 6 again. (#2602 later bumped to 18 for a different reason: it changes the row shape, which a build cannot guard by generation.) A version 18 would have added nothing to that and would make a rollback to a #2394 build also lower `version` by hand.

#3438 keeps `SCHEMA_VERSION` at 18 for the same reason: it only re-keys an index, so it raises the generation to 9 and changes no row. The generation that writes `tuple_code` stays 6, so the markers stay trusted across 8 and 9 in both directions. A generation-8 build still starts on a generation-9 database (same version), but it needs `idx_search_composite_tuple_qty`, which generation 9 dropped: pre-build it with the rollback script before the swap, see [Downgrading](search-indexes.md#downgrading). `search_layout` holds those markers, the per-tenant negative results of the background coverage check (`<tenant>|composite_tuple_unstamped_v2`) and the post-upgrade block document (`*|composite_tuple_auto_blocked`), and needs no schema step: MongoDB creates it on the first write. See [Token+quantity composites](search-indexes.md#tokenquantity-composites-generation-6).

Builds from #2352 on refuse a newer version; the build that introduced the refusal (#2352) has `SCHEMA_VERSION` 16, and a later build may have a higher one. There are two ways to read another build's value:

- From a checkout, read its source:

      git show v0.2.6:crates/persistence/src/backends/mongodb/schema.rs | grep 'pub const SCHEMA_VERSION'

- A build from #2352 on prints it when it refuses: in "newer than the 16 this HFS build supports", 16 is its version. The refused start stops before schema init writes anything (#2352). Only use this for a build you know is from #2352 on: a build from before it does not refuse, it starts on the database and records its own version. When in doubt, read the source as above.

## Rolling back to an older build

Builds from before #2352 (every release up to v0.2.6) do not check `version`. They start on a database a newer build upgraded, run their own schema steps and record their own, lower version (#2352). Rolling back to one of them needs no change to `version`, so skip step 5; the other steps apply, and once it has started the record no longer shows that a newer build wrote the database.

A rollback crosses version N when the older build's version is below N and the recorded version is N or higher.

The commands below read `HFS_MONGODB_URL` and `HFS_MONGODB_DATABASE`. Set them to the values HFS uses. HFS also takes the URL from `HFS_MONGODB_URI` or `HFS_DATABASE_URL`, and with no database name set it uses `helios`:

```bash
export HFS_MONGODB_DATABASE="${HFS_MONGODB_DATABASE:-helios}"
```

Each mongosh command connects with the URL alone, so a URL with a query string such as `?replicaSet=rs0` works, and picks the database inside the script. The bare `db.…` expressions in step 2 run in a mongosh session on the HFS database: start it with `mongosh "$HFS_MONGODB_URL"`, then `use` the database name.

1. Check what the rollback crosses. Read the record:

   ```bash
   mongosh "$HFS_MONGODB_URL" --quiet --eval "printjson(db.getSiblingDB('$HFS_MONGODB_DATABASE').schema_version.findOne({ _id: 'schema_version' }))"
   ```

   `null` means the command reached a database HFS never initialized: check the URL and the database name.

   Find the older build's version (see [Releases](#releases)). Read the table rows above it, up to the recorded version, and the notes under the table. For a version not in the table, read that release's `SCHEMA_VERSION` doc comment.

2. Only when crossing 13 or 15: let the newer build finish the work an older one does not resume, while it still runs.
   - `db.search_index_pending.countDocuments({})` must be 0. The repair runs at startup and every `HFS_MONGODB_DEFERRED_INDEX_REPAIR_INTERVAL` seconds (default 60) and takes only documents past a minimum age; see [Deferred search indexing](../README.md#deferred-search-indexing-for-large-mongodb-transaction-bundles). With the interval set to `0` the repair is off and the count does not drop on its own: set a positive interval and restart the newer build, or skip the wait and plan the `$reindex` below.
   - `db.bulk_manifests.countDocuments({ index_pending: true })` must be 0.
   - Clients can still write during this check. Step 3 runs both counts again once every instance has stopped.
   - If either is above 0 then, `$reindex` the affected types after the older build starts: the resources named in the ledger documents (`db.search_index_pending.find({}, { refs: 1 })`; each ref is `Type/id`), and the manifest's `index_pending_types` (`db.bulk_manifests.find({ index_pending: true }, { index_pending_types: 1 })`).

3. Stop every HFS instance that uses the database, including one that uses it only as a dedicated audit database. A newer instance started after step 5 records its version again: an older build from #2352 on then refuses at its next start, and one from before #2352 starts anyway and runs beside it.

   When step 2 applies, run its two counts again now that nothing writes. A large transaction Bundle, a `$bulk-submit`, or a request the shutdown cut off can have left a ledger document or a marker after the first check. If either count is above 0, plan the `$reindex` from step 2.

4. Back up the database:

   ```bash
   mongodump --uri="$HFS_MONGODB_URL" --db="$HFS_MONGODB_DATABASE" --archive="hfs-before-rollback.archive"
   ```

   This is what you restore if the rollback goes wrong; restoring it discards every write made since:

   ```bash
   mongorestore --uri="$HFS_MONGODB_URL" --nsInclude="$HFS_MONGODB_DATABASE.*" --drop --archive="hfs-before-rollback.archive"
   ```

   If a dedicated audit database is in use (`HFS_AUDIT_MONGODB_DATABASE` or `HFS_AUDIT_DATABASE_URL` is set), back it up the same way. Its URL is `HFS_AUDIT_DATABASE_URL`, or the primary URL when that is unset; its name is `HFS_AUDIT_MONGODB_DATABASE`, or `HFS_MONGODB_DATABASE` when that is unset. Where both resolve to the primary's, it is the primary database and there is nothing more to do.

   ```bash
   mongodump --uri="${HFS_AUDIT_DATABASE_URL:-$HFS_MONGODB_URL}" --db="${HFS_AUDIT_MONGODB_DATABASE:-$HFS_MONGODB_DATABASE}" --archive="hfs-audit-before-rollback.archive"
   ```

   Its restore command:

   ```bash
   mongorestore --uri="${HFS_AUDIT_DATABASE_URL:-$HFS_MONGODB_URL}" --nsInclude="${HFS_AUDIT_MONGODB_DATABASE:-$HFS_MONGODB_DATABASE}.*" --drop --archive="hfs-audit-before-rollback.archive"
   ```

5. Only when the older build is from #2352 on, so that it refuses a newer version: lower the recorded version to the older build's version, in each database it initializes. A build from before #2352 does not check the version and records its own at start, so skip this step for it. The numbers below are an example, 17 to 16:

   ```bash
   mongosh "$HFS_MONGODB_URL" --quiet --eval "printjson(db.getSiblingDB('$HFS_MONGODB_DATABASE').schema_version.updateOne({ _id: 'schema_version', version: 17 }, { \$set: { version: NumberInt(16) } }))"
   ```

   Do the same in a dedicated audit database, with the URL and name step 4 resolves for it. Read its own record first and put the value it shows in the filter:

   ```bash
   mongosh "${HFS_AUDIT_DATABASE_URL:-$HFS_MONGODB_URL}" --quiet --eval "printjson(db.getSiblingDB('${HFS_AUDIT_MONGODB_DATABASE:-$HFS_MONGODB_DATABASE}').schema_version.findOne({ _id: 'schema_version' }))"
   ```

   Then update it:

   ```bash
   mongosh "${HFS_AUDIT_DATABASE_URL:-$HFS_MONGODB_URL}" --quiet --eval "printjson(db.getSiblingDB('${HFS_AUDIT_MONGODB_DATABASE:-$HFS_MONGODB_DATABASE}').schema_version.updateOne({ _id: 'schema_version', version: 17 }, { \$set: { version: NumberInt(16) } }))"
   ```

   - The result must show `matchedCount: 1`. `matchedCount: 0` means the database does not record 17: read it again.
   - The filter names the recorded value, so nothing changes if it moved meanwhile.
   - `NumberInt` stores a 32-bit integer, the type HFS writes.
   - Change only `version`; `search_indexes` belongs to the generation steps.

6. If the rollback also crosses a `search_index` generation, run the matching script from [Downgrading](search-indexes.md#downgrading). Builds from #2352 on are generation 4 up to v16, generation 5 from v17, generation 6 from cq-p3 and generation 7 from #2588 (both still v17), generation 8 from #2602 (v18) and generation 9 from #3438 (still v18); see [search_index generations after v0.2.6](#search_index-generations-after-v026).

7. Start the older build. Its schema steps create nothing new, except that v0.2.0 and v0.2.1 build `idx_resources_type_deleted` and the generation-1 indexes. It records its own version and ignores what the table lists above its version. v0.2.0 and v0.2.1 also replace the whole `schema_version` document at each start, which removes `search_indexes` (the generation and `contained_rows_moved`) along with the old version. The newer build then treats the generation as unrecorded: it moves the contained rows again and logs the `$reindex` reminder for #1391.

8. While the older build serves, run no purge: not an instance `$purge` (`DELETE /{type}/{id}/$purge`), not a type purge (`POST /{type}/$purge`) and not a tenant purge (`DELETE /admin/tenants/{id}?purge=true`, or the web UI's tenant purge). Every build that records a version below 16 purges less than the newer one (row 16 of the [table](#schema-versions)), and the newer build's instance `$purge` cannot finish it afterwards. If a purge cannot wait, run it and then the commands of [Crossed 16](#crossed-16-after-a-purge) for what it purged; they are plain mongosh and do not depend on which build runs.

## Upgrading again

Stop the older build(s) and start the newer one. Its startup check passes because the recorded version is lower. It runs every schema step again: indexes it finds are left as they are, and superseded ones it finds are dropped. Then it records its own version. The `search_index` builder handles the recorded generation as [search-indexes.md](search-indexes.md#downgrading) describes. It does not rewrite rows the older build wrote; the last two follow-ups below cover that.

Then follow up:

- Crossed 13: the repair finishes leftover ledger documents; no action.
- Crossed 14: write the SQLQuery and SQLView Libraries created or updated meanwhile again. Until they are written again, the newer build expands the dependencies they lack through the terminology server (`HFS_TERMINOLOGY_SERVER`) on demand, when one is set. A Library deleted meanwhile keeps its stored tables, because the older build never released them. Writing a Library again refreshes the tables it uses; to release the deleted one's tables, create it again with the same id and delete it again, or leave them.
- Crossed 15: marked rebuilds resume at start; no action.
- The older build has no `search_reindex_checkpoints` (any build before #4342): stop every replica of it, and before starting the newer one run `db.search_reindex_checkpoints.deleteMany({})`. For the same reason do not run replicas of both builds on one database: stop them all to upgrade or to go back. The older build may have cleared index rows that a checkpoint still counts as written, and a resumed rebuild would skip those resources. An interrupted rebuild then starts over.
- Crossed 17: run [Crossed 17](#crossed-17-reference-normalization) if the older build took writes. With no writes, no action.
- Crossed 16, and a purge ran while the older build served: run the cleanup in [Crossed 16: after a purge](#crossed-16-after-a-purge). Until then the prior resource bodies the purge was meant to erase are still in `bulk_submission_changes`. With no purge, no action.
- The older build was v0.2.3 or earlier (`search_indexes.generation` 3 or lower, or none recorded for v0.2.0 and v0.2.1, see [Releases](#releases)) and took writes: run a full `POST /$reindex`. These builds write date rows without `value_date_end` (#1391) and composite rows without `composite_slot`. Until the rows are rewritten, date searches with the `eq`, `ne`, `gt`, `ge`, `le`, `eb` and `ap` prefixes miss them, and a same-type composite search fails with an error asking for `$reindex`. The newer build logs a `warn` naming `$reindex` at that first start. See [Upgrading: reindex the date rows](search-indexes.md#upgrading-reindex-the-date-rows) and, for the tenant-wide route the composite rows need, [Composite parameters](search-indexes.md#composite-parameters). The full `$reindex` also rewrites `missing_params`, so the metadata-only reindex below is not needed then.
- The older build was v0.2.4 or v0.2.5 and took writes: run the metadata-only reindex without `skipExistingMetadata`.
- The rollback crossed `search_index` generation 6: the newer build deletes the token+quantity markers before it records generation 6 again. Run the activating `$reindex` again; see [Token+quantity composites](search-indexes.md#rollback-and-restore).
- The rollback crossed only generation 9 (to a generation-8 build): no action for the markers. The generation-9 build rebuilds `idx_search_composite_tuple_qty_v2` in the background and drops `idx_search_composite_tuple_qty` again.

CI pins the boot behaviour this relies on in `crates/persistence/tests/mongodb/schema_version_guard.rs`.

### Crossed 16: after a purge

A purge that ran while an older build served did less than the newer build's purge (row 16 of the [table](#schema-versions)). The newer build's `purge`, `purge_all` and `purge_tenant_data` (`crates/persistence/src/backends/mongodb/storage.rs`) each do work the older build's do not. The commands below do exactly that extra work, with the same collections and filters. The type and tenant purges also delete the tenant's `search_reindex_checkpoints` document (#4342), which every build before #4342 leaves behind, whatever version it records.

The database does not list what was purged, so you supply it: the tenant id and, for a resource or type purge, the resource type and, for an instance purge, the id. Take them from your own record of the purge calls, from the request log, or from the purge AuditEvents when audit logging was on. Set them once:

```bash
export TENANT=acme RTYPE=Patient RID=example-1
```

Each command changes only documents that match the values you give, and a second run changes nothing more. Name only resources that were purged: `previous_content` is what a `$bulk-submit` rollback of an update restores, and a rollback finds nothing to restore in a document where it is null.

- An instance purge (`purge`) sets `previous_content` to null in the resource's `bulk_submission_changes` documents (the change documents stay) and deletes its `secondary_sync_failures` records, which key the tenant, type and id inside `_id`:

  ```bash
  mongosh "$HFS_MONGODB_URL" --quiet --eval "
  db = db.getSiblingDB('$HFS_MONGODB_DATABASE');
  printjson(db.bulk_submission_changes.updateMany({ tenant_id: '$TENANT', resource_type: '$RTYPE', resource_id: '$RID' }, { \$set: { previous_content: null } }));
  printjson(db.secondary_sync_failures.deleteMany({ '_id.tenant_id': '$TENANT', '_id.resource_type': '$RTYPE', '_id.resource_id': '$RID' }));
  "
  ```

  The newer build's own `DELETE /{type}/{id}/$purge` does the same afterwards since #2146: it answers NotFound only when its writes change nothing, so for a resource that is already gone from `resources` and `resource_history` it answers 200 and blanks the body if the change log still holds one (it also removes a search row or a sync failure of it). It answers NotFound when nothing of the resource is left.

- A type purge (`purge_all`) does the same for every resource of the type, so the filters drop `resource_id`:

  ```bash
  mongosh "$HFS_MONGODB_URL" --quiet --eval "
  db = db.getSiblingDB('$HFS_MONGODB_DATABASE');
  printjson(db.bulk_submission_changes.updateMany({ tenant_id: '$TENANT', resource_type: '$RTYPE' }, { \$set: { previous_content: null } }));
  printjson(db.secondary_sync_failures.deleteMany({ '_id.tenant_id': '$TENANT', '_id.resource_type': '$RTYPE' }));
  printjson(db.search_reindex_checkpoints.deleteMany({ '_id.tenant_id': '$TENANT' }));
  "
  ```

  The newer build's `POST /{type}/$purge` does the same, but it also purges every resource of that type the tenant holds now.

- A tenant purge (`purge_tenant_data`) deletes the tenant's documents in the five bulk-submit collections (children first, submissions last) and its `secondary_sync_failures` and `search_reindex_checkpoints` documents:

  ```bash
  mongosh "$HFS_MONGODB_URL" --quiet --eval "
  db = db.getSiblingDB('$HFS_MONGODB_DATABASE');
  for (const c of ['bulk_submission_changes', 'bulk_entry_results', 'bulk_submit_files', 'bulk_manifests', 'bulk_submissions']) {
    printjson({ [c]: db.getCollection(c).deleteMany({ tenant_id: '$TENANT' }) });
  }
  printjson(db.secondary_sync_failures.deleteMany({ '_id.tenant_id': '$TENANT' }));
  printjson(db.search_reindex_checkpoints.deleteMany({ '_id.tenant_id': '$TENANT' }));
  "
  ```

What these commands do not reach:

- The tenant's bulk export and submit output files. The newer tenant purge deletes them from the configured output stores before it removes the rows (#2279); an older build leaves them. mongosh cannot remove them. With the newer build, register the tenant again (`POST /admin/tenants` with `{"id": "<tenant>"}`) and purge it (`DELETE /admin/tenants/<tenant>?purge=true`): without the registration the purge answers 404, because the tenant is neither registered nor holds resources. That purge deletes everything the tenant holds at that point, so it is only for a tenant that is still meant to be empty.
- The leftovers of a resource or type purge whose resources you cannot name. Nothing in the database marks them: the purge removed the rows that showed the resource existed. No command is given for them, because blanking `previous_content` for resources that still exist would disable the `$bulk-submit` rollback of their updates.

### Crossed 17: reference normalization

Version 17 (#2394) rewrites `value_reference` in place, in the background. Rolling back and forward again needs these points:

- **Rolling back needs no data revert.** An older build reads normalized rows correctly for exact `Type/id` references. It ignores `value_reference_target` and `idx_search_reference_target_v2`.
- **Rows the older build writes are not normalized.** A reference with `/_history/N` keeps its suffix, and an absolute URL has no `value_reference_target`. The older build's own `_history` arms still find them. The newer build finds them only in legacy mode.
- **Reset the marker after the older build took writes.** Run `crates/persistence/mongodb/reference-normalize-rollback.mongosh.js`. It unsets `search_indexes.references_normalized` and `search_indexes.reference_normalize_last_id`, so the next v17 start runs the backfill again and readers stay on the regex arms until it finishes. The backfill is idempotent and skips rows that are already normalized.

    mongosh "$HFS_MONGODB_URL" --file crates/persistence/mongodb/reference-normalize-rollback.mongosh.js

### Rolling deploys

The schema-17 refusal stops a v16 build from starting on a v17 database, but it does not stop a v16 instance that is already running. Such an instance keeps writing `/_history/N` references after the marker is set, and in normalized mode those rows are missed. During an upgrade, stop every pre-17 instance before the backfill finishes. If one wrote after the marker was set, run the reset script above and restart.
