-- Additive indexes on the existing v32 ledger. Build them once at the job
-- store's writable open; old binaries can still read and update the ledger.
CREATE INDEX IF NOT EXISTS daemon_jobs_collectible ON daemon_jobs (
    COALESCE(json_extract(body, '$.job.finished_at_ms'), json_extract(body, '$.job.updated_at_ms'))
) WHERE active = 0 AND json_extract(body, '$.controller_job.job_type') IS NOT 'workflow';
CREATE INDEX IF NOT EXISTS daemon_jobs_workflow_expiry ON daemon_jobs (
    COALESCE(json_extract(body, '$.job.finished_at_ms'), json_extract(body, '$.job.updated_at_ms'))
) WHERE active = 0 AND json_extract(body, '$.controller_job.job_type') = 'workflow'
  AND json_extract(body, '$.controller_job.request.expired_at_ms') IS NULL;
CREATE INDEX IF NOT EXISTS daemon_jobs_terminal_workspace_owner ON daemon_jobs (active)
WHERE active = 0 AND json_extract(body, '$.local_runner.workspace_owner_lease') IS NOT NULL;
