"""Negative and positive fixtures for the release SDK and driver checks."""
import json
from pathlib import Path
import re
import runpy
import tempfile
import unittest


prepare = runpy.run_path("scripts/prepare-bus-sdk.py")["prepare"]
check_bus = runpy.run_path("scripts/check-bus.py")
validate_mount_point = check_bus["validate_mount_point"]
check_mounts = check_bus["check_mounts"]
check_runs = runpy.run_path("scripts/test-bus-drivers.py")["check_runs"]


class MountGate(unittest.TestCase):
    def test_knows_every_system_mount_kind(self):
        source = Path("../crates/hya-domain/src/domain/bus_mount.rs").read_text()
        kinds = re.findall(r'Self::\w+ => "(\w+)"', source.split("fn as_str")[1].split("fn parse")[0])
        self.assertIn("events", kinds)
        for kind in kinds:
            validate_mount_point("test", f"hya.{kind}/target")
        with self.assertRaises(ValueError):
            validate_mount_point("test", "hya.unknown/target")

    def test_validate_mount_point_matches_bus_mount_rules(self):
        for valid in [
            "hya.tool/read",
            "hya.hook/tool.execute.before",
            "hya.driver/hya.workspace.v1",
            "hya.tool/a:b",
            "loop.eval/verify",
            "acme/sub/op_1-2.3",
        ]:
            with self.subTest(valid=valid):
                validate_mount_point("test", valid)

        for invalid in [
            "",
            "a" * 257,
            "no-slash",
            "acme/../op",
            "acme//op",
            "acme/./op",
            "acme/.",
            "acme/..",
            "acme/a..b",
            "hya.tool/../read",
            "hya.tool/./read",
            "hya.tool/a..b",
            "hya.tool//read",
            "hya.tool/read/",
            "hya.tool/op name",
            "acme/op\n",
            "acme/op\t",
            "acme/op\x00",
            "hya/op",
            "host/op",
            "host.sys/op",
            "-bad/op",
            "acme/-bad",
            "acme/é",
        ]:
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                validate_mount_point("test", invalid)

    def test_explicit_api_mount_uses_identity_basename_not_namespace(self):
        bad_api = {
            "identity": {"id": "acme/foo"},
            "namespace": "bar",
            "runtime": {"capabilities": ["apis"]},
            "apis": [{"id": "status", "method": "GET", "scope": "global", "path": "/status"}],
            "mounts": {"exports": [{"point": "hya.api/bar", "topology": "exclusive", "mode": "scoped"}]},
        }
        with self.assertRaisesRegex(ValueError, "hya.api/foo"):
            check_mounts("acme/foo", bad_api, bad_api["runtime"])

        good_api = {
            **bad_api,
            "mounts": {"exports": [{"point": "hya.api/foo", "topology": "exclusive", "mode": "scoped"}]},
        }
        check_mounts("acme/foo", good_api, good_api["runtime"])

    def test_rejects_protected_tool_aliases_and_incomplete_explicit_mounts(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "tools").mkdir()
            (root / "tools/custom.json").write_text(json.dumps({
                "name": "custom",
                "description": "Custom tool",
                "aliases": [{"name": "read", "visibility": "hidden"}],
            }))
            bad_desc_alias = {
                "identity": {"id": "acme/bad-desc"},
                "resources": {"tools": [{"id": "custom", "path": "tools/custom.json"}]},
                "mounts": {"exports": [{"point": "hya.tool/custom", "topology": "exclusive", "mode": "scoped"}]},
            }
            with self.assertRaisesRegex(ValueError, "protected tool `read`"):
                check_mounts("acme/bad-desc", bad_desc_alias, {}, root=root)

            bad_manifest_alias = {
                "identity": {"id": "acme/bad-manifest"},
                "resources": {"tools": [{"id": "custom", "path": "tools/ok.json", "aliases": ["read"]}]},
                "mounts": {"exports": [{"point": "hya.tool/custom", "topology": "exclusive", "mode": "scoped"}]},
            }
            with self.assertRaisesRegex(ValueError, "protected tool `read`"):
                check_mounts("acme/bad-manifest", bad_manifest_alias, {}, root=root)

            incomplete = {
                "identity": {"id": "acme/incomplete"},
                "resources": {
                    "tools": [{"id": "custom", "path": "tools/ok.json"}],
                    "skills": [{"id": "guide", "path": "skills/guide/SKILL.md"}],
                },
                "mounts": {"exports": [{"point": "hya.tool/custom", "topology": "exclusive", "mode": "scoped"}]},
            }
            with self.assertRaisesRegex(ValueError, "hya.skill/guide"):
                check_mounts("acme/incomplete", incomplete, {}, root=root)

            complete = {
                "identity": {"id": "acme/complete"},
                "resources": {
                    "tools": [{"id": "custom", "path": "tools/ok.json", "aliases": ["fetch"]}],
                    "skills": [{"id": "guide", "path": "skills/guide/SKILL.md"}],
                },
                "mounts": {"exports": [
                    {"point": "hya.tool/custom", "topology": "exclusive", "mode": "scoped"},
                    {"point": "hya.skill/guide", "topology": "exclusive", "mode": "pure"},
                ]},
            }
            check_mounts("acme/complete", complete, {}, root=root)


class SdkGate(unittest.TestCase):
    def setUp(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        self.sdk = Path(root.name)
        self.facade = self.sdk / "crates/hya-bus"
        author = self.sdk / "crates/hya-bundle-sdk"
        author.mkdir(parents=True)
        (author / "Cargo.toml").touch()

    def write_manifest(self, layout, features):
        (self.sdk / "abi-manifest.json").write_text(json.dumps({
            "abi_major": 3, "sdk_layout": layout, "sdk_features": features,
        }))

    def test_published_layout_three_stays_legacy(self):
        self.write_manifest(3, ["binary_driver"])
        prepare(self.sdk)
        self.assertTrue((self.facade / "legacy.rs").exists())
        self.assertIn('version = "4.0.0"', (self.facade / "Cargo.toml").read_text())
        # Compatibility shim is idempotent and never satisfies release.
        before = (self.facade / "Cargo.toml").read_text()
        prepare(self.sdk)
        self.assertEqual((self.facade / "Cargo.toml").read_text(), before)
        with self.assertRaises(ValueError):
            prepare(self.sdk, require_release=True)

    def test_experimental_layout_three_with_facade_stays_out_of_releases(self):
        self.write_manifest(3, ["binary_driver", "json_driver"])
        (self.facade / "src").mkdir(parents=True)
        (self.facade / "src/lib.rs").touch()
        (self.facade / "Cargo.toml").touch()
        prepare(self.sdk)
        self.assertFalse((self.facade / "legacy.rs").exists())
        with self.assertRaises(ValueError):
            prepare(self.sdk, require_release=True)

    def test_release_needs_the_real_facade_and_feature_list(self):
        needed = [
            "binary_driver",
            "json_driver",
            "bus_attachments",
            "unified_mounts",
            "invoke_next",
            "bus_streams",
            "scoped_bus",
        ]
        self.write_manifest(4, needed)
        with self.assertRaises(ValueError):
            prepare(self.sdk, require_release=True)
        (self.facade / "src").mkdir(parents=True)
        (self.facade / "src/lib.rs").touch()
        (self.facade / "Cargo.toml").touch()
        prepare(self.sdk, require_release=True)
        for layout, features in [(3, needed), (4, []), (4, ["binary_driver", "json_driver"]),
                                 (4, ["binary_driver", "json_driver", "bus_attachments"]),
                                 (4, [f for f in needed if f != "unified_mounts"]),
                                 (4, [f for f in needed if f != "scoped_bus"]),
                                 (4, " ".join(needed)),
                                 (4, [*needed, {}])]:
            with self.subTest(layout=layout, features=features):
                self.write_manifest(layout, features)
                prepare(self.sdk)
                with self.assertRaises(ValueError):
                    prepare(self.sdk, require_release=True)


class DriverGate(unittest.TestCase):
    def test_requires_both_routes_in_order(self):
        scenario = {
            "binary": {"revision": 2},
            "runs": [{"provider": provider, "expected_stdout": "out"} for provider in (True, False, True)],
        }
        lines = [
            "binary provider=true revision=2 verified",
            "provider=true goal outcome: out",
            "binary provider=false revision=2 verified",
            "provider=false goal outcome: out",
            "binary provider=true revision=2 verified",
            "provider=true goal outcome: out",
            "test result: ok. 1 passed; 0 failed;",
        ]
        check_runs("goal", scenario, "\n".join(lines))
        with self.assertRaises(ValueError):
            check_runs("goal", {"runs": scenario["runs"]}, "\n".join(lines))
        for index in range(len(lines)):
            with self.subTest(omitted=index), self.assertRaises(ValueError):
                check_runs("goal", scenario, "\n".join(lines[:index] + lines[index + 1:]))
        with self.assertRaises(ValueError):
            check_runs("goal", scenario, "\n".join(lines).replace("revision=2", "revision=1"))
        with self.assertRaises(ValueError):
            check_runs("goal", scenario, "\n".join(lines).replace("false", "true"))


if __name__ == "__main__":
    unittest.main()
