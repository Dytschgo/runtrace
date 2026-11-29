ALTER TABLE request_cost_evidence ADD COLUMN IF NOT EXISTS write_5m BIGINT DEFAULT 0;
ALTER TABLE request_cost_evidence ADD COLUMN IF NOT EXISTS write_1h BIGINT DEFAULT 0;
ALTER TABLE request_cost_evidence ADD COLUMN IF NOT EXISTS unknown_ttl_units BIGINT;
ALTER TABLE request_cost_evidence ADD COLUMN IF NOT EXISTS alternative_requests_json VARCHAR;
