import pathlib
import sqlite3
import tempfile
import unittest

MIGRATION = pathlib.Path(__file__).resolve().parents[1] / "migrations" / "0001_links.sql"
PROTECTION = MIGRATION.with_name("0007_link_protection.sql")
HISTORY = MIGRATION.with_name("0008_link_history.sql")
QR_TEMPLATES = MIGRATION.with_name("0009_qr_templates.sql")
QR_FRAMES = MIGRATION.with_name("0010_qr_frames.sql")
LINK_SELECTION = MIGRATION.with_name("0011_link_selection.sql")
LINK_ORGANIZATION = MIGRATION.with_name("0012_link_organization.sql")
LINK_DESCRIPTION = MIGRATION.with_name("0013_link_description.sql")
TAG_DETAILS = MIGRATION.with_name("0014_tag_details.sql")
CRAWLER_CONTROLS = MIGRATION.with_name("0015_crawler_controls.sql")


class LinkSchemaTests(unittest.TestCase):
    def test_first_migration(self):
        self.assertTrue(MIGRATION.is_file(), "expected a versioned link migration")

    def database(self):
        if not MIGRATION.is_file():
            self.skipTest("first migration not yet present")
        connection = sqlite3.connect(":memory:")
        self.addCleanup(connection.close)
        connection.executescript(MIGRATION.read_text())
        return connection

    @staticmethod
    def insert(connection, host, slug, target="https://example.test/path"):
        connection.execute(
            "INSERT INTO links (host, slug, target) VALUES (?, ?, ?)",
            (host, slug, target),
        )

    def test_slug_is_case_sensitive_and_unique_per_host(self):
        db = self.database()
        self.insert(db, "go.example", "Team/Docs")
        self.insert(db, "go.example", "team/docs")
        self.insert(db, "s.example", "Team/Docs")
        with self.assertRaises(sqlite3.IntegrityError):
            self.insert(db, "go.example", "Team/Docs")

    def test_read_queries_use_the_host_slug_index(self):
        db = self.database()
        result = db.execute(
            "EXPLAIN QUERY PLAN SELECT target FROM links WHERE host = ? AND slug = ?",
            ("go.example", "Team/Docs"),
        ).fetchone()
        self.assertIn("USING INDEX", result[3])
        self.assertIn("host=? AND slug=?", result[3])

    def test_constraints_and_utc_defaults(self):
        db = self.database()
        self.insert(db, "go.example", "docs")
        created_at = db.execute("SELECT created_at FROM links").fetchone()[0]
        self.assertRegex(created_at, r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T.+Z$")
        for host, slug, target in [
            ("", "docs", "https://example.test"),
            ("go.example", "", "https://example.test"),
            ("go.example", "other", ""),
        ]:
            with self.subTest(host=host, slug=slug, target=target):
                with self.assertRaises(sqlite3.IntegrityError):
                    self.insert(db, host, slug, target)

    def test_disk_database_preserves_exact_location_across_reopen(self):
        if not MIGRATION.is_file():
            self.skipTest("first migration not yet present")
        with tempfile.TemporaryDirectory() as temp:
            path = pathlib.Path(temp) / "links.sqlite"
            db = sqlite3.connect(path)
            self.assertEqual(db.execute("PRAGMA journal_mode = WAL").fetchone(), ("wal",))
            db.executescript(MIGRATION.read_text())
            target = "https://example.test/file?Signature=XL%2f&key=A+B&key=C#original"
            self.insert(db, "go.example", "download", target)
            db.commit()
            db.close()
            db = sqlite3.connect(path)
            self.assertEqual(db.execute("SELECT target FROM links").fetchone(), (target,))
            db.close()

    def test_link_protection_schema_preserves_old_links_and_cascades_on_delete(self):
        self.assertTrue(PROTECTION.is_file(), "expected a versioned link protection migration")
        db = self.database()
        db.execute("PRAGMA foreign_keys = ON")
        self.insert(db, "go.example", "existing")
        db.executescript(PROTECTION.read_text())
        link_id = db.execute("SELECT id FROM links WHERE slug = 'existing'").fetchone()[0]
        self.assertIsNone(db.execute("SELECT link_id FROM link_protection").fetchone())
        db.execute("INSERT INTO link_protection (link_id, one_time) VALUES (?, 1)", (link_id,))
        self.assertEqual(
            db.execute("SELECT password_hash, consumed, revision FROM link_protection").fetchone(),
            (None, 0, 1),
        )
        with self.assertRaises(sqlite3.IntegrityError):
            db.execute("UPDATE link_protection SET consumed = 1, one_time = 0")
        with self.assertRaises(sqlite3.IntegrityError):
            db.execute("UPDATE link_protection SET revision = 0")
        db.execute("UPDATE link_protection SET consumed = 1")
        db.execute("DELETE FROM links WHERE id = ?", (link_id,))
        self.assertIsNone(db.execute("SELECT link_id FROM link_protection").fetchone())

    def test_link_history_schema_preserves_identity_and_checks_snapshot_kind(self):
        db = self.database()
        db.execute("PRAGMA foreign_keys = ON")
        self.insert(db, "go.example", "existing")
        db.executescript(HISTORY.read_text())
        link_id = db.execute("SELECT id FROM links").fetchone()[0]
        sql = """INSERT INTO link_history (link_id, actor_kind, actor_label, action, previous)
                 VALUES (?, 'admin', 'owner', ?, ?) RETURNING id"""
        first = db.execute(sql, (link_id, "protection", None)).fetchone()[0]
        with self.assertRaises(sqlite3.IntegrityError):
            db.execute(sql, (link_id, "metadata", None))
        with self.assertRaises(sqlite3.IntegrityError):
            db.execute(sql, (link_id, "protection", '{"kind":"metadata","value":{}}'))
        db.execute("DELETE FROM link_history")
        next_id = db.execute(sql, (link_id, "protection", None)).fetchone()[0]
        self.assertGreater(next_id, first)
        db.execute("DELETE FROM links WHERE id = ?", (link_id,))
        self.assertIsNone(db.execute("SELECT id FROM link_history").fetchone())

    def test_qr_template_upgrade_preserves_existing_links_and_checks_styles(self):
        self.assertTrue(QR_TEMPLATES.is_file(), "expected a versioned QR template migration")
        db = self.database()
        for migration in sorted(MIGRATION.parent.glob("*.sql")):
            if MIGRATION < migration < QR_TEMPLATES:
                db.executescript(migration.read_text())
        self.insert(db, "go.example", "before-upgrade")
        db.executescript(QR_TEMPLATES.read_text())
        self.assertEqual(db.execute("SELECT slug FROM links").fetchone(), ("before-upgrade",))
        insert = """INSERT INTO qr_templates
                    (name, size, foreground, background, transparent, correction, quiet_zone)
                    VALUES (?, 512, ?, 'fff4e0', 1, 'H', 8)"""
        db.execute(insert, ("Print", "002040"))
        for name, color in [("Print", "002040"), ("", "002040"), ("Invalid", "00000g")]:
            with self.subTest(name=name, color=color), self.assertRaises(sqlite3.IntegrityError):
                db.execute(insert, (name, color))
        db.execute("DELETE FROM links")
        self.assertEqual(db.execute("SELECT name FROM qr_templates").fetchone(), ("Print",))

    def test_qr_frame_upgrade_preserves_existing_templates(self):
        self.assertTrue(QR_FRAMES.is_file(), "expected a versioned QR frame migration")
        db = self.database()
        db.executescript(QR_TEMPLATES.read_text())
        db.execute("""INSERT INTO qr_templates
                      (name, size, foreground, background, transparent, correction, quiet_zone)
                      VALUES ('Print', 512, '002040', 'fff4e0', 1, 'H', 8)""")
        db.executescript(QR_FRAMES.read_text())
        self.assertEqual(db.execute("SELECT name, size, frame FROM qr_templates").fetchone(), ("Print", 512, "none"))
        with self.assertRaises(sqlite3.IntegrityError):
            db.execute("UPDATE qr_templates SET frame = 'custom'")
        db.execute("UPDATE qr_templates SET frame = 'outline'")
        self.assertEqual(db.execute("SELECT frame FROM qr_templates").fetchone(), ("outline",))

    def test_link_selection_key_changes_when_a_row_id_is_reused(self):
        db = self.database()
        self.insert(db, "go.example", "saved")
        db.executescript(LINK_SELECTION.read_text())
        link_id, key = db.execute("SELECT id, selection_key FROM links").fetchone()
        self.assertRegex(key, r"^[0-9a-f]{32}$")
        db.execute("DELETE FROM links")
        self.insert(db, "go.example", "saved")
        recreated_id, recreated_key = db.execute("SELECT id, selection_key FROM links").fetchone()
        self.assertEqual(recreated_id, link_id)
        self.assertRegex(recreated_key, r"^[0-9a-f]{32}$")
        self.assertNotEqual(recreated_key, key)

    def test_organization_upgrade_preserves_published_links(self):
        db = self.database()
        for migration in sorted(MIGRATION.parent.glob("*.sql")):
            if MIGRATION < migration < LINK_ORGANIZATION:
                db.executescript(migration.read_text())
        target = "https://example.test/file?Signature=A%2f#original"
        self.insert(db, "go.example", "Team/Docs", target)
        original_key = db.execute("SELECT selection_key FROM links").fetchone()[0]
        self.assertTrue(LINK_ORGANIZATION.is_file(), "expected a versioned organization migration")
        db.executescript(LINK_ORGANIZATION.read_text())
        self.assertEqual(db.execute("SELECT favorite, archived FROM links").fetchone(), (0, 0))
        db.execute("UPDATE links SET favorite = 1, archived = 1")
        self.assertEqual(
            db.execute("SELECT slug, target, enabled, selection_key FROM links").fetchone(),
            ("Team/Docs", target, 1, original_key),
        )
        for field in ("favorite", "archived"):
            with self.subTest(field=field), self.assertRaises(sqlite3.IntegrityError):
                db.execute(f"UPDATE links SET {field} = 2")


    def test_description_upgrade_preserves_target_and_defaults_to_empty(self):
        db = self.database()
        for migration in sorted(MIGRATION.parent.glob("*.sql")):
            if MIGRATION < migration < LINK_DESCRIPTION:
                db.executescript(migration.read_text())
        target = "https://example.test/file?Signature=A%2f#original"
        self.insert(db, "go.example", "Team/Docs", target)
        self.assertTrue(LINK_DESCRIPTION.is_file(), "expected a versioned description migration")
        db.executescript(LINK_DESCRIPTION.read_text())
        self.assertEqual(db.execute("SELECT target, description FROM links").fetchone(), (target, ""))
        db.execute("UPDATE links SET description = ?", ("ü" * 500,))
        with self.assertRaises(sqlite3.IntegrityError):
            db.execute("UPDATE links SET description = ?", ("ü" * 501,))
        with self.assertRaises(sqlite3.IntegrityError):
            db.execute("UPDATE links SET description = ?", ("with\x00NUL",))


    def test_tag_details_upgrade_preserves_assignments_and_rejects_malformed_styles(self):
        db = self.database()
        for migration in sorted(MIGRATION.parent.glob("*.sql")):
            if MIGRATION < migration < TAG_DETAILS:
                db.executescript(migration.read_text())
        self.insert(db, "go.example", "existing")
        db.execute("INSERT INTO link_tags(link_id, tag) VALUES (1, 'work')")
        self.assertTrue(TAG_DETAILS.is_file(), "expected a versioned tag details migration")
        db.executescript(TAG_DETAILS.read_text())
        self.assertEqual(db.execute("SELECT link_id, tag FROM link_tags").fetchall(), [(1, "work")])
        db.execute("INSERT INTO tag_details(name, color, description) VALUES ('work', '#4f9cec', '')")
        for row in [
            ("script", "var(--ink)", "Invalid color"),
            ("nullcolor", "#112233\x00trail", "Invalid color"),
            ("empty", None, ""),
            ("\x00tag", None, "NUL"),
            ("overlong", None, "ü" * 501),
        ]:
            with self.subTest(name=row[0]), self.assertRaises(sqlite3.IntegrityError):
                db.execute("INSERT INTO tag_details(name, color, description) VALUES (?, ?, ?)", row)


    def test_crawler_controls_leave_existing_domains_and_links_permissive(self):
        db = self.database()
        for migration in sorted(MIGRATION.parent.glob("*.sql")):
            if MIGRATION < migration < CRAWLER_CONTROLS:
                db.executescript(migration.read_text())
        self.insert(db, "go.example", "notes")
        db.execute("INSERT INTO domains (host, origin) VALUES ('go.example', 'https://go.example')")
        db.execute("""INSERT INTO link_redirect_policies
                      (link_id, status, forward_query, forward_path, rules)
                      VALUES (1, 302, 0, 0, '[]')""")
        self.assertTrue(CRAWLER_CONTROLS.is_file(), "expected a versioned crawler controls migration")
        db.executescript(CRAWLER_CONTROLS.read_text())
        self.assertEqual(db.execute("SELECT block_crawlers FROM domains").fetchone(), (0,))
        self.assertEqual(db.execute("SELECT noindex FROM link_redirect_policies").fetchone(), (0,))
        for table, field in [("domains", "block_crawlers"), ("link_redirect_policies", "noindex")]:
            with self.subTest(field=field), self.assertRaises(sqlite3.IntegrityError):
                db.execute(f"UPDATE {table} SET {field} = 2")


    def test_monitor_enrollment_is_removed_when_a_destination_changes(self):
        db = self.database()
        db.execute("PRAGMA foreign_keys = ON")
        for migration in sorted(MIGRATION.parent.glob("*.sql")):
            if migration > MIGRATION:
                db.executescript(migration.read_text())
        self.insert(db, "go.example", "enrollment", "https://example.test/saved")
        self.assertEqual(db.execute("SELECT count(*) FROM link_monitor").fetchone(), (0,))
        first = db.execute(
            "INSERT INTO link_monitor (link_id, priority) VALUES (1, 1) RETURNING revision"
        ).fetchone()
        db.execute("UPDATE links SET target = target, title = 'Updated'")
        self.assertEqual(db.execute("SELECT revision FROM link_monitor").fetchone(), first)
        db.execute("UPDATE links SET target = 'https://example.test/changed'")
        self.assertEqual(db.execute("SELECT count(*) FROM link_monitor").fetchone(), (0,))
        second = db.execute(
            "INSERT INTO link_monitor (link_id, priority) VALUES (1, 0) RETURNING revision"
        ).fetchone()
        self.assertNotEqual(first, second)
        db.execute("DELETE FROM links")
        self.assertEqual(db.execute("SELECT count(*) FROM link_monitor").fetchone(), (0,))

    def test_domain_deletion_audit_keeps_entries_and_bounds_details(self):
        domain_audit = MIGRATION.with_name("0028_domain_deletion_audit.sql")
        self.assertTrue(domain_audit.is_file(), "expected a versioned domain deletion audit migration")
        db = self.database()
        db.execute("PRAGMA foreign_keys = ON")
        for migration in sorted(MIGRATION.parent.glob("*.sql")):
            if MIGRATION < migration < domain_audit:
                db.executescript(migration.read_text())
        # Every action that the previous schema accepts must stay accepted.
        previous = db.execute(
            "SELECT sql FROM sqlite_schema WHERE name = 'admin_audit'"
        ).fetchone()[0]
        actions = previous.split("action IN (", 1)[1].split(")", 1)[0]
        accepted = [item.strip().strip("'") for item in actions.split(",")]
        for action in accepted:
            db.execute(
                "INSERT INTO admin_audit (action, actor, actor_id, outcome) VALUES (?, 'admin', 1, 'success')",
                (action,),
            )
        db.execute("DELETE FROM admin_audit WHERE id > 2")
        before = db.execute("SELECT * FROM admin_audit ORDER BY id").fetchall()
        db.executescript(domain_audit.read_text())
        self.assertEqual(
            db.execute(
                "SELECT id, created_at, action, actor, actor_id, object_id, outcome FROM admin_audit ORDER BY id"
            ).fetchall(),
            before,
        )
        self.assertEqual(db.execute("SELECT count(*) FROM admin_audit WHERE details IS NOT NULL").fetchone(), (0,))
        for action in accepted + ["domain_delete"]:
            with self.subTest(action=action):
                db.execute(
                    "INSERT INTO admin_audit (action, actor, actor_id, outcome) VALUES (?, 'admin', 1, 'success')",
                    (action,),
                )
        # The ID sequence carries forward, so a trimmed ID is never issued again.
        self.assertGreater(db.execute("SELECT min(id) FROM admin_audit WHERE id > 2").fetchone()[0], len(accepted))
        db.execute(
            "INSERT INTO admin_audit (action, actor, actor_id, outcome, details) "
            "VALUES ('domain_delete', 'admin', 1, 'success', ?)",
            ('{"host":"old.example","links":"move","target":"new.example","count":2}',),
        )
        for details in ["[]", "1", "{", "{\"x\":\"" + "a" * 1024 + "\"}"]:
            with self.subTest(details=details[:12]), self.assertRaises(sqlite3.IntegrityError):
                db.execute(
                    "INSERT INTO admin_audit (action, actor, actor_id, outcome, details) "
                    "VALUES ('domain_delete', 'admin', 1, 'success', ?)",
                    (details,),
                )
        with self.assertRaises(sqlite3.IntegrityError):
            db.execute("INSERT INTO admin_audit (action, actor, actor_id, outcome) VALUES ('domain_purge', 'admin', 1, 'success')")
        self.assertEqual(
            db.execute("SELECT count(*) FROM sqlite_schema WHERE type = 'trigger' AND name = 'admin_audit_trim'").fetchone(),
            (1,),
        )


    def test_public_pages_are_constrained_and_audit_actions_carry_forward(self):
        pages = MIGRATION.with_name("0027_public_pages.sql")
        self.assertTrue(pages.is_file(), "expected a versioned public pages migration")
        db = self.database()
        for migration in sorted(MIGRATION.parent.glob("*.sql")):
            if MIGRATION < migration < pages:
                db.executescript(migration.read_text())
        previous = db.execute("SELECT sql FROM sqlite_schema WHERE name = 'admin_audit'").fetchone()[0]
        accepted = [item.strip().strip("'") for item in previous.split("action IN (", 1)[1].split(")", 1)[0].split(",")]
        for action in accepted:
            db.execute("INSERT INTO admin_audit (action, actor, actor_id, outcome) VALUES (?, 'admin', 1, 'success')", (action,))
        before = db.execute("SELECT * FROM admin_audit ORDER BY id").fetchall()
        db.executescript(pages.read_text())
        self.assertEqual(db.execute("SELECT * FROM admin_audit ORDER BY id").fetchall(), before)
        for action in ["public_pages_update", "public_pages_reset", "public_pages_import"]:
            db.execute("INSERT INTO admin_audit (action, actor, actor_id, outcome) VALUES (?, 'admin', 1, 'success')", (action,))
        png = b"\x89PNG\r\n\x1a\n"
        db.execute("INSERT INTO public_pages (page, lang, mode, title, accent, logo_type, logo) "
                   "VALUES ('missing', 'en', 'structured', 'Gone', '#ff79c6', 'image/png', ?)", (png,))
        db.execute("INSERT INTO public_pages (page, lang, mode, html) VALUES ('password', 'de', 'custom', '{{form}}')")
        with self.assertRaises(sqlite3.IntegrityError):
            db.execute("INSERT INTO public_pages (page, lang, mode) VALUES ('missing', 'en', 'structured')")
        for columns, values in [
            ("page, lang, mode", ("admin", "en", "structured")),
            ("page, lang, mode", ("missing", "fr", "structured")),
            ("page, lang, mode", ("missing", "de", "builtin")),
            ("page, lang, mode, accent", ("missing", "de", "structured", "#FF79C6")),
            ("page, lang, mode, accent", ("missing", "de", "structured", "red")),
            ("page, lang, mode, logo_type, logo", ("missing", "de", "structured", "image/svg+xml", png)),
            ("page, lang, mode, logo", ("missing", "de", "structured", png)),
            ("page, lang, mode, logo_type, logo", ("missing", "de", "structured", "image/png", b"x" * 65537)),
            ("page, lang, mode", ("missing", "de", "custom")),
            ("page, lang, mode, html, title", ("missing", "de", "custom", "<p>x</p>", "t")),
            ("page, lang, mode, html", ("missing", "de", "structured", "<p>x</p>")),
            ("page, lang, mode, html", ("missing", "de", "custom", "x" * 131073)),
            ("page, lang, mode, button", ("unknown_host", "de", "structured", "Go")),
            ("page, lang, mode, title", ("missing", "de", "structured", "")),
        ]:
            marks = ", ".join("?" for _ in values)
            with self.subTest(values=str(values)[:60]), self.assertRaises(sqlite3.IntegrityError):
                db.execute(f"INSERT INTO public_pages ({columns}) VALUES ({marks})", values)


    def test_runtime_settings_start_unsaved_and_are_range_checked(self):
        # Schema 26: one row whose NULL columns mean "not saved here", so an upgrade changes nothing.
        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        for migration in sorted(MIGRATION.parent.glob("*.sql")):
            if int(migration.name[:4]) <= 26:
                db.executescript(migration.read_text())
        row = db.execute("SELECT * FROM runtime_settings").fetchall()
        self.assertEqual(len(row), 1)
        self.assertEqual(set(row[0][1:]), {None})
        db.execute(
            "UPDATE runtime_settings SET monitor_enabled = 1, monitor_interval_hours = 12, "
            "monitor_priority_hours = 12, backup_interval_hours = 0, backup_keep = 365, "
            "notification_webhook_url = '', notification_authorization = '', "
            "notification_events = 'security,link_health', notification_click_milestones = '', "
            "notification_expiry_notice_hours = 720"
        )
        db.execute("UPDATE runtime_settings SET notification_webhook_url = 'https://hooks.example/x'")
        for column, value in [
            ("monitor_enabled", 2),
            ("monitor_interval_hours", 0),
            ("monitor_interval_hours", 721),
            ("monitor_priority_hours", 13),
            ("backup_interval_hours", -1),
            ("backup_keep", 0),
            ("notification_webhook_url", "http://hooks.example/"),
            ("notification_events", "Security"),
            ("notification_events", ""),
            ("notification_click_milestones", "10;20"),
            ("notification_expiry_notice_hours", 0),
            ("monitor_enabled", "yes"),
        ]:
            with self.subTest(column=column, value=value), self.assertRaises(sqlite3.IntegrityError):
                db.execute(f"UPDATE runtime_settings SET {column} = ?", (value,))
        with self.assertRaises(sqlite3.IntegrityError):
            db.execute("INSERT INTO runtime_settings (id) VALUES (2)")
        for action in ("operations_settings_authorize", "operations_settings_update"):
            db.execute("INSERT INTO admin_audit (action, actor, actor_id, outcome) VALUES (?, 'admin', 1, 'success')", (action,))

    def test_link_previews_keep_only_bounded_thumbnails_and_follow_the_link(self):
        # Schema 29: one row per link; bytes and metadata only while ready; origin without a path.
        previews = MIGRATION.with_name("0029_link_previews.sql")
        self.assertTrue(previews.is_file(), "expected a versioned link preview migration")
        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        db.execute("PRAGMA foreign_keys = ON")
        for migration in sorted(MIGRATION.parent.glob("*.sql")):
            if migration < previews:
                db.executescript(migration.read_text())
        self.insert(db, "go.example", "one")
        self.insert(db, "go.example", "two")
        db.executescript(previews.read_text())
        self.assertEqual(db.execute("SELECT preview_images_enabled FROM runtime_settings").fetchone(), (None,))
        for value in (2, "yes"):
            with self.subTest(value=value), self.assertRaises(sqlite3.IntegrityError):
                db.execute("UPDATE runtime_settings SET preview_images_enabled = ?", (value,))
        ready = ("INSERT INTO link_previews (link_id, status, kind, mime, bytes, width, height, "
                 "source_origin, fetched_at) VALUES (?, 'ready', ?, 'image/jpeg', ?, ?, ?, ?, 1)")
        db.execute(ready, (1, "image", b"\xff\xd8", 480, 270, "https://cdn.example"))
        for values in [
            (2, "image", b"x" * 49153, 480, 270, "https://cdn.example"),
            (2, "image", b"x", 481, 270, "https://cdn.example"),
            (2, "icon", b"x", 65, 64, "https://cdn.example"),
            (2, "image", b"x", 10, 10, "https://cdn.example/path?token=a"),
            (2, "image", b"x", 10, 10, "https://user@cdn.example"),
            (2, "image", b"x", 10, 10, "ftp://cdn.example"),
            (2, "image", "text", 10, 10, "https://cdn.example"),
            (2, "svg", b"x", 10, 10, "https://cdn.example"),
            (9, "image", b"x", 10, 10, "https://cdn.example"),
        ]:
            with self.subTest(values=values[1:4]), self.assertRaises(sqlite3.IntegrityError):
                db.execute(ready, values)
        for statement in [
            "INSERT INTO link_previews (link_id, bytes) VALUES (2, X'FF')",
            "INSERT INTO link_previews (link_id, status, fetched_at) VALUES (2, 'failed', 1)",
            "INSERT INTO link_previews (link_id, status, failure, fetched_at) VALUES (2, 'failed', 'other', 1)",
            "INSERT INTO link_previews (link_id, mime) VALUES (2, 'image/svg+xml')",
        ]:
            with self.subTest(statement=statement), self.assertRaises(sqlite3.IntegrityError):
                db.execute(statement)
        # A changed destination clears the thumbnail and queues a new fetch.
        revision = db.execute("SELECT revision FROM link_previews").fetchone()
        db.execute("UPDATE links SET title = 'Same target' WHERE id = 1")
        self.assertEqual(db.execute("SELECT status FROM link_previews").fetchone(), ("ready",))
        db.execute("UPDATE links SET target = 'https://example.test/moved' WHERE id = 1")
        self.assertEqual(
            db.execute("SELECT status, bytes, kind, source_origin, fetched_at FROM link_previews").fetchone(),
            ("pending", None, None, None, None),
        )
        self.assertNotEqual(db.execute("SELECT revision FROM link_previews").fetchone(), revision)
        # Protection removes it, and deleting the link cascades.
        db.execute("INSERT INTO link_previews (link_id) VALUES (2)")
        db.execute("INSERT INTO link_protection (link_id, one_time) VALUES (1, 1)")
        self.assertEqual(db.execute("SELECT link_id FROM link_previews").fetchall(), [(2,)])
        db.execute("DELETE FROM links WHERE id = 2")
        self.assertEqual(db.execute("SELECT count(*) FROM link_previews").fetchone(), (0,))

    def test_preview_holds_keep_existing_links_and_follow_the_link(self):
        # Schema 32: holds start empty, so existing links keep automatic previews; one row per link.
        holds = MIGRATION.with_name("0032_link_preview_holds.sql")
        self.assertTrue(holds.is_file(), "expected a versioned preview hold migration")
        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        db.execute("PRAGMA foreign_keys = ON")
        for migration in sorted(MIGRATION.parent.glob("*.sql")):
            if migration < holds:
                db.executescript(migration.read_text())
        self.insert(db, "go.example", "one")
        self.insert(db, "go.example", "two")
        db.executescript(holds.read_text())
        self.assertEqual(db.execute("SELECT count(*) FROM link_preview_holds").fetchone(), (0,))
        db.execute("INSERT INTO link_preview_holds (link_id) VALUES (1)")
        for statement in [
            "INSERT INTO link_preview_holds (link_id) VALUES (1)",
            "INSERT INTO link_preview_holds (link_id) VALUES (9)",
            "INSERT INTO link_preview_holds (link_id) VALUES ('one')",
        ]:
            with self.subTest(statement=statement), self.assertRaises(sqlite3.IntegrityError):
                db.execute(statement)
        db.execute("DELETE FROM links WHERE id = 1")
        self.assertEqual(db.execute("SELECT count(*) FROM link_preview_holds").fetchone(), (0,))


    def audit_retention_database(self):
        retention = MIGRATION.with_name("0030_audit_retention.sql")
        self.assertTrue(retention.is_file(), "expected a versioned audit retention migration")
        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        for migration in sorted(MIGRATION.parent.glob("*.sql")):
            if migration < retention:
                db.executescript(migration.read_text())
        return db, retention

    def test_audit_retention_keeps_entries_and_aggregates_refusals_and_bulk_changes(self):
        # Schema 30: earlier actions and details carry forward; refused entries and protected
        # successes are aggregated per action, outcome, actor, details, and minute.
        db, retention = self.audit_retention_database()
        columns = "id, created_at, action, actor, actor_id, object_id, outcome, details"
        previous = db.execute("SELECT sql FROM sqlite_schema WHERE name = 'admin_audit'").fetchone()[0]
        accepted = [item.strip().strip("'") for item in previous.split("action IN (", 1)[1].split(")", 1)[0].split(",")]
        for action in accepted:
            db.execute("INSERT INTO admin_audit (action, actor, actor_id, outcome) VALUES (?, 'admin', 1, 'success')", (action,))
        db.execute(
            "INSERT INTO admin_audit (action, actor, actor_id, outcome, details) "
            "VALUES ('domain_delete', 'admin', 1, 'success', '{\"host\":\"old.example\"}')"
        )
        before = db.execute(f"SELECT {columns} FROM admin_audit ORDER BY id").fetchall()
        db.executescript(retention.read_text())
        self.assertEqual(db.execute(f"SELECT {columns} FROM admin_audit ORDER BY id").fetchall(), before)
        for action in accepted + ["link_target_change", "link_history_purge"]:
            db.execute("INSERT INTO admin_audit (action, actor, actor_id, outcome) VALUES (?, 'admin', 1, 'failed')", (action,))
        self.assertGreater(db.execute("SELECT min(id) FROM admin_audit WHERE id > ?", (len(before),)).fetchone()[0], len(before))
        db.execute("INSERT INTO admin_audit (action, actor, outcome) VALUES ('login', 'anonymous', 'rejected')")
        for statement in [
            "INSERT INTO admin_audit (action, actor, actor_id, outcome) VALUES ('login', 'anonymous', 1, 'rejected')",
            "INSERT INTO admin_audit (action, actor, actor_id, outcome) VALUES ('link_purge', 'admin', 1, 'success')",
            "INSERT INTO admin_audit (action, actor, actor_id, outcome, protected) VALUES ('login', 'admin', 1, 'success', 0)",
        ]:
            with self.subTest(statement=statement), self.assertRaises(sqlite3.Error):
                db.execute(statement)
        db.execute("DELETE FROM admin_audit")
        insert = ("INSERT INTO admin_audit (created_at, action, actor, actor_id, object_id, outcome, details) "
                  "VALUES (?, ?, ?, ?, ?, ?, ?)")
        for _ in range(5):
            db.execute(insert, (6000, "key_rotate", "admin", 1, 4, "rejected", None))
        db.execute(insert, (6060, "key_rotate", "admin", 1, 4, "rejected", None))
        # A bulk destination change by one key: one entry per minute, with a count and the
        # first 20 link IDs.
        for link in range(1, 31):
            db.execute(insert, (6000, "link_target_change", "api_key", 9, link, "success", None))
        # Different details stay separate; unprotected successes are never aggregated.
        for key, reason in [(2, "password_change"), (3, "password_change"), (2, "password_change"), (4, "account_recovery")]:
            db.execute(insert, (6000, "key_revoke", "admin", 1, key, "success", f'{{"reason":"{reason}"}}'))
        for _ in range(2):
            db.execute(insert, (6000, "monitoring_update", "admin", 1, None, "success", None))
        rows = db.execute(
            "SELECT action, created_at, json_extract(details, '$.count'), json_array_length(details, '$.objects'), protected "
            "FROM admin_audit ORDER BY id"
        ).fetchall()
        self.assertEqual(rows, [
            ("key_rotate", 6000, 5, None, 0),
            ("key_rotate", 6060, None, None, 0),
            ("link_target_change", 6000, 30, 20, 1),
            ("key_revoke", 6000, 3, 2, 1),
            ("key_revoke", 6000, None, None, 1),
            ("monitoring_update", 6000, None, None, 0),
            ("monitoring_update", 6000, None, None, 0),
        ])
        self.assertEqual(
            db.execute("SELECT json_extract(details, '$.objects') FROM admin_audit WHERE action = 'link_target_change'").fetchone(),
            (str(list(range(1, 21))).replace(" ", ""),),
        )

    def test_audit_retention_protects_security_entries_within_bounds(self):
        db, retention = self.audit_retention_database()
        db.executescript(retention.read_text())
        insert = ("INSERT INTO admin_audit (created_at, action, actor, actor_id, object_id, outcome) "
                  "VALUES (coalesce(?, unixepoch()), ?, 'admin', 1, ?, ?)")
        # Recent sign-ins, destination changes, and key creations outlive the 1,000-row trim;
        # an expired one goes once 1,000 newer unprotected entries exist.
        db.execute(insert, (None, "key_create", 3, "success"))
        db.execute(insert, (None, "login", None, "success"))
        db.execute(insert, (None, "link_target_change", 7, "success"))
        db.execute(insert, (1, "key_create", 4, "success"))
        for _ in range(1100):
            db.execute(insert, (None, "monitoring_update", None, "success"))
        self.assertEqual(
            db.execute("SELECT action, object_id FROM admin_audit WHERE protected ORDER BY id").fetchall(),
            [("key_create", 3), ("login", None), ("link_target_change", 7)],
        )
        self.assertEqual(db.execute("SELECT count(*) FROM admin_audit WHERE NOT protected").fetchone(), (1000,))
        # In a quiet installation an expired protected entry stays.
        db.execute("DELETE FROM admin_audit")
        db.execute(insert, (1, "key_create", 4, "success"))
        db.execute(insert, (None, "monitoring_update", None, "success"))
        self.assertEqual(db.execute("SELECT count(*) FROM admin_audit").fetchone(), (2,))
        # At most 10,000 protected entries are kept, newest first.
        db.execute("DELETE FROM admin_audit")
        for minute in range(10005):
            db.execute(insert, (minute * 60 + 10**9, "link_target_change", minute + 1, "success"))
        self.assertEqual(
            db.execute("SELECT count(*), min(object_id) FROM admin_audit WHERE protected").fetchone(),
            (10000, 6),
        )
        # The trims walk the protected index instead of the table.
        for _, _, _, detail in db.execute(
            "EXPLAIN QUERY PLAN SELECT id FROM admin_audit WHERE protected = 1 ORDER BY id DESC LIMIT 1 OFFSET 10000"
        ).fetchall():
            self.assertIn("admin_audit_protected", detail)

    def test_audit_retention_queues_notifications_with_the_entry(self):
        db, retention = self.audit_retention_database()
        db.executescript(retention.read_text())
        insert = ("INSERT INTO admin_audit (created_at, action, actor, actor_id, outcome) "
                  "VALUES (coalesce(?, unixepoch()), ?, ?, ?, ?)")
        db.execute(insert, (None, "key_create", "admin", 1, "success"))
        self.assertEqual(db.execute("SELECT count(*) FROM notification_outbox").fetchone(), (0,))
        db.execute("UPDATE notification_state SET security_events = 1")
        db.execute(insert, (7200, "key_create", "admin", 1, "success"))
        db.execute(insert, (7200, "key_create", "admin", 1, "success"))
        db.execute(insert, (7200, "monitoring_update", "admin", 1, "success"))
        db.execute(insert, (7200, "login", "anonymous", None, "rejected"))
        # Refused anonymous attempts in different minutes of one hour share one notification.
        for minute in range(0, 3600, 60):
            db.execute(insert, (7200 + minute, "account_recovery", "anonymous", None, "rejected"))
        db.execute(insert, (10800, "account_recovery", "anonymous", None, "rejected"))
        self.assertEqual(db.execute("SELECT count(*) FROM admin_audit WHERE action = 'account_recovery'").fetchone(), (61,))
        self.assertEqual(
            db.execute("SELECT event_key, json_extract(payload, '$.action') FROM notification_outbox ORDER BY id").fetchall(),
            [
                ("security:2", "key_create"),
                ("security:2:2", "key_create"),
                ("security:anonymous:account_recovery:2", "account_recovery"),
                ("security:anonymous:account_recovery:3", "account_recovery"),
            ],
        )
        with self.assertRaises(sqlite3.IntegrityError):
            db.execute("UPDATE notification_state SET security_events = 2")

    def test_key_lifecycle_keeps_outbox_rows_and_audit_notifications(self):
        # Schema 31: key notice stages and removed-host marks start at 0; the outbox accepts the
        # new events and keeps its rows, IDs, sequence, index, and trim trigger.
        lifecycle = MIGRATION.with_name("0031_key_lifecycle.sql")
        self.assertTrue(lifecycle.is_file(), "expected a versioned key lifecycle migration")
        db = sqlite3.connect(":memory:")
        self.addCleanup(db.close)
        db.isolation_level = None
        for migration in sorted(MIGRATION.parent.glob("*.sql")):
            if migration < lifecycle:
                db.executescript(migration.read_text())
        db.execute("INSERT INTO admin_accounts (id, username, password_hash) VALUES (1, 'owner', '$argon2id$x')")
        db.execute(
            "INSERT INTO admin_api_keys (id, account_id, token_hash, name, scopes, host, expires_at, created_at) "
            "VALUES (4, 1, randomblob(32), 'bound', 1, 'go.example', 20, 10)"
        )
        for key in ("a", "b"):
            db.execute(
                "INSERT INTO notification_outbox (event_key, event, payload, occurred_at) VALUES (?, 'test', '{}', 1)",
                (key,),
            )
        db.execute("DELETE FROM notification_outbox WHERE event_key = 'b'")
        with self.assertRaises(sqlite3.IntegrityError):
            db.execute(
                "INSERT INTO notification_outbox (event_key, event, payload, occurred_at) VALUES ('k', 'key_expiring', '{}', 1)"
            )
        # Like sqlx, run the migration in one transaction.
        db.executescript("BEGIN;" + lifecycle.read_text() + "COMMIT;")
        self.assertEqual(db.execute("PRAGMA legacy_alter_table").fetchone(), (0,))
        self.assertEqual(db.execute("SELECT expiry_notices, host_removed FROM admin_api_keys").fetchone(), (0, 0))
        db.execute("UPDATE admin_api_keys SET expiry_notices = 2, host_removed = 1")
        for update in ("expiry_notices = 3", "host_removed = 2"):
            with self.assertRaises(sqlite3.IntegrityError):
                db.execute(f"UPDATE admin_api_keys SET {update}")
        db.execute(
            "INSERT INTO admin_api_keys (id, account_id, token_hash, name, scopes, created_at) "
            "VALUES (5, 1, randomblob(32), 'open', 1, 10)"
        )
        with self.assertRaises(sqlite3.IntegrityError):
            db.execute("UPDATE admin_api_keys SET host_removed = 1 WHERE id = 5")
        self.assertEqual(db.execute("SELECT id, event_key FROM notification_outbox").fetchall(), [(1, "a")])
        for event in ("key_expiring", "sign_in"):
            db.execute(
                "INSERT INTO notification_outbox (event_key, event, payload, occurred_at) VALUES (?, ?, '{}', 1)",
                (event, event),
            )
        self.assertEqual(
            db.execute("SELECT id, event FROM notification_outbox ORDER BY id").fetchall(),
            [(1, "test"), (3, "key_expiring"), (4, "sign_in")],
        )
        with self.assertRaises(sqlite3.IntegrityError):
            db.execute(
                "INSERT INTO notification_outbox (event_key, event, payload, occurred_at) VALUES ('x', 'other', '{}', 1)"
            )
        names = {row[0] for row in db.execute(
            "SELECT name FROM sqlite_master WHERE tbl_name = 'notification_outbox'"
        )}
        self.assertLessEqual({"notification_outbox_due", "notification_outbox_trim"}, names)
        # The audit triggers still queue security notifications into the rebuilt table.
        db.execute("UPDATE notification_state SET security_events = 1")
        db.execute("INSERT INTO admin_audit (action, actor, actor_id, outcome) VALUES ('key_create', 'admin', 1, 'success')")
        self.assertEqual(
            db.execute("SELECT count(*) FROM notification_outbox WHERE event = 'security'").fetchone(), (1,)
        )
        self.assertEqual(db.execute("PRAGMA integrity_check").fetchone(), ("ok",))


if __name__ == "__main__":
    unittest.main()
