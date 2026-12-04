WITH RECURSIVE rec_0(rid, node, ord_path, depth) AS (
  SELECT r.id AS rid, je.value AS node, printf('%010d', je.key) AS ord_path, sof_repeat_guard('rec_0', r.id, '', 0) AS depth
  FROM resources r, json_each(CASE WHEN json_type(CAST(r.data AS TEXT), '$.item') = 'array' THEN json_extract(CAST(r.data AS TEXT), '$.item') WHEN json_type(CAST(r.data AS TEXT), '$.item') IN ('object', 'array') THEN json_array(json(json_extract(CAST(r.data AS TEXT), '$.item'))) WHEN json_type(CAST(r.data AS TEXT), '$.item') IS NOT NULL THEN json_array(json_extract(CAST(r.data AS TEXT), '$.item')) ELSE '[]' END) je
  WHERE r.tenant_id = ?1
  AND r.resource_type = ?2
  AND r.is_deleted = 0
  AND r.last_updated >= ?3
  AND EXISTS (SELECT 1 FROM search_index si WHERE si.tenant_id = ?1 AND si.resource_type = ?2 AND si.resource_id = r.id AND si.param_name IN (?4,?5) AND si.value_reference IN (SELECT value FROM json_each(?6)))
  UNION ALL
  SELECT r.id AS rid, je.value AS node, printf('%010d', je.key) AS ord_path, sof_repeat_guard('rec_0', r.id, '', 0) AS depth
  FROM resources r, json_each(CASE WHEN json_type(CAST(r.data AS TEXT), '$.answer.item') = 'array' THEN json_extract(CAST(r.data AS TEXT), '$.answer.item') WHEN json_type(CAST(r.data AS TEXT), '$.answer.item') IN ('object', 'array') THEN json_array(json(json_extract(CAST(r.data AS TEXT), '$.answer.item'))) WHEN json_type(CAST(r.data AS TEXT), '$.answer.item') IS NOT NULL THEN json_array(json_extract(CAST(r.data AS TEXT), '$.answer.item')) ELSE '[]' END) je
  WHERE r.tenant_id = ?1
  AND r.resource_type = ?2
  AND r.is_deleted = 0
  AND r.last_updated >= ?3
  AND EXISTS (SELECT 1 FROM search_index si WHERE si.tenant_id = ?1 AND si.resource_type = ?2 AND si.resource_id = r.id AND si.param_name IN (?4,?5) AND si.value_reference IN (SELECT value FROM json_each(?6)))
  UNION ALL
  SELECT rec_0.rid, rs0.value AS node, rec_0.ord_path || '.' || printf('%010d', rs0.key) AS ord_path, sof_repeat_guard('rec_0', rec_0.rid, '', rec_0.depth) AS depth
  FROM rec_0, json_each(CASE WHEN json_type(rec_0.node, '$.item') = 'array' THEN json_extract(rec_0.node, '$.item') WHEN json_type(rec_0.node, '$.item') IN ('object', 'array') THEN json_array(json(json_extract(rec_0.node, '$.item'))) WHEN json_type(rec_0.node, '$.item') IS NOT NULL THEN json_array(json_extract(rec_0.node, '$.item')) ELSE '[]' END) rs0
  UNION ALL
  SELECT rec_0.rid, rs1.value AS node, rec_0.ord_path || '.' || printf('%010d', rs1.key) AS ord_path, sof_repeat_guard('rec_0', rec_0.rid, '', rec_0.depth) AS depth
  FROM rec_0, json_each(CASE WHEN json_type(rec_0.node, '$.answer') = 'array' THEN json_extract(rec_0.node, '$.answer') WHEN json_type(rec_0.node, '$.answer') IN ('object', 'array') THEN json_array(json(json_extract(rec_0.node, '$.answer'))) WHEN json_type(rec_0.node, '$.answer') IS NOT NULL THEN json_array(json_extract(rec_0.node, '$.answer')) ELSE '[]' END) rs0, json_each(CASE WHEN json_type(rs0.value, '$.item') = 'array' THEN json_extract(rs0.value, '$.item') WHEN json_type(rs0.value, '$.item') IN ('object', 'array') THEN json_array(json(json_extract(rs0.value, '$.item'))) WHEN json_type(rs0.value, '$.item') IS NOT NULL THEN json_array(json_extract(rs0.value, '$.item')) ELSE '[]' END) rs1
)
SELECT
  json_extract(CAST(r.data AS TEXT), '$.id') AS "id",
  CAST((SELECT json_group_array(ca1.value ORDER BY COALESCE(ca0.rowid, -1), COALESCE(ca1.rowid, -1)) FROM json_each(CASE WHEN json_type(CAST(r.data AS TEXT), '$.item') = 'array' THEN json_extract(CAST(r.data AS TEXT), '$.item') WHEN json_type(CAST(r.data AS TEXT), '$.item') IN ('object', 'array') THEN json_array(json(json_extract(CAST(r.data AS TEXT), '$.item'))) WHEN json_type(CAST(r.data AS TEXT), '$.item') IS NOT NULL THEN json_array(json_extract(CAST(r.data AS TEXT), '$.item')) ELSE '[]' END) ca0, json_each(CASE WHEN json_type(ca0.value, '$.linkId') = 'array' THEN json_extract(ca0.value, '$.linkId') ELSE json_array(json_extract(ca0.value, '$.linkId')) END) ca1 WHERE json_type(ca0.value, '$.linkId') IS NOT NULL) AS TEXT) AS "roots",
  json_extract(rec_0.node, '$.linkId') AS "link",
  CAST((SELECT json_group_array(ca1.value ORDER BY COALESCE(ca0.rowid, -1), COALESCE(ca1.rowid, -1)) FROM json_each(CASE WHEN json_type(rec_0.node, '$.answer') = 'array' THEN json_extract(rec_0.node, '$.answer') WHEN json_type(rec_0.node, '$.answer') IN ('object', 'array') THEN json_array(json(json_extract(rec_0.node, '$.answer'))) WHEN json_type(rec_0.node, '$.answer') IS NOT NULL THEN json_array(json_extract(rec_0.node, '$.answer')) ELSE '[]' END) ca0, json_each(CASE WHEN json_type(ca0.value, '$.valueString') = 'array' THEN json_extract(ca0.value, '$.valueString') ELSE json_array(json_extract(ca0.value, '$.valueString')) END) ca1 WHERE json_type(ca0.value, '$.valueString') IS NOT NULL) AS TEXT) AS "answers",
  CAST((SELECT group_concat(ja1.value, '|' ORDER BY COALESCE(ja0.rowid, -1), COALESCE(ja1.rowid, -1)) FROM json_each(CASE WHEN json_type(rec_0.node, '$.answer') = 'array' THEN json_extract(rec_0.node, '$.answer') WHEN json_type(rec_0.node, '$.answer') IN ('object', 'array') THEN json_array(json(json_extract(rec_0.node, '$.answer'))) WHEN json_type(rec_0.node, '$.answer') IS NOT NULL THEN json_array(json_extract(rec_0.node, '$.answer')) ELSE '[]' END) ja0, json_each(CASE WHEN json_type(ja0.value, '$.valueString') = 'array' THEN json_extract(ja0.value, '$.valueString') WHEN json_type(ja0.value, '$.valueString') IN ('object', 'array') THEN json_array(json(json_extract(ja0.value, '$.valueString'))) WHEN json_type(ja0.value, '$.valueString') IS NOT NULL THEN json_array(json_extract(ja0.value, '$.valueString')) ELSE '[]' END) ja1) AS TEXT) AS "joined",
  CAST((SELECT json_extract(w2.value, '$.valueString') FROM json_each(CASE WHEN json_type(rec_0.node, '$.answer') = 'array' THEN json_extract(rec_0.node, '$.answer') WHEN json_type(rec_0.node, '$.answer') IN ('object', 'array') THEN json_array(json(json_extract(rec_0.node, '$.answer'))) WHEN json_type(rec_0.node, '$.answer') IS NOT NULL THEN json_array(json_extract(rec_0.node, '$.answer')) ELSE '[]' END) w2 WHERE (json_extract(w2.value, '$.valueString') != 'skip') ORDER BY COALESCE(w2.rowid, -1) LIMIT 1) AS TEXT) AS "picked"
FROM rec_0 JOIN resources r ON r.id = rec_0.rid AND r.tenant_id = ?1
  AND r.resource_type = ?2
  AND r.is_deleted = 0
  AND r.last_updated >= ?3
  AND EXISTS (SELECT 1 FROM search_index si WHERE si.tenant_id = ?1 AND si.resource_type = ?2 AND si.resource_id = r.id AND si.param_name IN (?4,?5) AND si.value_reference IN (SELECT value FROM json_each(?6)))
LIMIT 50

/* Runner bindings and output metadata:
{
  "bindings": [
    {
      "type": "text",
      "value": "golden-tenant"
    },
    {
      "type": "text",
      "value": "QuestionnaireResponse"
    },
    {
      "type": "timestamp",
      "value": "2024-01-01T00:00:00+00:00"
    },
    {
      "type": "text",
      "value": "subject"
    },
    {
      "type": "text",
      "value": "author"
    },
    {
      "type": "text-list",
      "value": [
        "Patient/p1"
      ]
    }
  ],
  "columns": [
    "id",
    "roots",
    "link",
    "answers",
    "joined",
    "picked"
  ],
  "decodes": [
    "Text",
    "Json",
    "Text",
    "Json",
    "Text",
    "Text"
  ],
  "client_limit": 50
}
*/
