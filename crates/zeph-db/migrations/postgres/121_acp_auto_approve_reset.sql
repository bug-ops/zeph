-- Levels stored before the auto-approve level was enforced must not start approving calls, so
-- every stored level is reset once (spec 013).
UPDATE acp_sessions SET auto_approve_level = 'suggest' WHERE auto_approve_level <> 'suggest';
