import argparse
import fcntl
import os
import re
import stat
import sys
import tempfile
from contextlib import contextmanager, nullcontext
from pathlib import Path

import yaml


FLAGS = ("enabled", "overnight", "auto_approve")
PERCENTAGES = ("reserve_percent", "max_spend_percent")


class PolicyLoader(yaml.SafeLoader):
    def compose_node(self, parent, index):
        if self.check_event(yaml.AliasEvent):
            raise ValueError("YAML aliases are not supported")
        node = super().compose_node(parent, index)
        allowed = {"scalar": ("str", "bool", "int"), "mapping": ("map",), "sequence": ("seq",)}
        if node.tag not in {"tag:yaml.org,2002:" + tag for tag in allowed[node.id]}:
            raise ValueError("unsupported YAML type")
        if node.tag == "tag:yaml.org,2002:bool" and node.value.lower() not in ("true", "false"):
            raise ValueError("use true or false for boolean values")
        if node.tag == "tag:yaml.org,2002:int" and not re.fullmatch(r"0|-?[1-9][0-9]*", node.value):
            raise ValueError("expected a decimal integer")
        return node

    def construct_mapping(self, node, deep=False):
        result = {}
        for key_node, value_node in node.value:
            key = self.construct_object(key_node, deep=deep)
            if not isinstance(key, str) or key in result:
                raise ValueError("expected unique string keys")
            result[key] = self.construct_object(value_node, deep=deep)
        return result


def fields(value, name, expected):
    if type(value) is not dict or value.keys() != set(expected):
        raise ValueError(f"{name} requires exactly {', '.join(expected)}")


def binary(name):
    if not isinstance(name, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.+-]*", name):
        raise ValueError("expected a simple executable basename")
    return name


def validate(policy):
    optional = ("clients",) if isinstance(policy, dict) and "clients" in policy else ()
    fields(policy, "policy", (*FLAGS, "projects", "blocked_commands", "quota", *optional))
    if optional:
        names = policy["clients"]
        if not isinstance(names, list) or not names or len(names) > 16:
            raise ValueError("clients must be a nonempty list of at most 16 names")
        for name in names:
            binary(name)
        if len(names) != len(set(names)):
            raise ValueError("duplicate client")
    for flag in FLAGS:
        if type(policy[flag]) is not bool:
            raise ValueError(f"{flag} must be boolean")

    projects = policy["projects"]
    if type(projects) is not dict:
        raise ValueError("projects must be a mapping")
    for slug, project in projects.items():
        if not re.fullmatch(r"[a-z0-9]+(?:-[a-z0-9]+)*", slug):
            raise ValueError("invalid project slug")
        fields(project, slug, ("enabled", "mode"))
        if type(project["enabled"]) is not bool or project["mode"] not in ("improve", "errors"):
            raise ValueError(f"{slug} requires a boolean enabled and mode improve or errors")

    commands = policy["blocked_commands"]
    if type(commands) is not list:
        raise ValueError("blocked_commands must be a list")
    for name in commands:
        binary(name)

    quota = policy["quota"]
    fields(quota, "quota", PERCENTAGES)
    for key, value in quota.items():
        if type(value) is not int or not 0 <= value <= 100:
            raise ValueError(f"{key} must be an integer from 0 to 100")


def load(path) -> dict:
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, encoding="utf-8") as stream:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise ValueError("expected a regular configuration file")
        try:
            policy = yaml.load(stream, Loader=PolicyLoader)
        except (yaml.YAMLError, RecursionError) as exc:
            raise ValueError("invalid policy YAML") from exc
    validate(policy)
    return policy


@contextmanager
def locked(path):
    fd = os.open(str(path) + ".lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_uid != os.geteuid():
            raise ValueError("unsafe lock file")
        fcntl.flock(fd, fcntl.LOCK_EX)
        os.fchmod(fd, 0o600)
        yield
    finally:
        os.close(fd)


def save(path, content):
    fd, temporary = tempfile.mkstemp(dir=path.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as stream:
            os.fchmod(stream.fileno(), 0o600)
            stream.write(content)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    except BaseException:
        Path(temporary).unlink(missing_ok=True)
        raise


def edit(policy, args):
    if args.clients is not None:
        policy["clients"] = [item.strip() for item in args.clients.split(",")]
    for flag in FLAGS:
        value = getattr(args, flag)
        if value is not None:
            policy[flag] = value == "on"
    if args.project is not None:
        if args.project not in policy["projects"]:
            raise ValueError("unknown project")
        policy["projects"][args.project]["enabled"] = args.active == "on"
    for key in PERCENTAGES:
        value = getattr(args, key)
        if value is not None:
            policy["quota"][key] = value
    commands = policy["blocked_commands"]
    for name in args.block:
        if name not in commands:
            commands.append(name)
    policy["blocked_commands"] = [name for name in commands if name not in args.unblock]
    validate(policy)


def main(argv=None):
    import json
    parser = argparse.ArgumentParser(allow_abbrev=False)
    parser.add_argument("--config", type=Path, required=True)
    output = parser.add_mutually_exclusive_group()
    output.add_argument("--show", action="store_true", help="print effective YAML, including after edits")
    for key in (*FLAGS, "active"):
        parser.add_argument("--" + key.replace("_", "-"), choices=("on", "off"))
    parser.add_argument("--project")
    parser.add_argument("--clients", help="Ordered client names separated by commas")
    for key in PERCENTAGES:
        parser.add_argument("--" + key.replace("_", "-"), type=int)
    for option in ("--block", "--unblock"):
        parser.add_argument(option, action="append", type=binary, default=[])
    output.add_argument("--show-json", action="store_true")
    args = parser.parse_args(argv)
    if (args.project is None) != (args.active is None):
        parser.error("--project and --active must be used together")
    if set(args.block).intersection(args.unblock):
        parser.error("cannot block and unblock the same command")
    editing = args.block or args.unblock or any(
        getattr(args, key) is not None for key in (*FLAGS, *PERCENTAGES, "project", "clients")
    )
    try:
        with locked(args.config) if editing else nullcontext():
            policy = load(args.config)
            if editing:
                edit(policy, args)
            content = yaml.safe_dump(policy, sort_keys=False)
            if editing:
                save(args.config, content)
    except (OSError, ValueError) as exc:
        parser.error(str(exc))
    if args.show_json:
        sys.stdout.write(json.dumps(policy) + "\n")
    elif args.show or not editing:
        sys.stdout.write(content)


if __name__ == "__main__":
    main()
