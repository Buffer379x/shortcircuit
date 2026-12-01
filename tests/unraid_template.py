import json
import re
import shlex
import struct
import tomllib
import unittest
from pathlib import Path
from xml.etree import ElementTree

ROOT = Path(__file__).resolve().parents[1]
TEMPLATE = ROOT / "unraid" / "shortcircuit.xml"
BRANDING = ROOT / "assets" / "branding"


class UnraidTemplate(unittest.TestCase):
    def template(self):
        self.assertTrue(TEMPLATE.is_file(), "the Unraid XML template must be included")
        return ElementTree.parse(TEMPLATE).getroot()

    def test_published_image_and_loopback_listeners(self):
        template = self.template()
        self.assertEqual(template.tag, "Container")
        self.assertEqual(template.get("version"), "2")
        self.assertEqual(template.findtext("Network"), "bridge")
        self.assertEqual(template.findtext("Privileged"), "false")
        version = (ROOT / "Dockerfile").read_text().split('org.opencontainers.image.version="')[1].split('"')[0]
        self.assertRegex(version, r"^\d+\.\d+\.\d+(-(preview|rc)\.[1-9][0-9]*)?$")
        self.assertEqual(template.findtext("Repository"), f"ghcr.io/buffer379x/shortcircuit:{version}")
        self.assertEqual(tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"], version)
        self.assertEqual(json.loads((ROOT / "frontend" / "package.json").read_text())["version"], version)
        self.assertIn(f"image: shortcircuit:{version}\n", (ROOT / "compose.yaml").read_text())

        params = shlex.split(template.findtext("ExtraParams"))
        self.assertEqual(
            {arg for arg in params if arg.startswith("--publish=")},
            {"--publish=127.0.0.1:8080:8080/tcp", "--publish=127.0.0.1:8081:8081/tcp"},
        )
        self.assertFalse(template.findall("./Config[@Type='Port']"))
        self.assertIn("--read-only", params)
        self.assertIn("--cap-drop=ALL", params)
        self.assertIn("--security-opt=no-new-privileges=true", params)
        self.assertEqual(template.findtext("WebUI"), template.findtext("./Config[@Target='ADMIN_ORIGIN']"))
        self.assertIn("--volume=shortcircuit-data:/data", params)
        self.assertEqual(
            template.findtext("ReadMe"),
            f"https://raw.githubusercontent.com/Buffer379x/shortcircuit/v{version}/docs/UNRAID_INSTALLATION.md",
        )
        variables = {config.get("Target"): config.text or "" for config in template.findall("./Config[@Type='Variable']")}
        self.assertEqual(variables["TRUSTED_PROXIES"], "")
        # Optional and empty: the container's own networks are refused without it.
        self.assertEqual(variables["OUTBOUND_DENY_NETWORKS"], "")
        deny = template.find("./Config[@Target='OUTBOUND_DENY_NETWORKS']")
        self.assertEqual((deny.get("Required"), deny.get("Display")), ("false", "advanced"))
        # Operational settings are set in Settings > Operations, not in the template. The built-in
        # backup default matches what the template used to set: daily, keeping seven.
        for name in (
            "BACKUP_INTERVAL_HOURS", "BACKUP_KEEP", "MONITOR_ENABLED", "TITLE_LOOKUP_ENABLED", "PREVIEW_IMAGES_ENABLED",
            "NOTIFICATION_WEBHOOK_URL", "NOTIFICATION_WEBHOOK_URL_FILE", "NOTIFICATION_EVENTS",
        ):
            self.assertNotIn(name, variables)
        runtime = (ROOT / "src" / "runtime_settings.rs").read_text()
        self.assertIn("const DEFAULT_BACKUP_INTERVAL: u16 = 24;", runtime)
        self.assertIn("const DEFAULT_BACKUP_KEEP: u16 = 7;", runtime)
        self.assertIsNone(template.find("./Config[@Target='/data']"))

    def test_template_and_compose_set_resource_and_log_limits(self):
        template = self.template()
        params = shlex.split(template.findtext("ExtraParams"))
        self.assertIn("--pids-limit=256", params)
        self.assertIn("--ulimit=nofile=65536:65536", params)
        self.assertIn("--log-driver=json-file", params)
        self.assertIn("--log-opt=max-size=10m", params)
        self.assertIn("--log-opt=max-file=3", params)
        # A memory ceiling is a documented recommendation, not a default: it depends on the host.
        self.assertFalse([arg for arg in params if arg.startswith(("--memory", "-m"))])

        compose = (ROOT / "compose.yaml").read_text()
        for line in (
            "    pids_limit: 256\n",
            "      nofile:\n        soft: 65536\n        hard: 65536\n",
            "    logging:\n      driver: json-file\n",
            "        max-size: 10m\n",
            '        max-file: "3"\n',
        ):
            self.assertIn(line, compose)
        self.assertNotRegex(compose, r"(?m)^\s+(mem_limit|memswap_limit|memory):")

        # The server raises its soft limit to min(hard, 65536) and sizes both listener budgets
        # from it, so the hard limit must cover both budgets and the reserve.
        server = (ROOT / "src" / "server.rs").read_text()

        def constant(name):
            return int(re.search(rf"const {name}: usize = ([0-9_]+);", server).group(1).replace("_", ""))

        needed = constant("PUBLIC_MAX_CONNECTIONS") + constant("ADMIN_MAX_CONNECTIONS") + constant("RESERVED_DESCRIPTORS")
        self.assertIn("const MAX_OPEN_FILES: u64 = 65_536;", server)
        self.assertGreaterEqual(65536, needed)

    def test_trusted_proxy_guidance_names_an_exact_address(self):
        # Trusting a whole Docker network lets every container in it choose its client address.
        template = self.template()
        description = template.find("./Config[@Target='TRUSTED_PROXIES']").get("Description")
        self.assertNotRegex(description, r"\d+\.\d+\.\d+\.\d+/\d+")
        self.assertIn("Never enter a whole Docker network", description)
        for doc in ("UNRAID_INSTALLATION.md", "REVERSE_PROXY.md"):
            self.assertNotRegex((ROOT / "docs" / doc).read_text(), r"TRUSTED_PROXIES[^\n]*\d+\.\d+\.\d+\.\d+/\d+")

    def test_documentation_links_the_template_of_this_version(self):
        version = (ROOT / "Dockerfile").read_text().split('org.opencontainers.image.version="')[1].split('"')[0]
        for path in [ROOT / "README.md", *sorted((ROOT / "docs").glob("*.md"))]:
            for linked in re.findall(r"releases/download/v([^/]+)/my-shortcircuit\.xml", path.read_text()):
                self.assertEqual(linked, version, f"{path.name} links the template of v{linked}")

    def test_template_references_the_branding_image(self):
        template = self.template()
        self.assertEqual(
            template.findtext("Icon"),
            "https://raw.githubusercontent.com/Buffer379x/shortcircuit/main/assets/branding/unraid-docker.png",
        )
        icon = (BRANDING / "unraid-docker.png").read_bytes()
        self.assertEqual(icon[:16], b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR")
        self.assertEqual(struct.unpack(">II", icon[16:24]), (256, 256))

    def test_browser_has_local_svg_and_png_favicons(self):
        index = (ROOT / "frontend" / "index.html").read_text()
        self.assertIn('rel="icon" type="image/png" sizes="32x32" href="/favicon.png"', index)
        self.assertIn('rel="icon" type="image/svg+xml" href="/favicon.svg"', index)
        for name in ("favicon.png", "favicon.svg"):
            self.assertEqual(
                (BRANDING / name).read_bytes(),
                (ROOT / "frontend" / "public" / name).read_bytes(),
            )


if __name__ == "__main__":
    unittest.main()
