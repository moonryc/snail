-- Explicit administrator setup for a new disposable fixture server only.
-- The query-count evaluator never changes another database's CONNECT grants.
REVOKE CONNECT ON DATABASE postgres, template0, template1 FROM PUBLIC;
