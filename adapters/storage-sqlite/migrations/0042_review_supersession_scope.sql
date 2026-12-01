CREATE TRIGGER review_record_supersession_scope
BEFORE INSERT ON review_records
WHEN NEW.supersedes IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM review_records AS parent
    WHERE parent.record_id = NEW.supersedes
      AND parent.record_id <> NEW.record_id
      AND parent.task_id = NEW.task_id
      AND parent.profile_id = NEW.profile_id
      AND parent.profile_revision = NEW.profile_revision
      AND parent.setting_revision = NEW.setting_revision
      AND parent.setting_path = NEW.setting_path
      AND parent.invalidated_at_ms IS NULL
      AND parent.superseded_by IS NULL
)
BEGIN
    SELECT RAISE(ABORT, 'review supersession must match the live task, profile and setting');
END;
