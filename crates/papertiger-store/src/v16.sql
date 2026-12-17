-- Run once, inside the writer transaction. The old tables have no durable REST IDs.
ALTER TABLE work_bindings RENAME TO old_bindings;
ALTER TABLE work_observations RENAME TO old_observations;
ALTER TABLE work_conflicts RENAME TO old_conflicts;
ALTER TABLE sync_outbox RENAME TO old_outbox;
DROP INDEX idx_work_conflicts_open;
DROP INDEX idx_sync_outbox_pending;

ALTER TABLE work_items ADD COLUMN publication_state TEXT NOT NULL DEFAULT 'unreviewed'
    CHECK(publication_state IN ('unreviewed','curated','revoked'));
ALTER TABLE work_items ADD COLUMN public_generation INTEGER NOT NULL DEFAULT 0;
ALTER TABLE work_items ADD COLUMN proof_epoch INTEGER NOT NULL DEFAULT 0;
ALTER TABLE work_items ADD COLUMN proof_digest TEXT;
ALTER TABLE work_items ADD COLUMN proof_gate_id INTEGER REFERENCES gates(gate_id);
ALTER TABLE work_items ADD COLUMN hold_count INTEGER NOT NULL DEFAULT 0;
CREATE INDEX idx_work_held ON work_items(work_uid) WHERE hold_count>0;
ALTER TABLE evidence_receipts ADD COLUMN work_proof_digest TEXT;
ALTER TABLE evidence_receipts ADD COLUMN work_proof_epoch INTEGER;
ALTER TABLE gates ADD COLUMN resolution_receipt_id TEXT REFERENCES evidence_receipts(receipt_id);
ALTER TABLE task_summary ADD COLUMN work_blockers INTEGER NOT NULL DEFAULT 0;

CREATE TABLE work_bindings (
    binding_id INTEGER PRIMARY KEY,
    work_uid TEXT NOT NULL REFERENCES work_items(work_uid),
    backend TEXT NOT NULL CHECK(backend='github'), repository TEXT COLLATE NOCASE NOT NULL,
    repository_id INTEGER, remote_issue_id INTEGER, remote_node_id TEXT, remote_number INTEGER, remote_url TEXT,
    identity_state TEXT NOT NULL CHECK(identity_state IN ('pending','legacy','confirmed','ambiguous')),
    body_mode TEXT NOT NULL DEFAULT 'observe' CHECK(body_mode IN ('observe','owned_plain')),
    base_revision TEXT, base_title TEXT, base_body TEXT, base_body_digest TEXT, base_remote_digest TEXT,
    generation INTEGER NOT NULL DEFAULT 0, updated_at TEXT NOT NULL,
    FOREIGN KEY(work_uid,base_revision) REFERENCES work_revisions(work_uid,revision_digest),
    UNIQUE(binding_id,work_uid),
    CHECK(identity_state='confirmed' OR (base_revision IS NULL AND body_mode='observe')),
    CHECK(identity_state!='confirmed' OR (coalesce(repository_id,0)>0 AND coalesce(remote_issue_id,0)>0
        AND coalesce(remote_number,0)>0 AND length(trim(coalesce(remote_node_id,'')))>0
        AND length(trim(coalesce(remote_url,'')))>0))
);
CREATE UNIQUE INDEX idx_target_slug ON work_bindings(work_uid,backend,repository) WHERE identity_state!='ambiguous';
CREATE UNIQUE INDEX idx_target_id ON work_bindings(work_uid,backend,repository_id) WHERE identity_state!='ambiguous' AND repository_id IS NOT NULL;
CREATE UNIQUE INDEX idx_issue_id ON work_bindings(backend,remote_issue_id) WHERE identity_state='confirmed';
CREATE UNIQUE INDEX idx_issue_node ON work_bindings(backend,remote_node_id) WHERE identity_state='confirmed';
CREATE UNIQUE INDEX idx_issue_locator ON work_bindings(backend,repository_id,remote_number) WHERE identity_state='confirmed';
CREATE UNIQUE INDEX idx_issue_slug ON work_bindings(backend,repository,remote_number) WHERE identity_state='confirmed';
CREATE INDEX idx_binding_repo ON work_bindings(backend,repository,work_uid);
CREATE INDEX idx_binding_work ON work_bindings(work_uid,identity_state);

CREATE TABLE work_observations (
    binding_id INTEGER PRIMARY KEY REFERENCES work_bindings(binding_id),
    source TEXT NOT NULL, remote_state TEXT NOT NULL, state_reason TEXT,
    assignees_json TEXT NOT NULL, labels_json TEXT NOT NULL, linked_prs_json TEXT NOT NULL,
    body_digest TEXT NOT NULL, structured_complete INTEGER NOT NULL, observed_at TEXT NOT NULL,
    raw_title TEXT, raw_body TEXT, updated_remote_at TEXT, remote_digest TEXT, dialect TEXT,
    coverage_json TEXT, relations_json TEXT,
    reviewable_pr_count INTEGER NOT NULL DEFAULT 0, blocking_count INTEGER NOT NULL DEFAULT 0, last_error TEXT
);
CREATE INDEX idx_reviewable ON work_observations(binding_id) WHERE reviewable_pr_count>0;
CREATE TABLE work_conflicts (
    conflict_id TEXT PRIMARY KEY, work_uid TEXT NOT NULL, binding_id INTEGER NOT NULL, field TEXT NOT NULL,
    base_value TEXT NOT NULL, local_value TEXT NOT NULL, remote_value TEXT NOT NULL,
    invalidates_proofs INTEGER NOT NULL DEFAULT 0, resolution TEXT, detected_at TEXT NOT NULL, resolved_at TEXT,
    base_revision TEXT, local_revision TEXT, remote_digest TEXT, generation INTEGER NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('open','awaiting_remote','resolved','superseded')),
    choice TEXT, chosen_json TEXT, fingerprint TEXT NOT NULL,
    FOREIGN KEY(binding_id,work_uid) REFERENCES work_bindings(binding_id,work_uid),
    CHECK((resolution IS NULL)=(status IN ('open','awaiting_remote')))
);
CREATE UNIQUE INDEX idx_open_field ON work_conflicts(binding_id,field) WHERE resolution IS NULL;
CREATE INDEX idx_work_conflicts_open ON work_conflicts(work_uid) WHERE resolution IS NULL;
CREATE TABLE work_legacy (
    kind TEXT NOT NULL, legacy_key TEXT NOT NULL, work_uid TEXT NOT NULL REFERENCES work_items(work_uid),
    row_json TEXT NOT NULL, reason TEXT NOT NULL, reviewed_at TEXT, PRIMARY KEY(kind,legacy_key)
);
CREATE INDEX idx_legacy_hold ON work_legacy(work_uid) WHERE reviewed_at IS NULL;

CREATE TABLE sync_outbox (
    operation_id TEXT PRIMARY KEY, work_uid TEXT NOT NULL, binding_id INTEGER NOT NULL,
    target_binding_id INTEGER REFERENCES work_bindings(binding_id),
    op_kind TEXT NOT NULL CHECK(op_kind IN ('create_issue','link_sub_issue','add_blocked_by')),
    expected_revision TEXT NOT NULL, payload_json TEXT NOT NULL, payload_digest TEXT NOT NULL,
    plan_digest TEXT NOT NULL, plan_json TEXT NOT NULL, approval_generation INTEGER NOT NULL, ordinal INTEGER NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('pending','blocked','deferred','sending','uncertain','received','done','quarantined','superseded')),
    attempts INTEGER NOT NULL DEFAULT 0, attempt_token TEXT, remote_receipt TEXT, last_error TEXT,
    created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
    FOREIGN KEY(binding_id,work_uid) REFERENCES work_bindings(binding_id,work_uid),
    CHECK((op_kind='create_issue')=(target_binding_id IS NULL))
);
CREATE UNIQUE INDEX idx_active_create ON sync_outbox(binding_id) WHERE op_kind='create_issue'
    AND state IN ('pending','blocked','deferred','sending','uncertain','received');
CREATE UNIQUE INDEX idx_active_link ON sync_outbox(binding_id,op_kind,target_binding_id) WHERE op_kind!='create_issue'
    AND state IN ('pending','blocked','deferred','sending','uncertain','received');
CREATE INDEX idx_active_work ON sync_outbox(work_uid) WHERE state IN ('uncertain','received','sending');
CREATE INDEX idx_plan_queue ON sync_outbox(plan_digest,state,ordinal,operation_id);
CREATE TABLE sync_drainer(slot INTEGER PRIMARY KEY CHECK(slot=1),owner TEXT NOT NULL,started_at TEXT NOT NULL);
CREATE TABLE sync_attempts(operation_id TEXT NOT NULL REFERENCES sync_outbox(operation_id),attempt INTEGER NOT NULL,
    token TEXT NOT NULL UNIQUE,started_at TEXT NOT NULL,finished_at TEXT,result TEXT,receipt_json TEXT,error TEXT,
    PRIMARY KEY(operation_id,attempt));

-- Archive the exact v15 columns, including untrusted base references and receipts.
-- Never choose a winner in a collision, including a case-only repository variant.
INSERT INTO work_legacy
SELECT 'binding',rowid,work_uid,json_object('work_uid',work_uid,'backend',backend,'repository',repository,
    'remote_node_id',remote_node_id,'remote_number',remote_number,'remote_url',remote_url,
    'base_revision',base_revision,'updated_at',updated_at),'identity and base require review',NULL FROM old_bindings;
INSERT INTO work_bindings(work_uid,backend,repository,remote_node_id,remote_number,remote_url,updated_at,identity_state)
SELECT work_uid,backend,repository,remote_node_id,remote_number,remote_url,updated_at,
    CASE WHEN count(*) OVER (PARTITION BY work_uid,backend,repository COLLATE NOCASE)>1
        OR (remote_node_id IS NOT NULL AND count(*) OVER (PARTITION BY backend,remote_node_id)>1)
        OR (remote_number IS NOT NULL AND count(*) OVER (PARTITION BY backend,repository COLLATE NOCASE,remote_number)>1)
        THEN 'ambiguous' ELSE 'legacy' END FROM old_bindings WHERE backend='github';
INSERT INTO work_legacy
SELECT 'observation',work_uid,work_uid,json_object('work_uid',work_uid,'source',source,'remote_state',remote_state,
    'assignees_json',assignees_json,'labels_json',labels_json,'linked_prs_json',linked_prs_json,'body_digest',body_digest,
    'structured_complete',structured_complete,'observed_at',observed_at),'incomplete legacy observation',NULL FROM old_observations;
INSERT INTO work_observations(binding_id,source,remote_state,assignees_json,labels_json,linked_prs_json,body_digest,
    structured_complete,observed_at,blocking_count,last_error)
SELECT b.binding_id,o.source,o.remote_state,o.assignees_json,o.labels_json,o.linked_prs_json,o.body_digest,0,o.observed_at,1,'legacy observation'
FROM old_observations o JOIN work_bindings b USING(work_uid) WHERE b.identity_state='legacy'
    AND (SELECT count(*) FROM old_bindings x WHERE x.work_uid=o.work_uid)=1;
INSERT INTO work_legacy
SELECT 'conflict',conflict_id,work_uid,json_object('conflict_id',conflict_id,'work_uid',work_uid,'field',field,
    'base_value',base_value,'local_value',local_value,'remote_value',remote_value,'invalidates_proofs',invalidates_proofs,
    'resolution',resolution,'detected_at',detected_at,'resolved_at',resolved_at),'untyped legacy conflict',
    CASE WHEN resolution IS NOT NULL THEN coalesce(resolved_at,detected_at) END FROM old_conflicts;
INSERT INTO work_legacy
SELECT 'operation',operation_id,work_uid,json_object('operation_id',operation_id,'work_uid',work_uid,'backend',backend,
    'repository',repository,'op_kind',op_kind,'expected_revision',expected_revision,'payload_json',payload_json,
    'state',state,'attempts',attempts,'remote_receipt',remote_receipt,'created_at',created_at,'updated_at',updated_at),
    CASE WHEN op_kind='create_issue' THEN 'verify possible prior create' ELSE 'legacy approval invalid' END,
    CASE WHEN state='done' THEN updated_at END FROM old_outbox;
UPDATE work_items SET hold_count=(SELECT count(*) FROM work_legacy l WHERE l.work_uid=work_items.work_uid AND reviewed_at IS NULL);
UPDATE task_summary SET work_blockers=(SELECT hold_count FROM task_work_bindings JOIN work_items USING(work_uid)
    WHERE task_id=task_summary.task_id) WHERE task_id IN (SELECT task_id FROM task_work_bindings);

-- Keep unassignable legacy holds visible without inventing a binding or typed values.
CREATE VIEW visible_work_conflicts AS
SELECT conflict_id,binding_id,work_uid,field,base_value,local_value,remote_value,invalidates_proofs,resolution,detected_at
FROM work_conflicts UNION ALL
SELECT 'legacy:'||kind||':'||legacy_key,NULL,work_uid,'legacy_'||kind,'','',reason,1,reviewed_at,'' FROM work_legacy;
