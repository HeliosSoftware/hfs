SELECT
  json_extract(CAST(r.data AS TEXT), '$.id') AS "value"
FROM resources r
WHERE r.tenant_id = ?1
  AND r.resource_type = ?2
  AND r.is_deleted = 0
  AND r.last_updated >= ?3
  AND r.id COLLATE BINARY > ?4
  AND r.id COLLATE BINARY <= ?5
UNION ALL
SELECT
  json_extract(fe.value, '$.family') AS "value"
FROM resources r
JOIN json_each(CAST(r.data AS TEXT), '$.name') fe ON 1=1
WHERE r.tenant_id = ?1
  AND r.resource_type = ?2
  AND r.is_deleted = 0
  AND r.last_updated >= ?3
  AND r.id COLLATE BINARY > ?4
  AND r.id COLLATE BINARY <= ?5
ORDER BY 1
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
      "value": "Patient"
    },
    {
      "type": "timestamp",
      "value": "2024-01-01T00:00:00+00:00"
    },
    {
      "type": "text",
      "value": "p-010"
    },
    {
      "type": "text",
      "value": "p-050"
    }
  ],
  "columns": [
    "value"
  ],
  "decodes": [
    "Text"
  ],
  "client_limit": 50
}
*/
