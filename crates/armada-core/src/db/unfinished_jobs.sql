SELECT record_json FROM jobs
WHERE json_valid(record_json) AND json_extract(record_json, '$.status') IN ('queued', 'running')
