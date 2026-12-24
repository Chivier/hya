"""Negative and positive fixtures for the release SDK and driver checks."""
import json
from pathlib import Path
import re
import runpy
import tempfile
import unittest


prepare = runpy.run_path("scripts/prepare-bus-sdk.py")["prepare"]
validate_mount_point = runpy.run_path("scripts/check-bus.py")["validate_mount_point"]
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
        self.assertIn('version = "5.0.0"', (self.facade / "Cargo.toml").read_text())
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
