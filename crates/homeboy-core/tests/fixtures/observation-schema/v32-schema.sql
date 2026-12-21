-- Observation schema captured before the in-place v33 migration.
CREATE TABLE artifact_publication_intents (
    publication_id TEXT NOT NULL,
    artifact_id TEXT NOT NULL,
    staging_path TEXT NOT NULL,
    final_path TEXT NOT NULL,
    owner_token TEXT,
    lease_expires_at_ms INTEGER,
    PRIMARY KEY(publication_id, artifact_id)
);

CREATE TABLE artifacts (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    path TEXT NOT NULL,
    sha256 TEXT,
    size_bytes INTEGER,
    mime TEXT,
    created_at TEXT NOT NULL,
    artifact_type TEXT NOT NULL DEFAULT 'file',
    metadata_json TEXT NOT NULL DEFAULT '{}',
    url TEXT,
    public_url TEXT,
    viewer_url TEXT,
    viewer_links_json TEXT NOT NULL DEFAULT '[]',
    artifact_handle TEXT,
    failure_diagnostic INTEGER,
    failure_diagnostic_rank TEXT,
    FOREIGN KEY(run_id) REFERENCES runs(id)
);

CREATE TABLE control_plane_action_claims (
    run_id TEXT NOT NULL,
    idempotency_digest TEXT NOT NULL,
    request_digest TEXT NOT NULL,
    state TEXT NOT NULL,
    owner_pid INTEGER NOT NULL,
    owner_start_identity_json TEXT,
    accepted_at TEXT NOT NULL,
    acknowledgement_json TEXT,
    completed_at TEXT,
    intent_json TEXT,
    fence_json TEXT,
    effect_id TEXT,
    outbox_state TEXT,
    lease_owner TEXT,
    lease_fence INTEGER NOT NULL DEFAULT 0,
    lease_expires_at TEXT,
    terminal_json TEXT,
    audit_json TEXT,
    PRIMARY KEY(run_id, idempotency_digest),
    FOREIGN KEY(run_id) REFERENCES runs(id),
    CHECK(length(idempotency_digest) = 64),
    CHECK(length(request_digest) = 64),
    CHECK(state IN ('running', 'completed'))
);

CREATE TABLE control_plane_event_appends (
    run_id TEXT NOT NULL,
    idempotency_digest TEXT NOT NULL,
    request_digest TEXT NOT NULL,
    event_id TEXT NOT NULL,
    sequence INTEGER NOT NULL,
    event_json TEXT,
    created_at TEXT NOT NULL,
    durable_event_json TEXT,
    PRIMARY KEY(run_id, idempotency_digest),
    UNIQUE(run_id, sequence),
    UNIQUE(event_id),
    FOREIGN KEY(run_id) REFERENCES runs(id),
    CHECK(length(idempotency_digest) = 64),
    CHECK(length(request_digest) = 64),
    CHECK(sequence > 0)
);

CREATE TABLE control_plane_resource_aliases (
    resource_type TEXT NOT NULL,
    alias TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    PRIMARY KEY(resource_type, alias),
    FOREIGN KEY(resource_type, resource_id)
        REFERENCES control_plane_resources(resource_type, resource_id)
);

CREATE TABLE control_plane_resources (
    resource_type TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    version TEXT NOT NULL,
    state TEXT NOT NULL,
    eligibility_json TEXT NOT NULL DEFAULT '{}',
    provenance_json TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY(resource_type, resource_id)
);

CREATE TABLE control_plane_work_intents (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    version INTEGER NOT NULL,
    payload_json TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending',
    receipt_json TEXT,
    created_at TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_ms INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    FOREIGN KEY(run_id) REFERENCES runs(id) ON DELETE CASCADE,
    CHECK(state IN ('pending', 'submitted')),
    CHECK(version > 0)
);

CREATE TABLE controller_completions (
    job_id TEXT PRIMARY KEY NOT NULL,
    payload TEXT NOT NULL
);

CREATE TABLE coordination_audit (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    namespace TEXT NOT NULL,
    subject_key TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    event TEXT NOT NULL,
    payload_json TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE coordination_fences (
    namespace TEXT NOT NULL,
    lease_key TEXT NOT NULL,
    last_fence INTEGER NOT NULL,
    PRIMARY KEY(namespace, lease_key),
    CHECK(last_fence > 0)
);

CREATE TABLE coordination_leases (
    namespace TEXT NOT NULL,
    lease_key TEXT NOT NULL,
    holder_token TEXT NOT NULL,
    fence INTEGER NOT NULL,
    owner_pid INTEGER,
    owner_host TEXT,
    owner_start_identity_json TEXT,
    acquired_at_ms INTEGER NOT NULL,
    renewed_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    weight_json TEXT NOT NULL DEFAULT '{}',
    payload_json TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY(namespace, lease_key, holder_token),
    CHECK(fence > 0)
);

CREATE TABLE coordination_records (
    namespace TEXT NOT NULL,
    record_key TEXT NOT NULL,
    revision INTEGER NOT NULL,
    state TEXT NOT NULL,
    payload_json TEXT NOT NULL DEFAULT '{}',
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER,
    PRIMARY KEY(namespace, record_key),
    CHECK(revision > 0)
);

CREATE TABLE daemon_job_events (
    job_id TEXT NOT NULL,
    sequence INTEGER NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (job_id, sequence)
) WITHOUT ROWID;

CREATE TABLE daemon_job_submissions (
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    job_id TEXT NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (kind, key)
);

CREATE TABLE daemon_jobs (
    job_id TEXT PRIMARY KEY NOT NULL,
    status TEXT NOT NULL,
    active INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    body TEXT NOT NULL
);

CREATE TABLE daemon_store_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    generation INTEGER NOT NULL,
    compaction TEXT
);

CREATE TABLE findings (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    tool TEXT NOT NULL,
    rule TEXT,
    file TEXT,
    line INTEGER,
    severity TEXT,
    fingerprint TEXT,
    message TEXT NOT NULL,
    fixable INTEGER,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    FOREIGN KEY(run_id) REFERENCES runs(id)
);

CREATE TABLE replay_tombstones (
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    job_id TEXT NOT NULL,
    terminal_job TEXT,
    PRIMARY KEY (kind, key)
);

CREATE TABLE runs (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    component_id TEXT,
    started_at TEXT NOT NULL,
    finished_at TEXT,
    status TEXT NOT NULL,
    command TEXT,
    cwd TEXT,
    homeboy_version TEXT,
    git_sha TEXT,
    rig_id TEXT,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    -- Control-plane mission this run belongs to. A run is its own mission
    -- when unset; missions are derived from runs, never stored separately.
    mission_id TEXT
);

CREATE TABLE schema_migrations (
    version INTEGER PRIMARY KEY,
    applied_at TEXT NOT NULL
);

CREATE TABLE step_terminal_deliveries (
    job_id TEXT PRIMARY KEY NOT NULL,
    payload TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_ms INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    receipt TEXT
);

CREATE TABLE trace_runs (
    run_id TEXT PRIMARY KEY,
    component_id TEXT NOT NULL,
    rig_id TEXT,
    scenario_id TEXT NOT NULL,
    status TEXT NOT NULL,
    baseline_status TEXT,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    FOREIGN KEY(run_id) REFERENCES runs(id)
);

CREATE TABLE trace_spans (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    span_id TEXT NOT NULL,
    status TEXT NOT NULL,
    duration_ms REAL,
    from_event TEXT,
    to_event TEXT,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    FOREIGN KEY(run_id) REFERENCES runs(id)
);

CREATE TABLE workflow_cadences (
    workflow TEXT PRIMARY KEY NOT NULL,
    next_due_ms INTEGER NOT NULL,
    body TEXT NOT NULL
);

CREATE INDEX daemon_job_events_sequence
    ON daemon_job_events (sequence);

CREATE INDEX daemon_job_submissions_job
    ON daemon_job_submissions (kind, job_id);

CREATE INDEX daemon_jobs_active ON daemon_jobs (active);

CREATE INDEX idx_agent_task_active_scope
    ON runs (
        json_extract(metadata_json, '$.agent_task_run.metadata.client_context.caller_context'),
        json_extract(metadata_json, '$.agent_task_run.metadata.caller_workspace.repository'),
        json_extract(metadata_json, '$.agent_task_run.metadata.caller_workspace.working_directory'),
        id
    )
    WHERE kind = 'agent-task'
      AND json_extract(metadata_json, '$.agent_task_run.state') IN ('queued', 'running')
      AND (json_type(metadata_json, '$.agent_task_run.metadata.caller_workspace') IS NOT NULL
           OR json_type(metadata_json, '$.agent_task_run.metadata.cook_id') = 'text');

CREATE INDEX idx_artifact_publication_intents_lease
    ON artifact_publication_intents(lease_expires_at_ms);

CREATE INDEX idx_artifact_publication_intents_publication
    ON artifact_publication_intents(publication_id);

CREATE INDEX idx_artifacts_created_at
    ON artifacts(created_at ASC, id ASC);

CREATE INDEX idx_artifacts_failure_diagnostic
    ON artifacts(run_id, failure_diagnostic, failure_diagnostic_rank);

CREATE UNIQUE INDEX idx_artifacts_handle
    ON artifacts(artifact_handle);

CREATE INDEX idx_artifacts_run_created
    ON artifacts(run_id, created_at ASC, id ASC);

CREATE INDEX idx_artifacts_run_fixture_created
    ON artifacts(run_id, json_extract(metadata_json, '$.fixture_id'), created_at ASC, id ASC);

CREATE INDEX idx_artifacts_run_kind_created
    ON artifacts(run_id, kind, created_at ASC, id ASC);

CREATE INDEX idx_artifacts_run_mime_created
    ON artifacts(run_id, mime, created_at ASC, id ASC);

CREATE INDEX idx_artifacts_run_scenario_created
    ON artifacts(run_id, json_extract(metadata_json, '$.scenario_id'), created_at ASC, id ASC);

CREATE INDEX idx_artifacts_run_surface_created
    ON artifacts(run_id, json_extract(metadata_json, '$.surface_id'), created_at ASC, id ASC);

CREATE UNIQUE INDEX idx_control_plane_action_claims_effect_id
    ON control_plane_action_claims(effect_id) WHERE effect_id IS NOT NULL;

CREATE INDEX idx_control_plane_action_claims_outbox
    ON control_plane_action_claims(outbox_state, lease_expires_at, accepted_at);

CREATE INDEX idx_control_plane_action_claims_run_state
    ON control_plane_action_claims(run_id, state);

CREATE INDEX idx_control_plane_event_appends_run_durable
    ON control_plane_event_appends(run_id, sequence)
    WHERE durable_event_json IS NOT NULL;

CREATE INDEX idx_control_plane_event_appends_run_retained
    ON control_plane_event_appends(run_id, sequence) WHERE event_json IS NOT NULL;

CREATE INDEX idx_control_plane_event_appends_run_sequence
    ON control_plane_event_appends(run_id, sequence);

CREATE INDEX idx_control_plane_resource_aliases_target
    ON control_plane_resource_aliases(resource_type, resource_id);

CREATE INDEX idx_control_plane_work_intents_pending
    ON control_plane_work_intents(created_at, id) WHERE state = 'pending';

CREATE INDEX idx_coordination_audit_subject
    ON coordination_audit(namespace, subject_key, sequence DESC);

CREATE INDEX idx_coordination_leases_expiry
    ON coordination_leases(namespace, expires_at_ms);

CREATE INDEX idx_findings_fingerprint
    ON findings(fingerprint);

CREATE INDEX idx_findings_run
    ON findings(run_id);

CREATE INDEX idx_findings_tool_file
    ON findings(tool, file);

CREATE INDEX idx_runs_kind_component_started_at_desc
    ON runs(kind, component_id, started_at DESC, id DESC);

CREATE INDEX idx_runs_metadata_retry_of
    ON runs(json_extract(metadata_json, '$.agent_task_run.metadata.retry_of'));

CREATE INDEX idx_runs_mission_started_at
    ON runs(mission_id, started_at ASC, id ASC)
    WHERE mission_id IS NOT NULL;

CREATE UNIQUE INDEX idx_runs_one_running_runner_exec_recovery
    ON runs(kind)
    WHERE kind = 'runner_exec_recovery' AND status = 'running';

CREATE INDEX idx_runs_started_at_desc
    ON runs(started_at DESC, id DESC);

CREATE INDEX idx_runs_status_finished_at
    ON runs(status, finished_at ASC, id ASC);

CREATE INDEX idx_runs_status_started_at_desc
    ON runs(status, started_at DESC, id DESC);

CREATE INDEX idx_trace_runs_component_scenario
    ON trace_runs(component_id, scenario_id);

CREATE INDEX idx_trace_runs_rig
    ON trace_runs(rig_id);

CREATE INDEX idx_trace_spans_run
    ON trace_spans(run_id);

CREATE INDEX replay_tombstones_job_identity
    ON replay_tombstones (kind, job_id);

CREATE INDEX step_terminal_deliveries_pending
    ON step_terminal_deliveries(next_attempt_ms) WHERE receipt IS NULL;

CREATE TRIGGER runs_mission_is_immutable
    BEFORE UPDATE OF mission_id ON runs
    WHEN OLD.mission_id IS NOT NULL AND NEW.mission_id IS NOT OLD.mission_id
BEGIN
    SELECT RAISE(ABORT, 'run cannot move to a different mission');
END;
