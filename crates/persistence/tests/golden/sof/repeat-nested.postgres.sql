WITH RECURSIVE rec_0(rid, node, ord_path, pkey, depth, seen) AS (
  SELECT s.*, 1::bigint AS depth, CASE WHEN count(*) OVER (PARTITION BY s.rid, s.pkey) > 10000 THEN ('sof-repeat-limit: repeat traversal collected more than 10000 nodes' || left(s.rid::text, 0))::bigint ELSE count(*) OVER (PARTITION BY s.rid, s.pkey) END AS seen
  FROM (
  SELECT r.id AS rid, je.value AS node, lpad((je.ord - 1)::text, 10, '0') AS ord_path, ''::text AS pkey
  FROM resources r
  JOIN LATERAL jsonb_array_elements((CASE WHEN jsonb_typeof(r.data->'item') = 'array' THEN r.data->'item' WHEN jsonb_typeof(r.data->'item') IS NOT NULL THEN jsonb_build_array(r.data->'item') ELSE '[]'::jsonb END)) WITH ORDINALITY AS je(value, ord) ON TRUE
  WHERE r.tenant_id = $1
  AND r.resource_type = $2
  AND r.is_deleted = false
  ) s
  UNION ALL
  SELECT rec_0.rid, rs0.value AS node, rec_0.ord_path || '.' || lpad((rs0.ord - 1)::text, 10, '0') AS ord_path, rec_0.pkey, CASE WHEN rec_0.depth + 1 >= 64 THEN ('sof-repeat-limit: repeat traversal is deeper than 64 levels; check that its paths only descend' || left(rec_0.rid::text, 0))::bigint ELSE rec_0.depth + 1 END AS depth, CASE WHEN rec_0.seen + count(*) OVER (PARTITION BY rec_0.rid, rec_0.pkey) > 10000 THEN ('sof-repeat-limit: repeat traversal collected more than 10000 nodes' || left(rec_0.rid::text, 0))::bigint ELSE rec_0.seen + count(*) OVER (PARTITION BY rec_0.rid, rec_0.pkey) END AS seen
  FROM rec_0 JOIN LATERAL jsonb_array_elements((CASE WHEN jsonb_typeof(rec_0.node->'item') = 'array' THEN rec_0.node->'item' WHEN jsonb_typeof(rec_0.node->'item') IS NOT NULL THEN jsonb_build_array(rec_0.node->'item') ELSE '[]'::jsonb END)) WITH ORDINALITY AS rs0(value, ord) ON TRUE
),
rec_1(rid, node, ord_path, pkey, depth, seen) AS (
  SELECT s.*, 1::bigint AS depth, CASE WHEN count(*) OVER (PARTITION BY s.rid, s.pkey) > 10000 THEN ('sof-repeat-limit: repeat traversal collected more than 10000 nodes' || left(s.rid::text, 0))::bigint ELSE count(*) OVER (PARTITION BY s.rid, s.pkey) END AS seen
  FROM (
  SELECT r.id AS rid, je.value AS node, lpad((je.ord - 1)::text, 10, '0') AS ord_path, rec_0.pkey || '/' || rec_0.ord_path AS pkey
  FROM resources r
JOIN rec_0 ON rec_0.rid = r.id AND rec_0.pkey = ''::text
  JOIN LATERAL jsonb_array_elements((CASE WHEN jsonb_typeof(rec_0.node->'item') = 'array' THEN rec_0.node->'item' WHEN jsonb_typeof(rec_0.node->'item') IS NOT NULL THEN jsonb_build_array(rec_0.node->'item') ELSE '[]'::jsonb END)) WITH ORDINALITY AS je(value, ord) ON TRUE
  WHERE r.tenant_id = $1
  AND r.resource_type = $2
  AND r.is_deleted = false
  ) s
  UNION ALL
  SELECT rec_1.rid, rs0.value AS node, rec_1.ord_path || '.' || lpad((rs0.ord - 1)::text, 10, '0') AS ord_path, rec_1.pkey, CASE WHEN rec_1.depth + 1 >= 64 THEN ('sof-repeat-limit: repeat traversal is deeper than 64 levels; check that its paths only descend' || left(rec_1.rid::text, 0))::bigint ELSE rec_1.depth + 1 END AS depth, CASE WHEN rec_1.seen + count(*) OVER (PARTITION BY rec_1.rid, rec_1.pkey) > 10000 THEN ('sof-repeat-limit: repeat traversal collected more than 10000 nodes' || left(rec_1.rid::text, 0))::bigint ELSE rec_1.seen + count(*) OVER (PARTITION BY rec_1.rid, rec_1.pkey) END AS seen
  FROM rec_1 JOIN LATERAL jsonb_array_elements((CASE WHEN jsonb_typeof(rec_1.node->'item') = 'array' THEN rec_1.node->'item' WHEN jsonb_typeof(rec_1.node->'item') IS NOT NULL THEN jsonb_build_array(rec_1.node->'item') ELSE '[]'::jsonb END)) WITH ORDINALITY AS rs0(value, ord) ON TRUE
)
SELECT
  rec_0.node->>'linkId' AS "parent",
  rec_1.node->>'linkId' AS "child"
FROM resources r
JOIN rec_0 ON rec_0.rid = r.id AND rec_0.pkey = ''::text
JOIN rec_1 ON rec_1.rid = r.id AND rec_1.pkey = rec_0.pkey || '/' || rec_0.ord_path
WHERE r.tenant_id = $1
  AND r.resource_type = $2
  AND r.is_deleted = false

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
