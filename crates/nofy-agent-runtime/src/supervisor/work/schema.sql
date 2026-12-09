CREATE INDEX IF NOT EXISTS agent_runtime_work_changes_root
    ON agent_runtime_work_changes(root_id, cursor);
CREATE INDEX IF NOT EXISTS agent_runtime_work_changes_node
    ON agent_runtime_work_changes(root_id, run_id, cursor);
CREATE INDEX IF NOT EXISTS agent_runtime_work_children_root
    ON agent_runtime_children(root_id, key);
CREATE INDEX IF NOT EXISTS idx_agent_runtime_children_run_id
    ON agent_runtime_children(run_id, root_id);
CREATE INDEX IF NOT EXISTS idx_agent_runtime_children_bg_session
    ON agent_runtime_children(session_id, work_id)
    WHERE mode = 'background';
CREATE UNIQUE INDEX IF NOT EXISTS idx_agent_runtime_children_bg_cmd
    ON agent_runtime_children(session_id, command_id)
    WHERE mode = 'background';
CREATE INDEX IF NOT EXISTS agent_runtime_work_approval_run
    ON agent_runtime_approvals(run_id, decision, key);
CREATE INDEX IF NOT EXISTS idx_agent_runtime_commands_run
    ON agent_runtime_commands(run_id, sequence);
CREATE INDEX IF NOT EXISTS idx_agent_runtime_commands_cancel_unack
    ON agent_runtime_commands(acknowledged, json_extract(address, '$.run_id'), json_extract(address, '$.root_run_id'))
    WHERE kind = 'cancel' AND acknowledged = 0;

CREATE TRIGGER IF NOT EXISTS agent_runtime_work_queued AFTER INSERT ON agent_runtime_jobs
WHEN NEW.managed_payload IS NOT NULL
BEGIN
    INSERT INTO agent_runtime_work_changes(root_id, run_id, change_kind, native_status)
    VALUES(NEW.run_id, NEW.run_id, 'run', 'queued');
END;
CREATE TRIGGER IF NOT EXISTS agent_runtime_work_managed_attached AFTER UPDATE OF managed_payload ON agent_runtime_jobs
WHEN OLD.managed_payload IS NULL AND NEW.managed_payload IS NOT NULL
BEGIN
    INSERT INTO agent_runtime_work_changes(root_id, run_id, change_kind, native_status)
    VALUES(NEW.run_id, NEW.run_id, 'run', NEW.status);
END;
CREATE TRIGGER IF NOT EXISTS agent_runtime_work_job_update AFTER UPDATE OF status ON agent_runtime_jobs
WHEN NEW.status IS NOT OLD.status AND (NEW.status IN ('cancelled', 'abandoned', 'running')
    OR NOT EXISTS(SELECT 1 FROM agent_runtime_runs WHERE id = NEW.run_id))
BEGIN
    INSERT INTO agent_runtime_work_changes(root_id, run_id, change_kind, native_status)
    VALUES(NEW.run_id, NEW.run_id, 'job', NEW.status);
END;
CREATE TRIGGER IF NOT EXISTS agent_runtime_work_run_insert AFTER INSERT ON agent_runtime_runs
BEGIN
    INSERT INTO agent_runtime_work_changes(root_id, run_id, change_kind, native_status)
    VALUES(NEW.id, NEW.id, 'run', json_extract(NEW.payload, '$.status'));
END;
CREATE TRIGGER IF NOT EXISTS agent_runtime_work_run_update AFTER UPDATE OF payload ON agent_runtime_runs
WHEN json_extract(NEW.payload, '$.status') IS NOT json_extract(OLD.payload, '$.status')
BEGIN
    INSERT INTO agent_runtime_work_changes(root_id, run_id, change_kind, native_status)
    VALUES(NEW.id, NEW.id, 'run', json_extract(NEW.payload, '$.status'));
END;
CREATE TRIGGER IF NOT EXISTS agent_runtime_work_child_insert AFTER INSERT ON agent_runtime_children
WHEN NEW.mode = 'attached'
BEGIN
    INSERT INTO agent_runtime_work_changes(root_id, run_id, change_kind, native_status)
    VALUES(NEW.root_id, NEW.run_id, 'child', json_extract(NEW.payload, '$.status'));
END;
CREATE TRIGGER IF NOT EXISTS agent_runtime_work_child_update AFTER UPDATE OF payload ON agent_runtime_children
WHEN NEW.mode = 'attached' AND json_extract(NEW.payload, '$.status') IS NOT json_extract(OLD.payload, '$.status')
BEGIN
    INSERT INTO agent_runtime_work_changes(root_id, run_id, change_kind, native_status)
    VALUES(NEW.root_id, NEW.run_id, 'child', json_extract(NEW.payload, '$.status'));
END;
CREATE TRIGGER IF NOT EXISTS agent_runtime_work_approval_insert AFTER INSERT ON agent_runtime_approvals
WHEN NEW.decision IS NULL
BEGIN
    INSERT INTO agent_runtime_work_changes(root_id, run_id, change_kind)
    VALUES(coalesce((SELECT root_id FROM agent_runtime_children
        WHERE mode = 'attached' AND run_id = NEW.run_id LIMIT 1), NEW.run_id), NEW.run_id, 'approval_requested');
END;
CREATE TRIGGER IF NOT EXISTS agent_runtime_work_approval_decision AFTER UPDATE OF decision ON agent_runtime_approvals
WHEN NEW.decision IS NOT OLD.decision
BEGIN
    INSERT INTO agent_runtime_work_changes(root_id, run_id, change_kind)
    VALUES(coalesce((SELECT root_id FROM agent_runtime_children
        WHERE mode = 'attached' AND run_id = NEW.run_id LIMIT 1), NEW.run_id), NEW.run_id, 'approval_decided');
END;
CREATE TRIGGER IF NOT EXISTS agent_runtime_work_cancel_insert AFTER INSERT ON agent_runtime_commands
WHEN NEW.kind = 'cancel'
BEGIN
    INSERT INTO agent_runtime_work_changes(root_id, run_id, change_kind)
    VALUES(json_extract(NEW.address, '$.root_run_id'), json_extract(NEW.address, '$.run_id'), 'cancel_requested');
END;
CREATE TRIGGER IF NOT EXISTS agent_runtime_work_cancel_ack AFTER UPDATE OF acknowledged ON agent_runtime_commands
WHEN NEW.kind = 'cancel' AND NEW.acknowledged IS NOT OLD.acknowledged
BEGIN
    INSERT INTO agent_runtime_work_changes(root_id, run_id, change_kind)
    VALUES(json_extract(NEW.address, '$.root_run_id'), json_extract(NEW.address, '$.run_id'), 'cancel_acknowledged');
END;
CREATE TRIGGER IF NOT EXISTS agent_runtime_work_action_insert AFTER INSERT ON agent_runtime_commands
WHEN NEW.scope = '' AND NEW.kind != 'cancel'
BEGIN
    INSERT INTO agent_runtime_work_changes(root_id, run_id, change_kind)
    VALUES(NEW.run_id, coalesce(json_extract(NEW.payload, '$.command.target_run_id'), NEW.run_id), 'command_accepted');
END;
CREATE TRIGGER IF NOT EXISTS agent_runtime_work_action_update AFTER UPDATE OF result ON agent_runtime_commands
WHEN NEW.scope = '' AND NEW.kind != 'cancel' AND NEW.result IS NOT NULL AND OLD.result IS NULL
BEGIN
    INSERT INTO agent_runtime_work_changes(root_id, run_id, change_kind)
    VALUES(NEW.run_id, coalesce(json_extract(NEW.payload, '$.command.target_run_id'), NEW.run_id), 'command_finished');
END;
