# Overnight runner

Run one trusted adapter per project and collect a morning report. Requires Python 3.8+ on POSIX and uses only the standard library.

For a working example, try the [offline demo](../../examples/overnight/) from the repository root. To use your own adapter, create a private `config.json` as described below. From this directory, run

```sh
python3 runner.py --config config.json --output runs/first --dry-run
```

Use a new output directory for every invocation. Remove `--dry-run` for a live run. Both modes invoke the adapter. The adapter must honor `dry_run` and avoid changes outside its output directory during a dry run.

## Configuration

### Optional YAML controls

Install PyYAML 6 in the Python environment used by both scripts. Copy [example.yml](example.yml) to a private file. The example disables execution until explicitly enabled. Project IDs and modes must agree with the runner configuration.

```sh
python3 policy.py --config private.yml --show
python3 policy.py --config private.yml --enabled on --overnight on --auto-approve on
python3 policy.py --config private.yml --project example --active on
python3 policy.py --config private.yml --reserve-percent 30 --max-spend-percent 20
python3 policy.py --config private.yml --clients codex,claude,kimi,antigravity
python3 policy.py --config private.yml --block ssh --block scp
python3 runner.py --config config.json --policy private.yml --overnight --output runs/next --dry-run
```

The runner checks the policy before invoking each adapter. Scheduled calls require `--overnight --policy PATH`. A disabled project or switch produces a skipped result. Dry runs may continue with automatic approval disabled. Running without a policy preserves the original manual protocol.

With YAML enabled the request includes a `policy` object containing `overnight`, `blocked_commands` and `quota`. An optional ordered `clients` list is forwarded to the adapter. The adapter defines supported names and selection rules. Use a trusted adapter that enforces those limits. The runner does not sandbox arbitrary executables. The reserve is a minimum percentage remaining and the spending limit is measured in percentage points. Adapters define their own provider, accounting period and sampling interval. A command name denotes a binary, not a shell expression.

### Adapter settings

Save this example as `config.json` and replace the executable and arguments with your own.

```json
{
  "adapter": ["/opt/bin/adapter", "--batch"],
  "projects": [
    {"id": "example", "mode": "improve"},
    {"id": "sample", "mode": "errors"}
  ],
  "timeout_seconds": 5400
}
```

The first argument must be an absolute executable path. The runner passes the argument array directly without a shell. Use only trusted configurations and adapters. The adapter inherits the working directory, environment and permissions of the caller.

Provide at least one project. IDs must be unique and consist of lowercase ASCII letters and digits, with optional single hyphens between groups. Modes are `improve` and `errors`. The timeout is in seconds per project, greater than zero and at most 2,147,483 to fit the POSIX poll timeout in milliseconds.

## Adapter protocol v1

Read one UTF-8 JSON object from stdin. The runner creates an empty directory for each project and supplies its absolute path.

```json
{"version":1,"project":"example","mode":"improve","output":"/tmp/runs/first/example","dry_run":true}
```

Write one UTF-8 JSON object to stdout and exit with code zero, including when reporting a project failure.

```json
{"status":"completed","summary":"Checked inputs","tests":"3 passed","artifacts":["checks/results.txt"]}
```

All four fields are required. Use `completed`, `skipped` or `failed` for status. Summary and tests are strings. Artifacts are paths relative to the project output directory. Use `[]` when there are none. Paths must stay inside that directory and cannot include `..` components. Keep responses small because the runner buffers stdout in memory. The runner checks containment without requiring files to exist. It discards stderr.

## Results

Projects run once each, in order. A launch error, nonzero exit, invalid response or timeout marks that project as failed and processing continues. On timeout the runner sends `SIGKILL` to the adapter's process group. Keep child processes in that group.

Read `REPORT.md` in the output directory for each project's status, summary, tests and artifact paths. Exit code `0` means all projects completed or skipped, `1` means at least one failed, and `2` means a CLI, configuration or report setup/write error.

Run the mock tests with `python3 -B -m unittest -v test_runner`.
