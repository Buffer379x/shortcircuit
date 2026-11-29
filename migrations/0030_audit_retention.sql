-- Keep security-relevant audit entries and their notifications independent of later activity.
--
-- * `admin_audit` accepts `link_target_change` and `link_history_purge`, and the `anonymous`
--   actor for refused sign-in, setup, and recovery attempts. Every earlier action stays accepted,
--   and existing entries keep their IDs, values, and details. The ID sequence carries forward.
-- * Refused entries are aggregated: a refused entry for the same action and actor within the
--   same UTC minute increments `details.count` of the first one instead of adding a row. An entry
--   without a count stands for one attempt.
-- * The 1,000-row trim no longer removes successful or failed security-relevant entries that
--   are younger than 90 days. Older ones count toward the 1,000 rows again.
-- * A security notification is queued in the same statement as its audit entry, while
--   `notification_state.security_events` is 1. The server sets that flag from the effective
--   settings at startup and whenever Settings > Operations changes them, so a later change of
--   the event selection cannot suppress the notification of an earlier entry.
DROP TRIGGER admin_audit_trim;

CREATE TABLE admin_audit_next (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    action TEXT NOT NULL CHECK (action IN (
        'setup_token_issued', 'recovery_token_issued', 'account_setup', 'login', 'account_recovery',
        'password_change', 'key_create', 'key_rotate', 'key_revoke', 'backup_authorize',
        'backup_download', 'restore_authorize', 'restore_validate', 'restore_stage',
        'restore_cancel', 'restore_apply', 'monitoring_update', 'destination_policy_update',
        'operations_settings_authorize', 'operations_settings_update',
        'public_pages_update', 'public_pages_reset', 'public_pages_import',
        'domain_delete', 'link_target_change', 'link_history_purge'
    )),
    actor TEXT NOT NULL CHECK (actor IN ('admin', 'system', 'api_key', 'anonymous')),
    actor_id INTEGER,
    object_id INTEGER CHECK (object_id > 0),
    outcome TEXT NOT NULL CHECK (outcome IN ('success', 'rejected', 'failed')),
    details TEXT CHECK (
        details IS NULL OR (
            length(details) <= 1024 AND json_valid(details) AND json_type(details) = 'object'
        )
    ),
    CHECK (
        (actor = 'system' AND actor_id IS NULL) OR
        (actor = 'anonymous' AND actor_id IS NULL) OR
        (actor = 'admin' AND actor_id IS 1) OR
        (actor = 'api_key' AND actor_id IS NOT NULL AND actor_id > 0)
    )
) STRICT;

INSERT INTO admin_audit_next (id, created_at, action, actor, actor_id, object_id, outcome, details)
SELECT id, created_at, action, actor, actor_id, object_id, outcome, details FROM admin_audit;

DELETE FROM sqlite_sequence WHERE name = 'admin_audit_next';
INSERT INTO sqlite_sequence (name, seq)
SELECT 'admin_audit_next', seq FROM sqlite_sequence WHERE name = 'admin_audit';

DROP TABLE admin_audit;
ALTER TABLE admin_audit_next RENAME TO admin_audit;

-- Finds the entry that a refused attempt is added to.
CREATE INDEX admin_audit_action_time ON admin_audit (action, created_at);

CREATE TRIGGER admin_audit_aggregate_rejected BEFORE INSERT ON admin_audit
WHEN NEW.outcome = 'rejected' AND EXISTS (
    SELECT 1 FROM admin_audit
    WHERE action = NEW.action AND outcome = 'rejected' AND actor = NEW.actor
      AND actor_id IS NEW.actor_id AND created_at / 60 = NEW.created_at / 60
)
BEGIN
    UPDATE admin_audit
    SET details = json_set(
        coalesce(details, '{}'), '$.count', coalesce(json_extract(details, '$.count'), 1) + 1
    )
    WHERE id = (
        SELECT max(id) FROM admin_audit
        WHERE action = NEW.action AND outcome = 'rejected' AND actor = NEW.actor
          AND actor_id IS NEW.actor_id AND created_at / 60 = NEW.created_at / 60
    );
    SELECT RAISE(IGNORE);
END;

-- Keep the 1,000 newest entries that are not protected, and every protected entry: a successful
-- or failed security-relevant action younger than 90 days.
CREATE TRIGGER admin_audit_trim AFTER INSERT ON admin_audit
BEGIN
    DELETE FROM admin_audit
    WHERE id <= (
        SELECT id FROM admin_audit
        WHERE NOT (
            outcome <> 'rejected' AND created_at > unixepoch() - 7776000 AND action IN (
                'setup_token_issued', 'recovery_token_issued', 'account_setup',
                'account_recovery', 'password_change', 'key_create', 'key_rotate', 'key_revoke',
                'backup_download', 'restore_stage', 'restore_cancel', 'restore_apply',
                'destination_policy_update', 'operations_settings_update',
                'public_pages_update', 'public_pages_reset', 'public_pages_import',
                'domain_delete', 'link_history_purge'
            )
        )
        ORDER BY id DESC LIMIT 1 OFFSET 1000
    )
    AND NOT (
        outcome <> 'rejected' AND created_at > unixepoch() - 7776000 AND action IN (
            'setup_token_issued', 'recovery_token_issued', 'account_setup',
            'account_recovery', 'password_change', 'key_create', 'key_rotate', 'key_revoke',
            'backup_download', 'restore_stage', 'restore_cancel', 'restore_apply',
            'destination_policy_update', 'operations_settings_update',
            'public_pages_update', 'public_pages_reset', 'public_pages_import',
            'domain_delete', 'link_history_purge'
        )
    );
END;

ALTER TABLE notification_state ADD COLUMN security_events INTEGER NOT NULL DEFAULT 0
    CHECK (security_events IN (0, 1));

-- Successful security-relevant actions, and every refused or failed action except sign-in, which
-- the sign-in budget covers. Aggregated refused attempts queue one notification per entry.
CREATE TRIGGER admin_audit_security_notification AFTER INSERT ON admin_audit
WHEN (SELECT security_events FROM notification_state WHERE id = 1) = 1 AND (
    (NEW.outcome = 'success' AND NEW.action IN (
        'recovery_token_issued', 'account_recovery', 'password_change', 'key_create',
        'key_rotate', 'key_revoke', 'restore_stage', 'restore_cancel', 'restore_apply',
        'destination_policy_update', 'operations_settings_update', 'public_pages_update',
        'public_pages_reset', 'public_pages_import', 'link_history_purge'
    ))
    OR (NEW.outcome <> 'success' AND NEW.action <> 'login')
)
BEGIN
    INSERT OR IGNORE INTO notification_outbox (event_key, event, payload, occurred_at)
    VALUES (
        'security:' || NEW.id, 'security',
        json_object('audit_id', NEW.id, 'action', NEW.action, 'outcome', NEW.outcome),
        NEW.created_at
    );
END;
