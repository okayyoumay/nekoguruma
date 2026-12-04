-- When the agent's latest capabilities report was stored (design 9.5, ADR-521 item 5).
--
--   capabilities_at  when the delivery queue last wrote `agents.capabilities` from a report the
--                    agent sent on a live connection; null until it has stored one. The stored
--                    report is for operators and later routes: the queue delivers by the report
--                    of the agent's current connection, which it holds in memory, never by this
--                    row
ALTER TABLE agents ADD COLUMN capabilities_at timestamptz;
