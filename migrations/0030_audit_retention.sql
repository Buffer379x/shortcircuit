-- Keep security-relevant audit entries and their notifications independent of later activity.
--
-- * `admin_audit` accepts `link_target_change` and `link_history_purge`, and the `anonymous`
--   actor for refused sign-in, setup, and recovery attempts. Every earlier action stays accepted,
--   and existing entries keep their IDs, values, and details. The ID sequence carries forward.
-- * `protected` marks successful or failed security-relevant entries, including sign-ins and link
--   destination changes. The 1,000-row trim does not count or remove them while they are younger
--   than 90 days; older ones count toward the 1,000 rows again. At most the 10,000 newest
--   protected entries are kept. Both trims use the `(protected, id)` index.
-- * Refused entries, and successful protected entries, are aggregated: another such entry with the
--   same action, outcome, actor, and details within the same UTC minute increments `details.count`
--   of the first one and adds a new object ID to `details.objects` (up to 20 distinct IDs) instead
--   of adding a row. An entry without a count stands for one action.
-- * A security notification is queued in the same statement as its audit entry, while
--   `notification_state.security_events` is 1. The server sets that flag from the effective
--   settings at startup and whenever Settings > Operations changes them, so a later change of
--   the event selection cannot suppress the notification of an earlier entry. An aggregated
--   success queues its own notification; refused attempts queue one per aggregated entry, and
--   refused attempts by clients that are not signed in at most one per action and hour.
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
    protected INTEGER GENERATED ALWAYS AS (outcome <> 'rejected' AND action IN (
        'setup_token_issued', 'recovery_token_issued', 'account_setup', 'login',
        'account_recovery', 'password_change', 'key_create', 'key_rotate', 'key_revoke',
        'backup_download', 'restore_stage', 'restore_cancel', 'restore_apply',
        'destination_policy_update', 'operations_settings_update', 'public_pages_update',
        'public_pages_reset', 'public_pages_import', 'domain_delete', 'link_target_change',
        'link_history_purge'
    )) VIRTUAL,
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

-- Finds the entry that an aggregated entry is added to.
CREATE INDEX admin_audit_action_time ON admin_audit (action, created_at);
-- Lets both trims walk only the entries they count.
CREATE INDEX admin_audit_protected ON admin_audit (protected, id);
CREATE INDEX admin_audit_protected_time ON admin_audit (protected, created_at);

ALTER TABLE notification_state ADD COLUMN security_events INTEGER NOT NULL DEFAULT 0
    CHECK (security_events IN (0, 1));

CREATE TRIGGER admin_audit_aggregate BEFORE INSERT ON admin_audit
WHEN (NEW.outcome = 'rejected' OR (NEW.outcome = 'success' AND NEW.protected)) AND EXISTS (
    SELECT 1 FROM admin_audit
    WHERE action = NEW.action AND outcome = NEW.outcome AND actor = NEW.actor
          AND actor_id IS NEW.actor_id AND created_at / 60 = NEW.created_at / 60
          AND json_remove(coalesce(details, '{}'), '$.count', '$.objects')
              = json(coalesce(NEW.details, '{}'))
)
BEGIN
    UPDATE admin_audit
    SET details = json_set(
        coalesce(details, '{}'), '$.count', coalesce(json_extract(details, '$.count'), 1) + 1
    )
    WHERE id = (SELECT max(id) FROM admin_audit WHERE action = NEW.action AND outcome = NEW.outcome AND actor = NEW.actor
          AND actor_id IS NEW.actor_id AND created_at / 60 = NEW.created_at / 60
          AND json_remove(coalesce(details, '{}'), '$.count', '$.objects')
              = json(coalesce(NEW.details, '{}')));
    -- Keep up to 20 object IDs, within the 1,024-byte bound of the details.
    UPDATE admin_audit
    SET details = json_set(details, '$.objects', json_insert(
        coalesce(
            json_extract(details, '$.objects'),
            CASE WHEN object_id IS NULL THEN '[]' ELSE json_array(object_id) END
        ),
        '$[#]', NEW.object_id
    ))
    WHERE NEW.object_id IS NOT NULL AND length(details) < 900
      AND coalesce(json_array_length(details, '$.objects'), 1) < 20
      AND NOT EXISTS (
          SELECT 1 FROM json_each(coalesce(json_extract(details, '$.objects'), json_array(object_id)))
          WHERE value = NEW.object_id
      )
      AND id = (SELECT max(id) FROM admin_audit WHERE action = NEW.action AND outcome = NEW.outcome AND actor = NEW.actor
          AND actor_id IS NEW.actor_id AND created_at / 60 = NEW.created_at / 60
          AND json_remove(coalesce(details, '{}'), '$.count', '$.objects')
              = json(coalesce(NEW.details, '{}')));
    -- A successful action keeps its own notification although it shares the entry.
    INSERT OR IGNORE INTO notification_outbox (event_key, event, payload, occurred_at)
    SELECT 'security:' || id || ':' || json_extract(details, '$.count'), 'security',
        json_object('audit_id', id, 'action', action, 'outcome', outcome), NEW.created_at
    FROM admin_audit
    WHERE NEW.outcome = 'success' AND NEW.action IN (
        'recovery_token_issued', 'account_recovery', 'password_change', 'key_create',
        'key_rotate', 'key_revoke', 'restore_stage', 'restore_cancel', 'restore_apply',
        'destination_policy_update', 'operations_settings_update', 'public_pages_update',
        'public_pages_reset', 'public_pages_import', 'link_history_purge'
    ) AND (SELECT security_events FROM notification_state WHERE id = 1) = 1
      AND id = (SELECT max(id) FROM admin_audit WHERE action = NEW.action AND outcome = NEW.outcome AND actor = NEW.actor
          AND actor_id IS NEW.actor_id AND created_at / 60 = NEW.created_at / 60
          AND json_remove(coalesce(details, '{}'), '$.count', '$.objects')
              = json(coalesce(NEW.details, '{}')));
    SELECT RAISE(IGNORE);
END;

-- Keep the 1,000 newest entries that are not protected, and protected entries for 90 days.
-- An expired protected entry goes once 1,000 newer unprotected entries exist.
CREATE TRIGGER admin_audit_trim AFTER INSERT ON admin_audit
WHEN NOT NEW.protected
BEGIN
    DELETE FROM admin_audit
    WHERE protected = 0 AND id <= (
        SELECT id FROM admin_audit WHERE protected = 0 ORDER BY id DESC LIMIT 1 OFFSET 1000
    );
    DELETE FROM admin_audit
    WHERE protected = 1 AND created_at <= unixepoch() - 7776000 AND id < (
        SELECT id FROM admin_audit WHERE protected = 0 ORDER BY id LIMIT 1
    ) AND EXISTS (
        SELECT 1 FROM admin_audit WHERE protected = 0 ORDER BY id DESC LIMIT 1 OFFSET 999
    );
END;

-- Keep at most the 10,000 newest protected entries.
CREATE TRIGGER admin_audit_trim_protected AFTER INSERT ON admin_audit
WHEN NEW.protected
BEGIN
    DELETE FROM admin_audit
    WHERE protected = 1 AND id <= (
        SELECT id FROM admin_audit WHERE protected = 1 ORDER BY id DESC LIMIT 1 OFFSET 10000
    );
END;

-- Successful security-relevant actions, and every refused or failed action except sign-in, which
-- the sign-in budget covers. Refused attempts by clients that are not signed in share one
-- notification per action and hour.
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
        CASE WHEN NEW.actor = 'anonymous'
            THEN 'security:anonymous:' || NEW.action || ':' || (NEW.created_at / 3600)
            ELSE 'security:' || NEW.id END,
        'security',
        json_object('audit_id', NEW.id, 'action', NEW.action, 'outcome', NEW.outcome),
        NEW.created_at
    );
END;
