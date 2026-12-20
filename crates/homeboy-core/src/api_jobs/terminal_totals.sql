-- Materialize the ordinary terminal count and payload size once. Maintain it
-- in the ledger so peer connections participate without sharing a cache.
-- The job/event keys are immutable in the ledger's write paths.
CREATE TABLE IF NOT EXISTS daemon_terminal_totals (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    jobs INTEGER NOT NULL,
    bytes INTEGER NOT NULL
);
INSERT INTO daemon_terminal_totals (id, jobs, bytes)
SELECT 1,
    (SELECT COUNT(*) FROM daemon_jobs INDEXED BY daemon_jobs_collectible
        WHERE active = 0 AND json_extract(body, '$.controller_job.job_type') IS NOT 'workflow'),
    (SELECT COALESCE(SUM(octet_length(j.body) + COALESCE((
        SELECT SUM(octet_length(e.body)) FROM daemon_job_events e WHERE e.job_id = j.job_id
    ), 0)), 0)
    FROM daemon_jobs j INDEXED BY daemon_jobs_collectible
    WHERE j.active = 0 AND json_extract(j.body, '$.controller_job.job_type') IS NOT 'workflow')
WHERE NOT EXISTS (SELECT 1 FROM daemon_terminal_totals WHERE id = 1);

CREATE TRIGGER IF NOT EXISTS daemon_terminal_job_insert AFTER INSERT ON daemon_jobs
WHEN NEW.active = 0 AND json_extract(NEW.body, '$.controller_job.job_type') IS NOT 'workflow'
BEGIN
    UPDATE daemon_terminal_totals SET jobs = jobs + 1, bytes = bytes + octet_length(NEW.body)
        + COALESCE((SELECT SUM(octet_length(body)) FROM daemon_job_events WHERE job_id = NEW.job_id), 0);
END;
CREATE TRIGGER IF NOT EXISTS daemon_terminal_job_delete AFTER DELETE ON daemon_jobs
WHEN OLD.active = 0 AND json_extract(OLD.body, '$.controller_job.job_type') IS NOT 'workflow'
BEGIN
    UPDATE daemon_terminal_totals SET jobs = jobs - 1, bytes = bytes - octet_length(OLD.body)
        - COALESCE((SELECT SUM(octet_length(body)) FROM daemon_job_events WHERE job_id = OLD.job_id), 0);
END;
CREATE TRIGGER IF NOT EXISTS daemon_terminal_job_update AFTER UPDATE ON daemon_jobs
WHEN OLD.active = 0 OR NEW.active = 0
BEGIN
    UPDATE daemon_terminal_totals
    SET (jobs, bytes) = (
        SELECT jobs + added - removed,
               bytes + added * octet_length(NEW.body) - removed * octet_length(OLD.body)
                 + (added - removed) * CASE WHEN added != removed THEN COALESCE((
                     SELECT SUM(octet_length(body)) FROM daemon_job_events WHERE job_id = NEW.job_id
                   ), 0) ELSE 0 END
        FROM (SELECT
            (NEW.active = 0 AND json_extract(NEW.body, '$.controller_job.job_type') IS NOT 'workflow') AS added,
            (OLD.active = 0 AND json_extract(OLD.body, '$.controller_job.job_type') IS NOT 'workflow') AS removed)
    )
    WHERE (NEW.active = 0 AND json_extract(NEW.body, '$.controller_job.job_type') IS NOT 'workflow')
       OR (OLD.active = 0 AND json_extract(OLD.body, '$.controller_job.job_type') IS NOT 'workflow');
END;
CREATE TRIGGER IF NOT EXISTS daemon_terminal_event_insert AFTER INSERT ON daemon_job_events
WHEN EXISTS (SELECT 1 FROM daemon_jobs WHERE job_id = NEW.job_id AND active = 0
             AND json_extract(body, '$.controller_job.job_type') IS NOT 'workflow')
BEGIN
    UPDATE daemon_terminal_totals SET bytes = bytes + octet_length(NEW.body);
END;
CREATE TRIGGER IF NOT EXISTS daemon_terminal_event_delete AFTER DELETE ON daemon_job_events
WHEN EXISTS (SELECT 1 FROM daemon_jobs WHERE job_id = OLD.job_id AND active = 0
             AND json_extract(body, '$.controller_job.job_type') IS NOT 'workflow')
BEGIN
    UPDATE daemon_terminal_totals SET bytes = bytes - octet_length(OLD.body);
END;
CREATE TRIGGER IF NOT EXISTS daemon_terminal_event_update AFTER UPDATE OF body ON daemon_job_events
WHEN EXISTS (SELECT 1 FROM daemon_jobs WHERE job_id = NEW.job_id AND active = 0
             AND json_extract(body, '$.controller_job.job_type') IS NOT 'workflow')
BEGIN
    UPDATE daemon_terminal_totals SET bytes = bytes + octet_length(NEW.body) - octet_length(OLD.body);
END;
