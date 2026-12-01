-- API key expiry notices, keys of removed hosts, and sign-in notifications.
--
-- * `admin_api_keys.expiry_notices` records which `key_expiring` notices were queued for a key:
--   1 after the notice 14 days before `expires_at`, 2 after the notice 1 day before. The
--   notification worker sets it in the transaction that queues the notice, so neither a restart
--   nor a trimmed outbox sends a notice twice. A rotated key is a new row and starts at 0.
--   Existing keys start at 0.
-- * `admin_api_keys.host_removed` marks a key whose domain an administrator deleted in the
--   app, in the transaction of the deletion. Such a key stays refused and cannot be rotated,
--   so configuring the host again later does not revive it. A host that is only missing from
--   the configuration is not marked. Existing keys start unmarked.
-- * `notification_outbox.event` also accepts `key_expiring` and `sign_in`. The table is rebuilt
--   with every row, its IDs, the ID sequence, its index, and its trim trigger unchanged.
--   `legacy_alter_table` keeps the references to the table in the `admin_audit` triggers while
--   the rebuilt table takes its name.
ALTER TABLE admin_api_keys ADD COLUMN expiry_notices INTEGER NOT NULL DEFAULT 0
    CHECK (expiry_notices BETWEEN 0 AND 2);
ALTER TABLE admin_api_keys ADD COLUMN host_removed INTEGER NOT NULL DEFAULT 0
    CHECK (host_removed IN (0, 1) AND (host_removed = 0 OR host IS NOT NULL));

PRAGMA legacy_alter_table = ON;

CREATE TABLE notification_outbox_next (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    -- A deterministic identity. Repeated detection of the same event is ignored.
    event_key TEXT NOT NULL UNIQUE CHECK (length(event_key) BETWEEN 1 AND 200),
    event TEXT NOT NULL CHECK (event IN (
        'test', 'link_health', 'link_expiring', 'link_expired', 'click_milestone',
        'backup_failed', 'job_failed', 'storage_low', 'security', 'key_expiring', 'sign_in'
    )),
    payload TEXT NOT NULL CHECK (
        length(payload) <= 2048 AND json_valid(payload) AND json_type(payload) = 'object'
    ),
    occurred_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    status TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'delivered', 'failed', 'discarded')),
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 100),
    next_attempt_at INTEGER NOT NULL DEFAULT (unixepoch()),
    last_error TEXT CHECK (last_error IS NULL OR last_error IN (
        'blocked', 'busy', 'dns', 'timeout', 'connection', 'protocol', 'restored', 'stale'
    )),
    delivered_at INTEGER,
    CHECK ((status = 'delivered') = (delivered_at IS NOT NULL))
) STRICT;

INSERT INTO notification_outbox_next (
    id, event_key, event, payload, occurred_at, created_at, status, attempts, next_attempt_at,
    last_error, delivered_at
)
SELECT id, event_key, event, payload, occurred_at, created_at, status, attempts, next_attempt_at,
    last_error, delivered_at
FROM notification_outbox;

DELETE FROM sqlite_sequence WHERE name = 'notification_outbox_next';
INSERT INTO sqlite_sequence (name, seq)
SELECT 'notification_outbox_next', seq FROM sqlite_sequence WHERE name = 'notification_outbox';

DROP TABLE notification_outbox;
ALTER TABLE notification_outbox_next RENAME TO notification_outbox;

PRAGMA legacy_alter_table = OFF;

CREATE INDEX notification_outbox_due ON notification_outbox (status, next_attempt_at, id);

-- Keep settled rows for at least eight days, longer than any detection window, so a trimmed
-- event key cannot be detected again. Pending rows are never trimmed.
CREATE TRIGGER notification_outbox_trim AFTER INSERT ON notification_outbox
BEGIN
    DELETE FROM notification_outbox
    WHERE status <> 'pending'
      AND created_at < unixepoch() - 8 * 86400
      AND id <= (SELECT id FROM notification_outbox ORDER BY id DESC LIMIT 1 OFFSET 1000);
END;
