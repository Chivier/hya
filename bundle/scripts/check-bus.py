"""Audit the complete official inventory after both package builds."""
from collections import Counter
import json
from pathlib import Path
import subprocess
import sys


def _load_yaml(data):
    import yaml

    return yaml.safe_load(data)


SYSTEM_MOUNT_KINDS = {
    "tool",
    "hook",
    "api",
    "provider",
    "oauth",
    "uri",
    "driver",
    "reducer",
    "rewriter",
    "post_write",
    "skill",
    "agent",
    "command",
    "events",
}
MOUNT_TOPOLOGIES = {"exclusive", "pipeline", "fan_out"}
MOUNT_MODES = {"pure", "scoped"}
RESERVED_TOOL_MOUNTS = {"hya.tool/todo", "hya.tool/rewrite"}
PROTECTED_TOOL_ALIASES = {"todo", "rewrite", "read"}
MAX_MOUNT_POINT_BYTES = 256
_ASCII_ALNUM = set(b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz")
_CONTRACT_TOKEN_BYTES = _ASCII_ALNUM | set(b"._-")
_SYSTEM_TARGET_BYTES = _ASCII_ALNUM | set(b"._-:")


def require(ok, subject, message):
    if not ok:
        raise ValueError(f"{subject}: {message}")


def _is_valid_contract_token(seg):
    if not seg or seg in {".", ".."} or ".." in seg:
        return False
    raw = seg.encode("utf-8")
    return raw[0] in _ASCII_ALNUM and all(b in _CONTRACT_TOKEN_BYTES for b in raw)


def _is_valid_contract_namespace(ns):
    return bool(ns) and all(_is_valid_contract_token(seg) for seg in ns.split("/"))


def _is_valid_system_target(target):
    if not target or target.startswith("/") or target.endswith("/"):
        return False
    for seg in target.split("/"):
        if not seg or seg in {".", ".."} or ".." in seg:
            return False
        raw = seg.encode("utf-8")
        if not all(b in _SYSTEM_TARGET_BYTES for b in raw):
            return False
    return True


def validate_mount_point(subject, point):
    require(isinstance(point, str), subject, f"invalid mount point {point!r}")
    raw = point.encode("utf-8")
    require(
        1 <= len(raw) <= MAX_MOUNT_POINT_BYTES,
        subject,
        f"mount point must be 1..={MAX_MOUNT_POINT_BYTES} bytes: {point!r}",
    )
    require(
        not any(b == 0 or b <= 0x1F or b == 0x7F or b == 0x20 for b in raw),
        subject,
        f"mount point must not contain whitespace or control characters: {point!r}",
    )
    if point.startswith("hya."):
        rest = point.removeprefix("hya.")
        require("/" in rest, subject, f"system mount must have `hya.<kind>/<target>` form: {point!r}")
        kind, _, target = rest.partition("/")
        require(
            kind in SYSTEM_MOUNT_KINDS,
            subject,
            f"unknown system mount kind {kind!r} in {point!r}",
        )
        require(
            _is_valid_system_target(target),
            subject,
            f"invalid system mount target in {point!r}",
        )
        return
    require(
        point not in {"hya", "host"}
        and not point.startswith("hya/")
        and not point.startswith("host/")
        and not point.startswith("host."),
        subject,
        f"reserved mount prefix in {point!r}",
    )
    require("/" in point, subject, f"mount point must contain `/`: {point!r}")
    namespace, _, operation = point.rpartition("/")
    first_seg = namespace.split("/", 1)[0]
    require(
        first_seg not in {"hya", "host"}
        and not first_seg.startswith("hya.")
        and not first_seg.startswith("host."),
        subject,
        f"contract namespace cannot begin with `hya` or `host` in {point!r}",
    )
    require(
        _is_valid_contract_namespace(namespace),
        subject,
        f"invalid contract namespace in {point!r}",
    )
    require(
        _is_valid_contract_token(operation),
        subject,
        f"invalid contract operation in {point!r}",
    )


def _extract_descriptor_aliases(path, tool_id):
    suffix = path.suffix.lower()
    if suffix not in {".json", ".yaml", ".yml"} or not path.is_file():
        return []
    raw = json.loads(path.read_bytes()) if suffix == ".json" else _load_yaml(path.read_bytes())
    if not isinstance(raw, dict):
        return []
    if "tools" in raw and isinstance(raw["tools"], list):
        entry = next(
            (t for t in raw["tools"] if isinstance(t, dict) and t.get("name") == tool_id),
            None,
        )
    else:
        entry = raw
    if not isinstance(entry, dict):
        return []
    aliases = []
    for item in entry.get("aliases") or []:
        if isinstance(item, str):
            aliases.append(item)
        elif isinstance(item, dict) and isinstance(item.get("name"), str):
            aliases.append(item["name"])
    return aliases


def _agent_id(root, spec):
    if "id" in spec:
        return spec["id"]
    path = root / spec["path"]
    text = path.read_text(encoding="utf-8")
    if text.startswith("---\n") or text.startswith("---\r\n"):
        body = text[4:] if text.startswith("---\n") else text[5:]
        fm_raw = body.split("\n---", 1)[0]
        fm = _load_yaml(fm_raw) or {}
        if isinstance(fm, dict):
            return fm.get("id") or fm.get("name") or path.stem
    return path.stem


def _collect_cli_drivers(cmds, out):
    for cmd in cmds or []:
        driver = cmd.get("driver")
        if driver:
            out.add(driver)
        _collect_cli_drivers(cmd.get("subcommands"), out)


def check_tool_aliases(name, bundle, root=None):
    resources = bundle.get("resources") or {}
    for tool in resources.get("tools") or []:
        tool_id = tool.get("id", "")
        aliases = list(tool.get("aliases") or [])
        if root is not None and tool.get("path"):
            aliases.extend(_extract_descriptor_aliases(root / tool["path"], tool_id))
        for alias in aliases:
            require(
                alias not in PROTECTED_TOOL_ALIASES,
                name,
                f"tool `{tool_id}` cannot alias protected tool `{alias}`",
            )


def required_explicit_mounts(bundle, root=None):
    bid = bundle["identity"]["id"]
    service = bid.split("/", 1)[1] if "/" in bid else bid
    required = set()
    resources = bundle.get("resources") or {}
    for tool in resources.get("tools") or []:
        tid = tool["id"]
        if f"hya.tool/{tid}" not in RESERVED_TOOL_MOUNTS:
            required.add(f"hya.tool/{tid}")
    for hook in resources.get("hooks") or []:
        required.add(f"hya.hook/{hook['id']}")
    for skill in resources.get("skills") or []:
        required.add(f"hya.skill/{skill['id']}")
    for cmd in resources.get("commands") or []:
        required.add(f"hya.command/{cmd['id']}")
    for agent in bundle.get("agents") or []:
        if "id" in agent or root is not None:
            required.add(f"hya.agent/{_agent_id(root or Path('.'), agent)}")
    for schema in bundle.get("schemas") or []:
        required.add(f"hya.uri/{schema['scheme']}")
    drivers = set()
    _collect_cli_drivers(bundle.get("cli"), drivers)
    for driver in drivers:
        required.add(f"hya.driver/{driver}")
    runtime = bundle.get("runtime") or {}
    caps = runtime.get("capabilities") or []
    if (bundle.get("apis") or []) or "apis" in caps:
        required.add(f"hya.api/{service}")
    return required


def check_mounts(name, bundle, runtime, root=None):
    for key in ("required_interfaces", "optional_interfaces"):
        for iface in runtime.get(key, []):
            require(iface.get("interface_id") != 7, name,
                    f"deprecated ExtensionRegistry (interface_id: 7) forbidden in {key}")
    check_tool_aliases(name, bundle, root=root)
    mounts = bundle.get("mounts")
    require(isinstance(mounts, dict), name, "active bundle must declare explicit mounts")
    require(set(mounts) == {"exports"}, name, "mounts declares only exports")
    exports = mounts.get("exports")
    require(isinstance(exports, list), name, "mounts.exports must be a list")
    declared = set()
    for entry in exports:
        require(isinstance(entry, dict), name, "each mounts.exports entry must be a mapping")
        point = entry.get("point")
        validate_mount_point(name, point)
        require(point not in RESERVED_TOOL_MOUNTS, name, f"reserved kernel tool mount {point!r}")
        require(entry.get("topology") in MOUNT_TOPOLOGIES, name,
                f"invalid mount topology {entry.get('topology')!r} on {point!r}")
        require(entry.get("mode") in MOUNT_MODES, name,
                f"invalid mount mode {entry.get('mode')!r} on {point!r}")
        declared.add(point)
    missing = sorted(required_explicit_mounts(bundle, root=root) - declared)
    require(
        not missing,
        name,
        f"explicit mounts.exports missing declared capabilities: {', '.join(missing)}",
    )


def native_authors():
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--format-version=1", "--no-deps", "--locked"]
    )
    authors = set()
    facade = Path(".abi-sdk-v3/crates/hya-bus").resolve()
    for crate in json.loads(metadata)["packages"]:
        path = Path(crate["manifest_path"]).parent
        for dep in crate["dependencies"]:
            if dep["name"] == "hya-bus" and dep["kind"] is None:
                require(dep.get("path") == str(facade), path, "use the prepared hya-bus crate")
                authors.add(path)
            if dep["name"] == "hya-native-v3-wire" and path == Path("crates/hya-bus-transport").resolve():
                continue
            require(dep["name"] not in {"hya-bundle-sdk", "hya-native-v3-wire"},
                    path, f'direct dependency on {dep["name"]}')
    return authors


def check_process(root, runtime):
    require(runtime["mode"] == "process", root, "expected a process entry")
    if runtime["entry"] == "dist/main.mjs":
        # Bun inlines this dependency in the compiled provider.
        entry = root / "src/main.ts"
        adapter = "../../../shared/hya-bus-process/process"
    else:
        entry = root / runtime["entry"]
        adapter = "hya-bus"
        require((root / "hya-bus.ts").read_bytes() ==
                Path("shared/hya-bus-process/process.ts").read_bytes(),
                root, "run bun shared/hya-bus-process/sync.ts")
    source = entry.read_text()
    require(adapter in source and "ProcessBus" in source, entry, "missing process adapter")


def main(dist):
    authors = native_authors()
    expected = {}
    for path in sorted(Path(".").glob("*/*/bundle.yaml")):
        bundle = _load_yaml(path.read_bytes())
        root, identity = path.parent, bundle["identity"]
        name = identity["id"]
        if name == "hya/hashline":
            continue
        require(bundle["schema_version"] == 2 and name not in expected, path, "invalid or duplicate bundle")
        runtime = bundle.get("runtime", {})
        check_mounts(name, bundle, runtime, root=root)
        kind = runtime.get("kind", "static")
        files = [a["path"] for a in bundle.get("assets", [])]
        if kind == "native":
            require(runtime["abi_version"] == 3 and (root / runtime["crate_dir"]).resolve() in authors,
                    name, "native entry must use hya-bus on ABI v3")
        elif kind == "js":
            check_process(root, runtime)
            if runtime["entry"].endswith(".ts"):
                require("hya-bus.ts" in files, name, "missing installed process adapter")
            files.append(runtime["entry"])
        else:
            require(not runtime, name, "unsupported runtime")
        files.extend(r["path"] for group in bundle.get("resources", {}).values() for r in group)
        files.extend(a["prompt"] for a in bundle.get("agents", []) if "prompt" in a)
        if "tui" in bundle:
            files.append(bundle["tui"]["entry"])
        require(runtime or files, name, "empty declarative bundle")
        for file in files:
            require((root / file).is_file(), name, f"missing {file}")
        expected[name] = (kind, identity["version"], str(root))

    actual = {}
    for inventory in sorted(dist.glob("inventory-*.json")):
        for row in json.loads(inventory.read_bytes()):
            name = row["id"]
            require(name not in actual and (dist / row["filename"]).is_file(),
                    name, "duplicate inventory entry or missing archive")
            actual[name] = (row["runtime_kind"], row["version"], row["subdir"])
    require(actual == expected, dist, f"inventory differences {actual.items() ^ expected.items()}")
    counts = Counter(kind for kind, _, _ in expected.values())
    require(not any(dist.glob("hya--hashline-*.hyabundle")), dist, "retired Hashline archive")
    require(counts == {"native": 18, "js": 6, "static": 7}, dist, f"unexpected coverage {counts}")
    print(f"Verified {len(actual)} bundles {dict(counts)}")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
