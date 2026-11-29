CREATE TABLE IF NOT EXISTS spend_reservations (
  id VARCHAR PRIMARY KEY,
  expires_us BIGINT NOT NULL,
  finished_us BIGINT,
  record_id VARCHAR UNIQUE,
  payload VARCHAR NOT NULL
);
