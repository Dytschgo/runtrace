CREATE TABLE IF NOT EXISTS request_cost_cursors (
    instance_id VARCHAR NOT NULL,
    file_key VARCHAR NOT NULL,
    cursor_json VARCHAR NOT NULL,
    PRIMARY KEY (instance_id, file_key)
);

CREATE TABLE IF NOT EXISTS request_cost_evidence (
    turn_id VARCHAR PRIMARY KEY,
    payload_hash VARCHAR NOT NULL,
    price_version VARCHAR NOT NULL,
    file_key VARCHAR NOT NULL,
    requests_json VARCHAR NOT NULL,
    tier VARCHAR,
    units BIGINT[],
    reconciled BOOLEAN NOT NULL
);
