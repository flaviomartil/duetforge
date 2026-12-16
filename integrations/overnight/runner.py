import argparse
import json
import os
from pathlib import Path
import re
import signal
import subprocess


def parse_json(data):
    def unique_keys(pairs):
        obj = dict(pairs)
        if len(obj) != len(pairs):
            raise ValueError("duplicate JSON key")
        return obj

    def invalid_constant(value):
        raise ValueError(f"invalid JSON constant {value}")

    return json.loads(data, object_pairs_hook=unique_keys, parse_constant=invalid_constant)


def load_config(path):
    config = parse_json(path.read_text(encoding="utf-8"))
    if not isinstance(config, dict):
        raise ValueError("expected a configuration object")
    adapter = config.get("adapter")
    if (not isinstance(adapter, list) or not adapter
            or not all(isinstance(arg, str) and "\0" not in arg for arg in adapter)
            or not Path(adapter[0]).is_absolute()):
        raise ValueError("adapter must be an argv array starting with an absolute executable path")
    timeout = config.get("timeout_seconds")
    if type(timeout) not in (int, float) or not 0 < timeout <= 2147483:
        raise ValueError("timeout_seconds must be positive and at most 2147483")
    projects = config.get("projects")
    if not isinstance(projects, list) or not projects:
        raise ValueError("projects must be a nonempty array")
    seen = set()
    for project in projects:
        if not isinstance(project, dict) or project.get("mode") not in ("improve", "errors"):
            raise ValueError("each project needs mode improve or errors")
        slug = project.get("id")
        if not isinstance(slug, str) or not re.fullmatch(r"[a-z0-9]+(?:-[a-z0-9]+)*", slug):
            raise ValueError("expected a lowercase project slug")
        if slug in seen:
            raise ValueError(f"duplicate project id {slug}")
        seen.add(slug)
    return adapter, projects, timeout


def parse_response(data, output):
    result = parse_json(data.decode("utf-8"))
    if not isinstance(result, dict) or result.get("status") not in ("completed", "skipped", "failed"):
        raise ValueError("invalid adapter status")
    for key in ("summary", "tests"):
        if not isinstance(result.get(key), str):
            raise ValueError(f"expected a string for {key}")
    artifacts = result.get("artifacts")
    if not isinstance(artifacts, list):
        raise ValueError("expected an artifacts array")
    for name in artifacts:
        if not isinstance(name, str) or not name or "\0" in name:
            raise ValueError("invalid artifact path")
        path = Path(name)
        if (path.is_absolute() or ".." in path.parts or not path.parts
                or output not in (output / path).resolve().parents):
            raise ValueError("artifact path must stay inside the project directory")
    return result


def run_project(adapter, project, output, timeout, dry_run, policy_path=None, scheduled=False):
    if policy_path:
        if __package__:
            from .policy import load
        else:
            from policy import load
        rules = load(policy_path)
        item = rules["projects"].get(project["id"])
        if not rules["enabled"] or not item or not item["enabled"] or (scheduled and not rules["overnight"]):
            return {"status":"skipped", "summary":"Disabled by policy"}
        if not dry_run and not rules["auto_approve"]:
            return {"status":"skipped", "summary":"Automatic approval disabled"}
        if item["mode"] != project["mode"]:
            raise ValueError("Project mode conflicts with policy")
    output.mkdir()
    request = {
        "version": 1,
        "project": project["id"],
        "mode": project["mode"],
        "output": str(output),
        "dry_run": dry_run,
    }
    if policy_path:
        request["policy"] = {"quota":rules["quota"], "blocked_commands":rules["blocked_commands"], "overnight":scheduled}
        if "clients" in rules:
            request["policy"]["clients"] = rules["clients"]
    process = subprocess.Popen(
        adapter, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL, start_new_session=True, shell=False,
    )
    try:
        stdout, _ = process.communicate(input=json.dumps(request).encode() + b"\n", timeout=timeout)
    except BaseException:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        process.stdin.close()
        process.stdout.close()
        process.wait()
        raise
    if process.returncode:
        raise ValueError(f"adapter exited with code {process.returncode}")
    return parse_response(stdout, output)


def report_entry(project, result):
    lines = [f"## {project['id']} ({project['mode']}) — {result['status']}"]
    for key in ("summary", "tests", "artifacts"):
        value = result.get(key)
        if value:
            lines.extend(["", key.capitalize(), ""])
            if key == "artifacts":
                value = "\n".join(value)
            lines.extend("    " + line for line in value.splitlines())
    return "\n".join(lines) + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(allow_abbrev=False)
    parser.add_argument("--config", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--policy", type=Path)
    parser.add_argument("--overnight", action="store_true")
    args = parser.parse_args(argv)
    if args.overnight and not args.policy:
        parser.error("--overnight requires --policy")
    try:
        adapter, projects, timeout = load_config(args.config)
        args.output.mkdir(mode=0o700, parents=True)
        output = args.output.resolve()
        failed = False
        with (output / "REPORT.md").open("x", encoding="utf-8", errors="backslashreplace") as report:
            report.write("# Morning report" + (" (dry run)" if args.dry_run else "") + "\n")
            for project in projects:
                try:
                    result = run_project(adapter, project, output / project["id"], timeout, args.dry_run, args.policy, args.overnight)
                except subprocess.TimeoutExpired:
                    result = {"status": "failed", "summary": f"Timeout after {timeout} seconds"}
                except (OSError, ValueError, RuntimeError, OverflowError) as error:
                    result = {"status": "failed", "summary": str(error)}
                failed |= result["status"] == "failed"
                report.write("\n" + report_entry(project, result))
                report.flush()
        return int(failed)
    except (OSError, ValueError, RuntimeError, OverflowError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    raise SystemExit(main())
