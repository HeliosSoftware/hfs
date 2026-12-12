SELECT
  res.id AS "observation_id",
  fe.value#>>'{code,text}' AS "component_name",
  fe.value#>>'{code,coding,0,code}' AS "component_code"
FROM resources res
CROSS JOIN LATERAL jsonb_extract_path(res.data, VARIADIC '{}'::text[]) AS r(data)
JOIN LATERAL jsonb_array_elements((CASE WHEN res.id IS NOT DISTINCT FROM res.id AND jsonb_typeof(r.data->'component') = 'array' THEN r.data->'component' WHEN jsonb_typeof(r.data->'component') IS NOT NULL THEN jsonb_build_array(r.data->'component') ELSE '[]'::jsonb END)) WITH ORDINALITY AS fe(value, ordinality) ON TRUE
WHERE res.tenant_id = $1
  AND res.resource_type = $2
  AND res.is_deleted = false
  AND r.data->'component' IS NOT NULL AND r.data->'component' <> '[]'::jsonb
ORDER BY res.last_updated, res.id COLLATE "C", COALESCE(fe.ordinality, -1)

/* Runner bindings and output metadata:
{
  "bindings": [
    {
      "type": "text",
      "value": "golden-tenant"
    },
    {
      "type": "text",
      "value": "Observation"
    }
  ],
  "columns": [
    "observation_id",
    "component_name",
    "component_code"
  ],
  "decodes": [
    "Text",
    "Text",
    "Text"
  ],
  "client_limit": null
}
*/
