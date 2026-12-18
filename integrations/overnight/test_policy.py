import json
import stat
import subprocess
import sys
import tempfile
import unittest
from copy import deepcopy
from pathlib import Path
from unittest.mock import patch

import yaml

if __package__:
    from . import policy
else:
    import policy


class PolicyTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "policy.yml"
        self.config = {
            "enabled": False,
            "overnight": True,
            "auto_approve": False,
            "projects": {
                "example": {"enabled": False, "mode": "improve"},
                "other": {"enabled": True, "mode": "errors"},
            },
            "blocked_commands": ["ssh", "scp"],
            "quota": {"reserve_percent": 20, "max_spend_percent": 60},
        }
        self.path.write_text(yaml.safe_dump(self.config), encoding="utf-8")

    def cli(self, *args, status=0):
        result = subprocess.run(
            [sys.executable, "-B", policy.__file__, "--config", self.path, *args],
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(result.returncode, status, result.stderr)
        if status == 0:
            return yaml.safe_load(result.stdout)

    def test_clients(self):
        self.assertIsNone(self.cli("--clients", "kimi,custom-cli"))
        result = self.cli("--show")
        self.assertEqual(result["clients"], ["kimi", "custom-cli"])
        for value in ("", "kimi,kimi", "../client", "a,b|c"):
            self.cli("--clients", value, status=2)
        self.assertEqual(policy.load(self.path), result)

    def test_load_and_example(self):
        self.assertEqual(policy.load(self.path), self.config)
        example = Path(__file__).with_name("example.yml")
        self.assertIn("example", policy.load(example)["projects"])

    def test_exact_keys(self):
        for route in [(), ("projects", "example"), ("quota",)]:
            mapping = self.config
            for part in route:
                mapping = mapping[part]
            for key in [*mapping, "unexpected"]:
                with self.subTest(route=route, key=key):
                    data = deepcopy(self.config)
                    target = data
                    for part in route:
                        target = target[part]
                    if key in target:
                        del target[key]
                    else:
                        target[key] = True
                    self.path.write_text(yaml.safe_dump(data), encoding="utf-8")
                    with self.assertRaises(ValueError):
                        policy.load(self.path)

    def test_invalid_values(self):
        cases = {
            "enabled": [1, "true", None],
            "overnight": [0, "false"],
            "auto_approve": ["on", 1],
            "projects": [[], {"../bad": self.config["projects"]["example"]}],
            "projects.example": [False, []],
            "projects.example.enabled": [1, "yes"],
            "projects.example.mode": ["unknown", None, []],
            "blocked_commands": ["ssh", [1], [""], ["/bin/sh"], ["../ssh"],
                                 ["ssh -V"], ["a;b"], ["$(id)"], ["*"]],
            "quota": [None, []],
            "quota.reserve_percent": [-1, 101, True, "10", 1.5],
            "quota.max_spend_percent": [-1, 101, False, "20", 2.0],
        }
        for field, values in cases.items():
            *route, key = field.split(".")
            for value in values:
                with self.subTest(field=field, value=value):
                    data = deepcopy(self.config)
                    target = data
                    for part in route:
                        target = target[part]
                    target[key] = value
                    self.path.write_text(yaml.safe_dump(data), encoding="utf-8")
                    with self.assertRaises(ValueError):
                        policy.load(self.path)

    def test_invalid_and_unsafe_yaml(self):
        valid = self.path.read_text(encoding="utf-8")
        for source in (
            "", "[]", "enabled: [", valid + "---\n{}",
            valid + "enabled: true\n",
            valid.replace("enabled: false", "enabled: !!python/object/apply:builtins.bool [1]", 1),
        ):
            with self.subTest(source=source):
                self.path.write_text(source, encoding="utf-8")
                with self.assertRaises(ValueError):
                    policy.load(self.path)

    def test_display_preserves_file(self):
        original = self.path.read_bytes()
        before = self.path.stat()
        for args in [(), ("--show",)]:
            with self.subTest(args=args):
                self.assertEqual(self.cli(*args), self.config)
                self.assertEqual(self.path.read_bytes(), original)
                after = self.path.stat()
                self.assertEqual(after.st_ino, before.st_ino)
                self.assertEqual(after.st_mtime_ns, before.st_mtime_ns)
                self.assertEqual(after.st_mode, before.st_mode)

    def test_conflicting_output_options_preserve_file(self):
        original = self.path.read_bytes()
        self.cli("--show", "--show-json", "--enabled", "on", status=2)
        self.assertEqual(self.path.read_bytes(), original)

    def test_output_options_work_individually(self):
        self.assertEqual(self.cli("--show"), self.config)
        result = subprocess.run(
            [sys.executable, "-B", policy.__file__, "--config", self.path, "--show-json"],
            capture_output=True, text=True, timeout=10, check=True,
        )
        self.assertEqual(json.loads(result.stdout), self.config)

    def test_atomic_edit(self):
        self.path.chmod(0o644)
        original = self.path.read_bytes()
        with self.path.open("rb") as previous:
            result = self.cli(
                "--show",
                "--enabled", "on", "--overnight", "off", "--auto-approve", "on",
                "--project", "example", "--active", "on",
                "--reserve-percent", "0", "--max-spend-percent", "100",
                "--block", "rsync", "--unblock", "scp",
            )
            self.assertEqual(previous.read(), original)
        self.config.update(enabled=True, overnight=False, auto_approve=True)
        self.config["projects"]["example"]["enabled"] = True
        self.config["quota"] = {"reserve_percent": 0, "max_spend_percent": 100}
        self.assertCountEqual(result["blocked_commands"], ["ssh", "rsync"])
        self.config["blocked_commands"] = result["blocked_commands"]
        self.assertEqual(result, self.config)
        self.assertEqual(policy.load(self.path), self.config)
        lock, = self.path.parent.glob("*.lock")
        for file in (self.path, lock):
            self.assertEqual(stat.S_IMODE(file.stat().st_mode), 0o600)

    def test_failed_replace_cleans_up(self):
        original = self.path.read_bytes()
        with patch.object(policy.os, "replace", side_effect=OSError("write failed")):
            with self.assertRaises(OSError):
                policy.save(self.path, "replacement")
        self.assertEqual(self.path.read_bytes(), original)
        self.assertEqual(list(self.path.parent.iterdir()), [self.path])

    def test_concurrent_edits(self):
        names = ["tool-1", "tool-2", "tool-3", "tool-4"]
        processes = []
        for name in names:
            process = subprocess.Popen(
                [sys.executable, "-B", policy.__file__, "--config", self.path, "--block", name],
                stdout=subprocess.DEVNULL,
            )
            self.addCleanup(process.wait)
            self.addCleanup(process.kill)
            processes.append(process)
        for process in processes:
            self.assertEqual(process.wait(timeout=10), 0)
        self.assertCountEqual(policy.load(self.path)["blocked_commands"], ["ssh", "scp", *names])

    def test_reject_symlink_lock(self):
        lock = self.path.with_suffix(".yml.lock")
        lock.symlink_to(self.path)
        original = self.path.stat()
        self.cli("--enabled", "on", status=2)
        self.assertEqual(self.path.stat().st_mode, original.st_mode)
        self.assertEqual(policy.load(self.path), self.config)

    def test_invalid_edits_preserve_file(self):
        original = self.path.read_bytes()
        inode = self.path.stat().st_ino
        for args in [
            ("--project", "example"), ("--active", "off"),
            ("--project", "missing", "--active", "on"),
            ("--overnight", "yes"), ("--reserve-percent", "-1"),
            ("--max-spend-percent", "101"), ("--block", "/bin/ssh"),
            ("--unblock", "ssh -V"),
        ]:
            with self.subTest(args=args):
                self.cli("--enabled", "on", *args, status=2)
                self.assertEqual(self.path.read_bytes(), original)
                self.assertEqual(self.path.stat().st_ino, inode)

    def test_cli_rejects_invalid_config(self):
        self.path.write_bytes(b"enabled: [")
        self.cli("--show", status=2)
        self.cli("--enabled", "on", status=2)
        self.assertEqual(self.path.read_bytes(), b"enabled: [")


if __name__ == "__main__":
    unittest.main()
