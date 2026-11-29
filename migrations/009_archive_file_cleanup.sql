-- Durable ownership of an attempt's final and staging names, or of a retired
-- segment whose manifest row was removed in the same transaction.
CREATE TABLE IF NOT EXISTS archive_file_cleanup (
 path VARCHAR PRIMARY KEY,
 retired_sha256 VARCHAR
);
