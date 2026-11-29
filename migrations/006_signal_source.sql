-- Persist the writer-supplied `source` of a node (signals carried it on the wire but it
-- was dropped on write). Nullable with no default: purely additive and instant in SQLite,
-- so it is safe on an existing database. Existing rows stay NULL and read back as "unknown".
ALTER TABLE nodes ADD COLUMN source TEXT NULL;
