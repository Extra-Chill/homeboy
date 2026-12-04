#!/usr/bin/env python3
"""Choose the homeboy-action release bump from the action's consumer contract.

`homeboy release` derives the bump from conventional commits, so a breaking
Homeboy CLI commit (`refactor(cli)!: ...`) that also updates `action/` asks for
a major action release and is skipped as `major-requires-flag`. Every later
automatic run sees the same commit and skips too (Extra-Chill/homeboy#20175).

The action's major version tracks its own consumer contract: the inputs and
outputs of `action.yml` and the `workflow_call` inputs, outputs and secrets of
its reusable workflows. This script compares that contract at the last
published release tag with HEAD:

* breaking commits in range, contract intact -> prints `minor`
* contract broken, or no breaking commits    -> prints nothing (auto-detect,
  so a real contract break still requires an explicit major bump)

Run from the repository checkout. Output is one `bump=<value>` line suitable
for `$GITHUB_OUTPUT`; the reasoning goes to stderr.
"""

import argparse
import re
import subprocess
import sys

import yaml


def git(*args: str, check: bool = True) -> str:
    result = subprocess.run(
        ["git", *args], capture_output=True, text=True, check=False
    )
    if check and result.returncode != 0:
        raise SystemExit(f"git {' '.join(args)} failed: {result.stderr.strip()}")
    return result.stdout if result.returncode == 0 else ""


def latest_release_tag(prefix: str) -> str | None:
    tags = git(
        "tag", "--merged", "HEAD", "--list", f"{prefix}*", "--sort=-v:refname"
    ).split()
    return tags[0] if tags else None


def is_breaking(subject: str, body: str) -> bool:
    """Mirror Homeboy's breaking-commit classification."""
    lower_body = body.lower()
    return (
        "!:" in subject
        or "breaking change" in subject.lower()
        or "breaking change:" in lower_body
        or "breaking-change:" in lower_body
    )


def breaking_commits(base: str, action_dir: str) -> list[str]:
    log = git("log", "--format=%H%x1f%s%x1f%b%x1e", f"{base}..HEAD", "--", action_dir)
    subjects = []
    for record in log.split("\x1e"):
        fields = record.strip("\n").split("\x1f")
        if len(fields) < 3:
            continue
        _sha, subject, body = fields[0], fields[1], fields[2]
        if is_breaking(subject, body):
            subjects.append(subject)
    return subjects


def mapping(value: object) -> dict:
    return value if isinstance(value, dict) else {}


def params(value: object) -> dict:
    """Normalize an inputs/outputs/secrets block to name -> attributes."""
    return {str(name): mapping(attrs) for name, attrs in mapping(value).items()}


def interface(text: str, is_action: bool) -> dict | None:
    document = mapping(yaml.safe_load(text))
    if is_action:
        return {
            "inputs": params(document.get("inputs")),
            "outputs": params(document.get("outputs")),
            "secrets": {},
        }
    triggers = document.get("on", document.get(True))
    if not isinstance(triggers, dict) or "workflow_call" not in triggers:
        return None
    call = mapping(triggers.get("workflow_call"))
    return {
        "inputs": params(call.get("inputs")),
        "outputs": params(call.get("outputs")),
        "secrets": params(call.get("secrets")),
    }


def contract_at(ref: str, action_dir: str) -> dict[str, dict]:
    """Map each contract file under `action_dir` to its interface at `ref`."""
    files = git("ls-tree", "-r", "--name-only", ref, "--", action_dir).splitlines()
    prefix = f"{action_dir.rstrip('/')}/"
    contract = {}
    for path in files:
        relative = path[len(prefix):] if path.startswith(prefix) else path
        is_action = relative in ("action.yml", "action.yaml")
        is_workflow = re.fullmatch(r"\.github/workflows/[^/]+\.ya?ml", relative)
        if not (is_action or is_workflow):
            continue
        shape = interface(git("show", f"{ref}:{path}"), is_action)
        if shape is not None:
            contract[relative] = shape
    return contract


def required(attrs: dict) -> bool:
    return attrs.get("required") is True


def contract_breaks(before: dict[str, dict], after: dict[str, dict]) -> list[str]:
    breaks = []
    for path, old in sorted(before.items()):
        new = after.get(path)
        if new is None:
            breaks.append(f"{path} is no longer published")
            continue
        for kind in ("inputs", "outputs", "secrets"):
            for name in sorted(set(old[kind]) - set(new[kind])):
                breaks.append(f"{path}: {kind[:-1]} '{name}' removed")
        for kind in ("inputs", "secrets"):
            for name, attrs in sorted(new[kind].items()):
                previous = old[kind].get(name)
                if required(attrs) and (previous is None or not required(previous)):
                    breaks.append(f"{path}: {kind[:-1]} '{name}' is now required")
        for name, attrs in sorted(new["inputs"].items()):
            previous = old["inputs"].get(name)
            if previous is not None and previous.get("type") != attrs.get("type"):
                breaks.append(f"{path}: input '{name}' changed type")
    return breaks


def decide(action_dir: str, tag_prefix: str) -> str:
    tag = latest_release_tag(tag_prefix)
    if tag is None:
        print("No published release tag; auto-detecting the bump.", file=sys.stderr)
        return ""
    breaking = breaking_commits(tag, action_dir)
    if not breaking:
        print(f"No breaking commits since {tag}; auto-detecting the bump.", file=sys.stderr)
        return ""
    breaks = contract_breaks(contract_at(tag, action_dir), contract_at("HEAD", action_dir))
    if breaks:
        print(
            f"Consumer contract changed since {tag}; a major release needs an explicit bump:",
            file=sys.stderr,
        )
        for line in breaks:
            print(f"  - {line}", file=sys.stderr)
        return ""
    print(
        f"Consumer contract unchanged since {tag}; releasing breaking commits as minor:",
        file=sys.stderr,
    )
    for subject in breaking:
        print(f"  - {subject}", file=sys.stderr)
    return "minor"


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--action-dir", default="action")
    parser.add_argument("--tag-prefix", default="homeboy-action-v")
    args = parser.parse_args()
    print(f"bump={decide(args.action_dir, args.tag_prefix)}")


if __name__ == "__main__":
    main()
