import json
import sys
from pathlib import Path

request = json.load(sys.stdin)
summary = f"{request['project']} ({request['mode']})"
artifacts = []
if not request["dry_run"]:
    (Path(request["output"]) / "demo.txt").write_text(summary + "\n", encoding="utf-8")
    artifacts.append("demo.txt")

json.dump({
    "status": "completed",
    "summary": summary,
    "tests": "No tests run (offline demo)",
    "artifacts": artifacts,
}, sys.stdout)
