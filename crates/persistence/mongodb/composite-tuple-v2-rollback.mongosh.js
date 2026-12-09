// Generated from crates/persistence/src/backends/mongodb/search_index_catalog.rs.
// Do not edit by hand: a unit test compares this file to the catalog.
// Usage: mongosh "$HFS_MONGODB_URL" --file <this file>, with HFS_MONGODB_DATABASE exported
// Rolls search_index generation 9 back to 8 (#3438), in two runs chosen by
// HFS_ROLLBACK_STEP:
//   prebuild: while generation-9 instances still serve, builds idx_search_composite_tuple_qty,
//     the tuple index a generation-8 binary expects, in one collection scan; reads and
//     writes continue. Without it, a generation-8 binary builds it itself after boot and
//     keeps every search_index plan on its fallback until that build ends.
//   finish: once no generation-9 instance runs, drops idx_search_composite_tuple_qty_v2
//     ("index not found" is ignored) and lowers a recorded search_indexes.generation of
//     9 to 8, so a generation-9 build that boots again rebuilds it and drops idx_search_composite_tuple_qty.
// Leaves the rows and the tuple_code markers as they are: generation 8 writes tuple_code too.
if (!process.env.HFS_MONGODB_DATABASE) {
  throw new Error("HFS_MONGODB_DATABASE is not set: export the name of the database HFS uses (default helios)");
}
db = db.getSiblingDB(process.env.HFS_MONGODB_DATABASE);
if (process.env.HFS_ROLLBACK_STEP === "prebuild") {
  printjson(db.runCommand({
  "createIndexes": "search_index",
  "indexes": [
    {
      "key": {
        "tenant_id": 1,
        "resource_type": 1,
        "param_name": 1,
        "tuple_code": 1,
        "value_quantity_value": 1,
        "resource_id": 1
      },
      "name": "idx_search_composite_tuple_qty",
      "partialFilterExpression": {
        "tuple_code": {
          "$exists": true
        }
      }
    }
  ]
}));
} else if (process.env.HFS_ROLLBACK_STEP === "finish") {
  try {
    printjson(db.search_index.dropIndex("idx_search_composite_tuple_qty_v2"));
  } catch (e) {
    if (e.codeName !== "IndexNotFound" && e.codeName !== "NamespaceNotFound") {
      throw e;
    }
    print("idx_search_composite_tuple_qty_v2: " + e.codeName + " (nothing to drop)");
  }
  db.schema_version.updateOne(
    { _id: "schema_version", "search_indexes.generation": 9 },
    { $set: { "search_indexes.generation": NumberInt(8) } }
  );
  printjson(db.schema_version.findOne({ _id: "schema_version" }));
} else {
  throw new Error("HFS_ROLLBACK_STEP must be prebuild or finish");
}
