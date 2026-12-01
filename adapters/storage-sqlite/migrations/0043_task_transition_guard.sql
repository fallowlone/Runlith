CREATE TRIGGER task_transition_guard
BEFORE UPDATE OF state ON tasks
WHEN OLD.state <> NEW.state AND (OLD.state, NEW.state) NOT IN (
    ('DRAFT', 'READY'),
    ('READY', 'CLAIMED'),
    ('CLAIMED', 'RUNNING'),
    ('RUNNING', 'BLOCKED'),
    ('BLOCKED', 'RUNNING'),
    ('RUNNING', 'SUBMITTED'),
    ('SUBMITTED', 'AWAITING_REVIEW'),
    ('AWAITING_REVIEW', 'VERIFYING'),
    ('VERIFYING', 'COMPLETED'),
    ('VERIFYING', 'RETRY_READY'),
    ('RETRY_READY', 'RUNNING')
)
BEGIN
    SELECT RAISE(ABORT, 'invalid task lifecycle transition');
END;
