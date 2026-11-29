-- Conservative file pruning for analytics. Each bound describes physical
-- records at publication. Superseded rows may widen it and remain harmless.
CREATE TABLE IF NOT EXISTS cold_record_bounds (
 generation BIGINT NOT NULL,
 sha256 VARCHAR NOT NULL,
 kind VARCHAR NOT NULL,
 first_us BIGINT,
 last_us BIGINT,
 PRIMARY KEY(generation,sha256,kind)
);
