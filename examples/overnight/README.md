# Offline overnight demo

Run from the repository root on POSIX with Python 3.8+ and `/usr/bin/env`. The adapter uses only the standard library and needs no network or credentials.

```sh
python3 integrations/overnight/runner.py --config examples/overnight/config.json --output overnight-demo --dry-run
```

The runner writes `REPORT.md` with status `completed`. Omit `--dry-run` to also write `demo/demo.txt` containing `demo (improve)`. Each run needs a new output directory.
