WITH RECURSIVE rec_0(rid, node, ord_path, pkey, depth) AS (
  SELECT r.id AS rid, je.value AS node, printf('%010d', je.key) AS ord_path, '' AS pkey, sof_repeat_guard('rec_0', r.id, '', 0) AS depth
  FROM resources r
  JOIN json_each(CASE WHEN json_type(CAST(r.data AS TEXT), '$.item') = 'array' THEN json_extract(CAST(r.data AS TEXT), '$.item') WHEN json_type(CAST(r.data AS TEXT), '$.item') IN ('object', 'array') THEN json_array(json(json_extract(CAST(r.data AS TEXT), '$.item'))) WHEN json_type(CAST(r.data AS TEXT), '$.item') IS NOT NULL THEN json_array(json_extract(CAST(r.data AS TEXT), '$.item')) ELSE '[]' END) je ON 1=1
  WHERE r.tenant_id = ?1
  AND r.resource_type = ?2
  AND r.is_deleted = 0
  UNION ALL
  SELECT rec_0.rid, rs0.value AS node, rec_0.ord_path || '.' || printf('%010d', rs0.key) AS ord_path, rec_0.pkey, sof_repeat_guard('rec_0', rec_0.rid, rec_0.pkey, rec_0.depth) AS depth
  FROM rec_0, json_each(CASE WHEN json_type(rec_0.node, '$.item') = 'array' THEN json_extract(rec_0.node, '$.item') WHEN json_type(rec_0.node, '$.item') IN ('object', 'array') THEN json_array(json(json_extract(rec_0.node, '$.item'))) WHEN json_type(rec_0.node, '$.item') IS NOT NULL THEN json_array(json_extract(rec_0.node, '$.item')) ELSE '[]' END) rs0
),
rec_1(rid, node, ord_path, pkey, depth) AS (
  SELECT r.id AS rid, je.value AS node, printf('%010d', je.key) AS ord_path, rec_0.pkey || '/' || rec_0.ord_path AS pkey, sof_repeat_guard('rec_1', r.id, rec_0.pkey || '/' || rec_0.ord_path, 0) AS depth
  FROM resources r
JOIN rec_0 ON rec_0.rid = r.id AND rec_0.pkey = ''
  JOIN json_each(CASE WHEN json_type(rec_0.node, '$.item') = 'array' THEN json_extract(rec_0.node, '$.item') WHEN json_type(rec_0.node, '$.item') IN ('object', 'array') THEN json_array(json(json_extract(rec_0.node, '$.item'))) WHEN json_type(rec_0.node, '$.item') IS NOT NULL THEN json_array(json_extract(rec_0.node, '$.item')) ELSE '[]' END) je ON 1=1
  WHERE r.tenant_id = ?1
  AND r.resource_type = ?2
  AND r.is_deleted = 0
  UNION ALL
  SELECT rec_1.rid, rs0.value AS node, rec_1.ord_path || '.' || printf('%010d', rs0.key) AS ord_path, rec_1.pkey, sof_repeat_guard('rec_1', rec_1.rid, rec_1.pkey, rec_1.depth) AS depth
  FROM rec_1, json_each(CASE WHEN json_type(rec_1.node, '$.item') = 'array' THEN json_extract(rec_1.node, '$.item') WHEN json_type(rec_1.node, '$.item') IN ('object', 'array') THEN json_array(json(json_extract(rec_1.node, '$.item'))) WHEN json_type(rec_1.node, '$.item') IS NOT NULL THEN json_array(json_extract(rec_1.node, '$.item')) ELSE '[]' END) rs0
)
SELECT
  json_extract(rec_0.node, '$.linkId') AS "parent",
  json_extract(rec_1.node, '$.linkId') AS "child"
FROM resources r
JOIN rec_0 ON rec_0.rid = r.id AND rec_0.pkey = ''
JOIN rec_1 ON rec_1.rid = r.id AND rec_1.pkey = rec_0.pkey || '/' || rec_0.ord_path
WHERE r.tenant_id = ?1
  AND r.resource_type = ?2
  AND r.is_deleted = 0

/* Runner bindings and output metadata:
{
  "bindings": [
    {
      "type": "text",
      "value": "golden-tenant"
    },
    {
      "type": "text",
      "value": "Questionnaire"
    }
  ],
  "columns": [
    "parent",
    "child"
  ],
  "decodes": [
    "Text",
    "Text"
  ],
  "client_limit": null
}
*/
