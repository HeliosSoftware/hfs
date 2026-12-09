SELECT
  fe.value->>'family' AS "family",
  fe2.value->>'city' AS "city"
FROM resources res
CROSS JOIN LATERAL jsonb_extract_path(res.data, VARIADIC '{}'::text[]) AS r(data)
JOIN LATERAL jsonb_array_elements((CASE WHEN res.id IS NOT DISTINCT FROM res.id AND jsonb_typeof(r.data->'name') = 'array' THEN r.data->'name' WHEN jsonb_typeof(r.data->'name') IS NOT NULL THEN jsonb_build_array(r.data->'name') ELSE '[]'::jsonb END)) WITH ORDINALITY AS fe(value, ordinality) ON TRUE
JOIN LATERAL jsonb_array_elements((CASE WHEN res.id IS NOT DISTINCT FROM res.id AND jsonb_typeof(r.data->'address') = 'array' THEN r.data->'address' WHEN jsonb_typeof(r.data->'address') IS NOT NULL THEN jsonb_build_array(r.data->'address') ELSE '[]'::jsonb END)) WITH ORDINALITY AS fe2(value, ordinality) ON TRUE
WHERE res.tenant_id = $1
  AND res.resource_type = $2
  AND res.is_deleted = false
  AND r.data->'name' IS NOT NULL AND r.data->'name' <> '[]'::jsonb
  AND r.data->'address' IS NOT NULL AND r.data->'address' <> '[]'::jsonb
ORDER BY res.last_updated, res.id COLLATE "C", COALESCE(fe.ordinality, -1), COALESCE(fe2.ordinality, -1)

/* Runner bindings and output metadata:
{
  "bindings": [
    {
      "type": "text",
      "value": "golden-tenant"
    },
    {
      "type": "text",
      "value": "Patient"
    }
  ],
  "columns": [
    "family",
    "city"
  ],
  "decodes": [
    "Text",
    "Text"
  ],
  "client_limit": null
}
*/
