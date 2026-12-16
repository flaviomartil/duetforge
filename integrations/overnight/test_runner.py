import io
import json
import signal
import subprocess
import sys
import tempfile
import unittest
from contextlib import ExitStack, redirect_stderr
from pathlib import Path
from unittest.mock import Mock, patch

if __package__:
    from . import runner
else:
    import runner


def response(**changes):
    result = dict(status="completed", summary="Done", tests="Passed", artifacts=["logs/test.txt"])
    return json.dumps({**result, **changes}).encode(), None


class RunnerCliTests(unittest.TestCase):
    def test_cli_loads_policy_in_script_and_module_modes(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        work = Path(directory.name)
        root = Path(__file__).resolve().parents[2]
        config = root / "examples/overnight/config.json"
        rules = work / "policy.yml"
        rules.write_text(json.dumps({
            "enabled": True, "overnight": False, "auto_approve": False,
            "projects": {"demo": {"enabled": True, "mode": "improve"}},
            "blocked_commands": [],
            "quota": {"reserve_percent": 25, "max_spend_percent": 20},
        }), encoding="utf-8")
        entries = (
            ("integrations/overnight/runner.py",),
            ("-m", "integrations.overnight.runner"),
        )
        for index, entry in enumerate(entries):
            for with_policy in (True, False):
                with self.subTest(entry=entry, with_policy=with_policy):
                    output = work / f"out-{index}-{with_policy}"
                    # Without a policy the runner must work without site-packages.
                    python_flags = [] if with_policy else ["-S"]
                    policy_flags = ["--policy", str(rules)] if with_policy else []
                    result = subprocess.run(
                        [sys.executable, *python_flags, *entry, "--config", str(config),
                         "--output", str(output), "--dry-run", *policy_flags],
                        cwd=root, capture_output=True, text=True, timeout=10,
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    report = (output / "REPORT.md").read_text(encoding="utf-8")
                    self.assertIn("demo (improve) — completed", report)


class RunnerTests(unittest.TestCase):
    def setUp(self):
        stack = ExitStack()
        self.addCleanup(stack.close)
        root = Path(stack.enter_context(tempfile.TemporaryDirectory())).resolve()
        self.config = root / "config.json"
        self.output = root / "out"
        self.report = self.output / "REPORT.md"
        self.adapter = [sys.executable, "adapter with spaces.py"]
        self.projects = [{"id": "app-one", "mode": "improve"}]
        self.popen = stack.enter_context(patch.object(runner.subprocess, "Popen"))
        self.killpg = stack.enter_context(patch.object(runner.os, "killpg"))
        self.process = self.popen.return_value
        self.process.returncode = 0
        self.process.communicate.return_value = response()

    def invoke(self, *flags, **changes):
        config = dict(adapter=self.adapter, timeout_seconds=3, projects=self.projects)
        self.config.write_text(json.dumps({**config, **changes}), encoding="utf-8")
        return runner.main(["--config", str(self.config), "--output", str(self.output), *flags])

    def test_adapter_request_and_report(self):
        self.assertEqual(self.invoke(), 0)
        self.popen.assert_called_once_with(
            self.adapter, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, start_new_session=True, shell=False,
        )
        self.process.communicate.assert_called_once()
        args = self.process.communicate.call_args.kwargs
        self.assertEqual(args["timeout"], 3)
        self.assertIsInstance(args["input"], bytes)
        self.assertEqual(json.loads(args["input"]), {
            "version": 1, "project": "app-one", "mode": "improve",
            "output": str(self.output / "app-one"), "dry_run": False,
        })
        self.assertEqual(list((self.output / "app-one").iterdir()), [])
        report = self.report.read_text(encoding="utf-8")
        for field in ("app-one", "improve", "completed", "Done", "Passed", "logs/test.txt"):
            self.assertIn(field, report)

    def test_policy_blocks_before_launch(self):
        rules = self.config.with_suffix(".yml")
        rules.write_text(json.dumps(dict(enabled=True, overnight=True, auto_approve=False,
            projects={"app-one":dict(enabled=True,mode="improve")}, blocked_commands=["ssh"],
            quota=dict(reserve_percent=30,max_spend_percent=10))))
        self.assertEqual(self.invoke("--policy",str(rules),"--overnight"),0)
        self.popen.assert_not_called()
        self.assertIn("Automatic approval disabled",self.report.read_text())

    def test_policy_is_forwarded(self):
        rules = self.config.with_suffix(".yml")
        rules.write_text(json.dumps(dict(enabled=True, overnight=True, auto_approve=True,
            projects={"app-one":dict(enabled=True,mode="improve")}, blocked_commands=["ssh"],
            quota=dict(reserve_percent=30,max_spend_percent=10))))
        self.assertEqual(self.invoke("--policy",str(rules),"--overnight"),0)
        req=json.loads(self.process.communicate.call_args.kwargs["input"])
        self.assertEqual(req["policy"]["blocked_commands"],["ssh"])
        self.assertEqual(req["policy"]["quota"]["reserve_percent"],30)

    def test_dry_run_forwards_flag_and_accepts_skipped(self):
        self.process.communicate.return_value = response(status="skipped", artifacts=[])
        self.assertEqual(self.invoke("--dry-run"), 0)
        self.assertIs(json.loads(self.process.communicate.call_args.kwargs["input"])["dry_run"], True)
        self.assertIn("skipped", self.report.read_text(encoding="utf-8"))

    def test_project_failures_do_not_stop_later_projects(self):
        replies = [
            response(status="failed"), (b"bad json", None), response(status="unknown"),
            response(tests=[]), response(artifacts=["../escape"]), response(artifacts=["/tmp/x"]),
            (b'{"status":"failed","status":"completed","summary":"","tests":"","artifacts":[]}', None),
            (b'{"status":"completed","summary":"","tests":"","artifacts":[],"extra":NaN}', None),
            response(), response(),
        ]
        projects = [{"id": f"app-{i}", "mode": "errors"} for i in range(len(replies))]
        processes = [Mock(returncode=0) for _ in replies]
        processes[-2].returncode = 7
        for process, reply in zip(processes, replies):
            process.communicate.return_value = reply
        self.popen.side_effect = processes
        self.assertEqual(self.invoke(projects=projects), 1)
        report = self.report.read_text(encoding="utf-8")
        for project in projects[:-1]:
            self.assertRegex(report, rf"{project['id']} .*failed")
        self.assertRegex(report, rf"{projects[-1]['id']} .*completed")

    def test_timeout_kills_process_group_and_reaps_child(self):
        self.process.pid = 4321
        self.process.communicate.side_effect = subprocess.TimeoutExpired(self.adapter, 3)
        self.assertEqual(self.invoke(), 1)
        self.killpg.assert_called_once_with(4321, signal.SIGKILL)
        self.process.wait.assert_called_once_with()
        self.assertIn("timeout", self.report.read_text(encoding="utf-8").lower())

    def test_launch_error_and_symlink_escape_are_isolated(self):
        def reply(input, timeout):
            output = Path(json.loads(input)["output"])
            (output / "logs").symlink_to(output.parent, target_is_directory=True)
            return response()

        unsafe = Mock(returncode=0)
        unsafe.communicate.side_effect = reply
        self.popen.side_effect = [OSError("launch error"), unsafe, self.process]
        projects = [{"id": slug, "mode": "errors"} for slug in ("first", "second", "last")]
        self.assertEqual(self.invoke(projects=projects), 1)
        report = self.report.read_text(encoding="utf-8")
        self.assertIn("launch error", report)
        self.assertRegex(report, "second .*failed")
        self.assertRegex(report, "last .*completed")
        self.assertEqual(self.popen.call_count, 3)

    def test_invalid_config_stops_before_launch(self):
        for changes in (
            dict(adapter="python"), dict(adapter=["relative"]), dict(timeout_seconds=0),
            dict(timeout_seconds=2592000), dict(timeout_seconds=True), dict(projects=[]), dict(projects=self.projects * 2),
            dict(projects=[{"id": "../escape", "mode": "errors"}]),
            dict(projects=[{"id": "app", "mode": "unknown"}]),
        ):
            with self.subTest(changes=changes), redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as error:
                    self.invoke(**changes)
                self.assertEqual(error.exception.code, 2)
                self.assertFalse(self.output.exists())
        self.popen.assert_not_called()

    def test_existing_output_is_preserved(self):
        self.output.mkdir()
        self.report.write_text("original", encoding="utf-8")
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as error:
            self.invoke()
        self.assertEqual(error.exception.code, 2)
        self.assertEqual(self.report.read_text(encoding="utf-8"), "original")
        self.popen.assert_not_called()


if __name__ == "__main__":
    unittest.main()
