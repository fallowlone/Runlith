-- Hex paths (4096 bytes), octal modes and SHA-256 digests for up to 16384 deletions.
CREATE TABLE candidate_input_assessments_new (
    assessment_id TEXT PRIMARY KEY CHECK (length(trim(assessment_id)) > 0 AND length(assessment_id) <= 1024),
    effect_id TEXT NOT NULL UNIQUE REFERENCES observed_effects(effect_id),
    task_id TEXT NOT NULL REFERENCES tasks(id),
    execution_id TEXT NOT NULL REFERENCES executions(id),
    attempt_id TEXT NOT NULL REFERENCES execution_attempts(attempt_id),
    subject_ref TEXT NOT NULL CHECK (length(trim(subject_ref)) > 0 AND length(subject_ref) <= 1024),
    requirement_revision TEXT NOT NULL CHECK (length(requirement_revision) <= 1024),
    policy_revision INTEGER NOT NULL CHECK (policy_revision > 0),
    policy_fingerprint TEXT NOT NULL CHECK (length(policy_fingerprint) <= 1024),
    criterion_id TEXT NOT NULL CHECK (length(criterion_id) <= 1024),
    selector TEXT NOT NULL CHECK (selector = 'candidate.file-contains.v1'),
    selector_path TEXT NOT NULL CHECK (length(selector_path) BETWEEN 1 AND 4096),
    selector_literal TEXT NOT NULL CHECK (length(selector_literal) BETWEEN 1 AND 4096),
    invocation_id TEXT NOT NULL CHECK (length(invocation_id) <= 1024),
    evaluator_ref TEXT NOT NULL CHECK (length(evaluator_ref) <= 1024),
    runtime_ref TEXT NOT NULL CHECK (length(runtime_ref) <= 1024),
    enforcement_ref TEXT NOT NULL CHECK (length(enforcement_ref) <= 1024),
    base_commit_oid TEXT NOT NULL CHECK (length(base_commit_oid) IN (40,64)),
    base_tree_oid TEXT NOT NULL CHECK (length(base_tree_oid) IN (40,64)),
    base_manifest_sha256 TEXT NOT NULL CHECK (base_manifest_sha256 GLOB 'sha256:*' AND length(base_manifest_sha256) = 71),
    candidate_commit_oid TEXT NOT NULL CHECK (length(candidate_commit_oid) IN (40,64)),
    candidate_tree_oid TEXT NOT NULL CHECK (length(candidate_tree_oid) IN (40,64)),
    candidate_manifest_sha256 TEXT NOT NULL CHECK (candidate_manifest_sha256 GLOB 'sha256:*' AND length(candidate_manifest_sha256) = 71),
    checkpoints TEXT NOT NULL CHECK (length(checkpoints) > 0 AND length(checkpoints) <= 65536),
    integrity_outcome TEXT NOT NULL CHECK (integrity_outcome IN ('INTACT','MISMATCH')),
    started_at_ms INTEGER NOT NULL CHECK (started_at_ms >= 0),
    completed_at_ms INTEGER NOT NULL CHECK (completed_at_ms >= started_at_ms),
    deletions TEXT NOT NULL CHECK (length(deletions) <= 135528471),
    invocation_descriptor_version INTEGER NOT NULL CHECK (invocation_descriptor_version = 1),
    invocation_descriptor_sha256 TEXT NOT NULL CHECK (invocation_descriptor_sha256 GLOB 'sha256:*' AND length(invocation_descriptor_sha256) = 71),
    evaluator_executable TEXT NOT NULL CHECK (length(evaluator_executable) BETWEEN 1 AND 4096),
    toolchain_ref TEXT NOT NULL CHECK (length(toolchain_ref) BETWEEN 1 AND 1024),
    runner_backend TEXT NOT NULL CHECK (length(runner_backend) BETWEEN 1 AND 256),
    runner_plan_sha256 TEXT NOT NULL CHECK (runner_plan_sha256 GLOB 'sha256:*' AND length(runner_plan_sha256) = 71),
    runner_enforced_axes INTEGER NOT NULL CHECK (runner_enforced_axes BETWEEN 3 AND 7),
    runner_env_isolated INTEGER NOT NULL CHECK (runner_env_isolated = 1)
);

INSERT INTO candidate_input_assessments_new SELECT * FROM candidate_input_assessments;
DROP TABLE candidate_input_assessments;
ALTER TABLE candidate_input_assessments_new RENAME TO candidate_input_assessments;

CREATE INDEX candidate_input_assessments_task_idx ON candidate_input_assessments(task_id, execution_id, attempt_id, completed_at_ms);

CREATE TRIGGER candidate_input_assessments_require_selection
BEFORE INSERT ON candidate_input_assessments
WHEN NOT EXISTS (
    SELECT 1 FROM candidate_input_operations
    WHERE execution_id = NEW.execution_id AND attempt_id = NEW.attempt_id
)
BEGIN
    SELECT RAISE(ABORT, 'candidate assessment requires its selection row');
END;
