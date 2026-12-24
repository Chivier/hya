#!/usr/bin/env python3
"""Create plan iterations and read the local task list."""

import argparse
import graphlib
import html
import json
import re
import subprocess
import sys
from itertools import zip_longest
from pathlib import Path


ITERATION = re.compile(r"p([1-9][0-9]*)")
WORKSPACE = (".dev", ".plan", ".lint")
COLUMNS = ("todo", "doing", "blocked", "done")
PLAN_TEMPLATE = Path(__file__).resolve().parents[1] / "templates/PLAN.md"


def git(*args: str, cwd=None) -> str:
    result = subprocess.run(
        ["git", *args], cwd=cwd, capture_output=True, encoding="utf-8"
    )
    if result.returncode != 0:
        raise ValueError("Run inside a Git working copy with the required Git configuration.")
    return result.stdout


def primary_worktree() -> Path:
    first = git("worktree", "list", "--porcelain", "-z").split("\0\0", 1)[0]
    head, *fields = first.split("\0")
    if not head.startswith("worktree ") or "bare" in fields:
        raise ValueError("A Git repository with a primary working tree is required.")
    return Path(head.removeprefix("worktree "))


def iteration_numbers(plans: Path) -> list[int]:
    if not plans.exists():
        return []
    return [
        int(match[1]) for entry in plans.iterdir()
        if (match := ITERATION.fullmatch(entry.name))
    ]


def is_ignored(root: Path, name: str) -> bool:
    # The trailing component makes Git treat the directory as one even before it exists.
    result = subprocess.run(
        ["git", "check-ignore", "-q", "--no-index", f"{name}/probe"], cwd=root, capture_output=True
    )
    if result.returncode not in (0, 1):
        raise ValueError("Git could not evaluate the project's ignore rules.")
    return result.returncode == 0


def check_ignored(root: Path) -> None:
    # The primary worktree may hold another task's changes, so never edit its .gitignore.
    if missing := [name for name in WORKSPACE if not is_ignored(root, name)]:
        raise ValueError(f"Git does not ignore {', '.join(missing)} in {root}. Update that checkout first.")


def new_iteration(root: Path, plans: Path, title: str) -> Path:
    title = title.strip()
    if not title or len(title.splitlines()) != 1:
        raise ValueError("Enter a one-line iteration title.")
    template = PLAN_TEMPLATE.read_text(encoding="utf-8")
    check_ignored(root)
    for directory in (root / ".dev", root / ".lint", plans):
        directory.mkdir(exist_ok=True)

    number = max(iteration_numbers(plans), default=0) + 1
    while True:
        directory = plans / f"p{number}"
        try:
            directory.mkdir()
            break
        except FileExistsError:
            number += 1

    (directory / "PLAN.md").write_text(f"# {directory.name} · {title}\n\n{template}", encoding="utf-8")
    (directory / "tasks.json").write_text("[]\n", encoding="utf-8")
    return directory


def select_iteration(plans: Path, requested: str) -> Path:
    if not ITERATION.fullmatch(requested):
        raise ValueError("Use an iteration such as p1 or p2.")
    directory = plans / requested
    if not directory.is_dir():
        raise ValueError(f"No iteration {requested}. Create one with the new command first.")
    return directory


def nonempty(value) -> bool:
    return isinstance(value, str) and bool(value.strip())


def load_tasks(directory: Path) -> list[dict]:
    tasks = json.loads((directory / "tasks.json").read_text(encoding="utf-8"))
    if not isinstance(tasks, list):
        raise ValueError("tasks.json must contain a list of tasks.")
    graph = {}
    for task in tasks:
        if not isinstance(task, dict):
            raise ValueError("Each task must be a JSON object.")
        task_id = task.get("id")
        if type(task_id) is not int or task_id < 1 or task_id in graph:
            raise ValueError("Task IDs must be unique positive integers.")
        title = task.get("title")
        if not nonempty(title) or len(title) > 160 or title.splitlines() != [title]:
            raise ValueError(f"Task {task_id} needs a one-line title of up to 160 characters.")
        status = task.get("status")
        if status not in COLUMNS or not nonempty(task.get("verify")):
            raise ValueError(f"Task {task_id} needs a valid status and a verification step.")
        dependencies = task.get("depends_on")
        if (
            not isinstance(dependencies, list)
            or any(type(dep) is not int or dep < 1 for dep in dependencies)
            or len(dependencies) != len(set(dependencies))
        ):
            raise ValueError(f"Task {task_id} needs a list of distinct positive dependency IDs.")
        if status == "blocked" and not nonempty(task.get("blocked_reason")):
            raise ValueError(f"Blocked task {task_id} needs a reason.")
        if status == "done" and not nonempty(task.get("evidence")):
            raise ValueError(f"Done task {task_id} needs verification evidence.")
        graph[task_id] = dependencies

    for task_id, dependencies in graph.items():
        if missing := set(dependencies).difference(graph):
            raise ValueError(f"Task {task_id} refers to missing dependencies: {sorted(missing)}")
    try:
        graphlib.TopologicalSorter(graph).prepare()
    except graphlib.CycleError as error:
        raise ValueError(f"Cyclic task dependencies: {error.args[1]}") from error
    return tasks


def show_board(iteration: str, tasks: list[dict]) -> None:
    columns = {status: [] for status in COLUMNS}
    for task in tasks:
        title = html.escape(task["title"]).replace("|", "&#124;")
        columns[task["status"]].append(f"{iteration}.{task['id']} {title}")
    print("| To do | Doing | Blocked | Done |")
    print("| --- | --- | --- | --- |")
    for row in zip_longest(*columns.values(), fillvalue=""):
        print("| " + " | ".join(row) + " |")


def show_next(iteration: str, tasks: list[dict]) -> None:
    done = {task["id"] for task in tasks if task["status"] == "done"}
    for task in tasks:
        if task["status"] == "todo" and done.issuperset(task["depends_on"]):
            print(f"{iteration}.{task['id']} {task['title']}")
            return
    print("No ready task.")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("new", help="create the next numbered iteration").add_argument("title")
    for name, help_text in (
        ("board", "show the local Kanban board"),
        ("next", "show the first ready task"),
    ):
        commands.add_parser(name, help=help_text).add_argument("iteration")
    args = parser.parse_args()

    try:
        root = primary_worktree()
        plans = root / ".plan"
        if args.command == "new":
            print(new_iteration(root, plans, args.title))
            return 0

        directory = select_iteration(plans, args.iteration)
        tasks = load_tasks(directory)
        if args.command == "board":
            show_board(directory.name, tasks)
        else:
            show_next(directory.name, tasks)
    except (OSError, ValueError) as error:
        print(f"plan: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
