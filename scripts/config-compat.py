#!/usr/bin/env python3
"""Compares two config schema snapshots (api/config.json) and lists the
changes that break an existing deployment's config.

Usage: scripts/config-compat.py BASE.json HEAD.json
       scripts/config-compat.py --list FILE

Prints every key with its type and default as a flat list when run with
one file (`--list FILE`), which is handy when reading a diff.

Breaking, because a config file or GNK__ variable that worked before
stops working or starts meaning something else:
  - a key removed or renamed (it would be ignored, or refused);
  - a key's type changed;
  - a key's default changed (deployments that leave it unset change behaviour);
  - a new key that is required (no default), so existing configs fail to load;
  - an adapter (a tagged variant, e.g. storage.adapter = "s3") removed.

Adding optional keys or adapters is not breaking. Exits 1 when anything
breaks, 0 otherwise. Uses only the standard library.
"""

import json
import sys

ANY = "any"


def resolve(schema, root):
    """Follows a local `$ref` to its definition."""
    seen = 0
    while isinstance(schema, dict) and "$ref" in schema:
        ref = schema["$ref"]
        if not ref.startswith("#/"):
            raise SystemExit(f"config-compat: can't follow non-local $ref {ref}")
        node = root
        for part in ref[2:].split("/"):
            node = node[part]
        # Keys next to $ref apply on top. An internally tagged variant puts
        # its tag there (`properties.adapter`, `required`), so those merge
        # with the definition's own instead of replacing them.
        extra = {k: v for k, v in schema.items() if k != "$ref"}
        merged = {**node, **extra}
        if "properties" in node and "properties" in extra:
            merged["properties"] = {**node["properties"], **extra["properties"]}
        if "required" in node and "required" in extra:
            merged["required"] = sorted(set(node["required"]) | set(extra["required"]))
        schema = merged
        seen += 1
        if seen > 50:
            raise SystemExit("config-compat: $ref loop")
    return schema


def type_name(schema, root):
    """A short, comparable name for what a key accepts."""
    schema = resolve(schema, root)
    if schema is True or schema == {}:
        return ANY
    if "const" in schema:
        return f"const {json.dumps(schema['const'])}"
    if "enum" in schema:
        return "one of " + "|".join(json.dumps(v) for v in schema["enum"])
    for key in ("anyOf", "oneOf"):
        if key in schema:
            names = sorted({type_name(s, root) for s in schema[key]})
            return " | ".join(names)
    t = schema.get("type", ANY)
    if isinstance(t, list):
        t = " | ".join(sorted(t))
    if t == "array" or "array" in str(t).split(" | "):
        items = schema.get("items")
        if items is not None:
            return f"{t} of ({type_name(items, root)})"
    return str(t)


def nullable(schema, root):
    schema = resolve(schema, root)
    t = schema.get("type")
    if t == "null" or (isinstance(t, list) and "null" in t):
        return True
    for key in ("anyOf", "oneOf"):
        if any(resolve(s, root).get("type") == "null" for s in schema.get(key, [])):
            return True
    return False


def tag_of(variant, root):
    """For a variant of an internally tagged enum: (tag key, tag value)."""
    variant = resolve(variant, root)
    for name, prop in variant.get("properties", {}).items():
        prop = resolve(prop, root)
        if "const" in prop:
            return name, prop["const"]
        if "enum" in prop and len(prop["enum"]) == 1:
            return name, prop["enum"][0]
    return None


def flatten(schema, root, path, out, required=True):
    """Adds every key under `schema` to `out` as path -> facts."""
    schema = resolve(schema, root)
    variants = schema.get("oneOf") or schema.get("anyOf")
    if variants:
        non_null = [v for v in variants if resolve(v, root).get("type") != "null"]
        tagged = [tag_of(v, root) for v in non_null]
        if non_null and all(tagged):
            # A section that picks an adapter: one subtree per adapter.
            for variant, (key, value) in zip(non_null, tagged):
                out[f"{path}[{key}={value}]"] = {"type": "adapter", "required": False, "default": None}
                flatten(variant, root, f"{path}[{key}={value}]", out)
            return
        if len(non_null) == 1:
            flatten(non_null[0], root, path, out, required)
            return
    props = schema.get("properties")
    if props is not None:
        needed = set(schema.get("required", []))
        for name, prop in props.items():
            key = f"{path}.{name}" if path else name
            facts = {
                "type": type_name(prop, root),
                "required": name in needed,
                "default": resolve(prop, root).get("default"),
            }
            out[key] = facts
            child = resolve(prop, root)
            if (
                child.get("properties") is not None
                or child.get("oneOf")
                or child.get("anyOf")
                or isinstance(child.get("additionalProperties"), dict)
            ):
                flatten(child, root, key, out, name in needed)
        return
    extra = schema.get("additionalProperties")
    if isinstance(extra, dict):
        # A map keyed by names the deployment chooses (auth.sign_in_with.<id>).
        flatten(extra, root, f"{path}.*", out)


def keys(path):
    with open(path, encoding="utf-8") as f:
        root = json.load(f)
    out = {}
    flatten(root, root, "", out)
    return out


def main(argv):
    if len(argv) == 3 and argv[1] == "--list":
        for key, facts in sorted(keys(argv[2]).items()):
            default = "" if facts["default"] is None else f" = {json.dumps(facts['default'])}"
            need = " (required)" if facts["required"] else ""
            print(f"{key}: {facts['type']}{default}{need}")
        return 0
    if len(argv) != 3:
        print(__doc__.strip().split("\n\n")[1], file=sys.stderr)
        return 2
    base, head = keys(argv[1]), keys(argv[2])
    problems = []
    for key, old in sorted(base.items()):
        new = head.get(key)
        if new is None:
            what = "adapter" if old["type"] == "adapter" else "key"
            problems.append(f"{key}: {what} removed or renamed")
            continue
        if new["type"] != old["type"]:
            problems.append(f"{key}: type changed from {old['type']} to {new['type']}")
        # A section's default is its keys' defaults; each key is compared on
        # its own, and a new optional key mustn't count as a changed section.
        sections = isinstance(old["default"], dict) and isinstance(new["default"], dict)
        if new["default"] != old["default"] and not sections:
            problems.append(
                f"{key}: default changed from {json.dumps(old['default'])} to {json.dumps(new['default'])}"
            )
        if new["required"] and not old["required"]:
            problems.append(f"{key}: now required")
    for key, new in sorted(head.items()):
        if key not in base and new["required"] and new["default"] is None:
            # Breaking where its section (or adapter) already existed: configs
            # using it now fail to load. A new section's keys bind nobody yet.
            parent = key.rsplit(".", 1)[0] if "." in key else ""
            if parent == "" or parent in base:
                problems.append(f"{key}: new required key with no default")
    for line in problems:
        print(line)
    if not problems:
        print("No breaking changes")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
