"""Publish (register or update) an extension to a marketplace catalog.

Reads an extension directory containing SKILL.md, constructs a CatalogEntry,
and upserts it into the target marketplace.json. Optionally commits and pushes
when the catalog source is a local git repository.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys
from typing import Any

# ── SKILL.md frontmatter parsing ──────────────────────────────────────────────

# A frontmatter fence: a dash-only line starting at column 0.
_FENCE = re.compile(r"-{3,}")
# `key: value` or `key:`. The key ends at the first colon followed by
# whitespace or the end of the line, so `url: https://a:b` keeps its value.
_KEY_VALUE = re.compile(r"(?P<key>.+?):(?:[ \t]+(?P<value>.*))?")
# What may follow a quoted key: the colon, then the value if there is one.
_AFTER_QUOTED_KEY = re.compile(r"[ \t]*:(?:[ \t]+(?P<value>.*))?")
# Supported block scalar headers: (literal, clip). Clip chomping (no `-`)
# ends the text with one newline; `-` strips it.
_BLOCK_SCALAR_HEADERS = {">-": (False, False), ">": (False, True), "|-": (True, False), "|": (True, True)}
# Value prefixes for YAML outside the supported subset: flow mappings,
# anchors, aliases and tags.
_UNSUPPORTED_VALUE_START = ("{", "&", "*", "!")


def _parse_skill_md(path: Path) -> dict[str, Any]:
    """Parse YAML frontmatter from a SKILL.md file.

    Returns a dict with the frontmatter contents. Raises FileNotFoundError when
    the file is missing, and ValueError when the frontmatter is absent, not
    closed, or uses YAML that ``_parse_simple_yaml`` cannot represent.
    """
    if not path.is_file():
        raise FileNotFoundError(f"SKILL.md not found at {path}")

    # utf-8-sig drops a leading BOM, which would otherwise hide the opening ---.
    lines = path.read_text(encoding="utf-8-sig").splitlines()
    if not lines or lines[0].rstrip() != "---":
        raise ValueError(f"SKILL.md at {path} has no YAML frontmatter (missing opening ---)")

    # Dashes inside a value (`description: alpha---beta`) or on an indented
    # line are content, not the closing fence.
    end = next((i for i in range(1, len(lines)) if _FENCE.fullmatch(lines[i].rstrip())), None)
    if end is None:
        raise ValueError(f"SKILL.md at {path} has unclosed YAML frontmatter")

    # A minimal parser instead of a yaml dependency. Its errors count lines
    # from the top of the file, where the opening --- is line 1.
    try:
        return _parse_simple_yaml("\n".join(lines[1:end]), first_line=2)
    except ValueError as exc:
        raise ValueError(f"SKILL.md at {path} has invalid YAML frontmatter: {exc}") from exc


def _parse_simple_yaml(text: str, first_line: int = 1) -> dict[str, Any]:
    """Parse the YAML subset SKILL.md frontmatter uses; every scalar is a string.

    Supported:
    - ``key: value`` scalars, plain or quoted, with trailing ``# comments``
    - flow sequences on one line (``key: [a, "b, c"]``) and the empty mapping ``{}``
    - block sequences (``- item``), indented under their key or at the key's
      own indent; an item is a scalar or a mapping (``- kind: node``)
    - nested mappings indented with spaces or tabs (a tab counts as two columns)
    - quoted keys (``"a: b": c``)
    - ``|``, ``|-``, ``>`` and ``>-`` block scalars, including blank and
      more-indented lines
    - full-line ``#`` comments

    Anything else (``|+``/``>+`` and indentation indicators, non-empty flow
    mappings, anchors, aliases and tags, nested lists, values continued on the
    next line, inconsistent indentation) raises ValueError naming the line,
    counted from ``first_line``, instead of landing a different value in the
    catalog.
    """
    result: dict[str, Any] = {}
    # Open containers, innermost last: [indent of their entries, path, is a
    # list, the whitespace their lines start with (None until the first one)].
    frames: list[list[Any]] = []
    # A `key:` with nothing after it; its next line decides mapping or list.
    pending: tuple[int, list[str | int]] | None = None
    # The open block scalar: its key's indent and path, its header's style
    # (literal, clip), then its lines as (line number, indent, line). A
    # whitespace-only line has indent None: whether its spaces are text is
    # known only once the text's indentation is.
    block_indent = 0
    block_path: list[str | int] | None = None
    block_style = (False, False)
    block_lines: list[tuple[int, int | None, str]] = []

    for lineno, line in enumerate(text.splitlines(), start=first_line):
        # Only spaces and tabs are YAML whitespace: a no-break space or an
        # ideographic space is text, in keys and values alike.
        stripped = line.strip(" \t")
        indent = _measure_indent(line)
        where = f"line {lineno}"

        if block_path is not None:
            if not stripped:
                block_lines.append((lineno, None, line))
                continue
            text_indent = next((entry[1] for entry in block_lines if entry[1] is not None), None)
            if text_indent is None:
                # Before any text, YAML takes the deepest blank line as the indentation.
                text_indent = (
                    max((len(entry[2]) for entry in block_lines if not entry[2].strip(" ")), default=0) or None
                )
            # A comment indented less than the text ends the block scalar; any
            # other line indented more than its key belongs to it.
            ends_with_comment = text_indent is not None and indent < text_indent and stripped.startswith("#")
            if indent > block_indent and not ends_with_comment:
                block_lines.append((lineno, indent, line))
                continue
            _set_nested(result, block_path, _join_block_scalar(block_lines, *block_style))
            block_path = None

        if not stripped or stripped.startswith("#"):
            continue

        is_item = stripped == "-" or stripped.startswith(("- ", "-\t"))
        lead = line[: len(line) - len(line.lstrip(" \t"))]
        if pending is not None:
            owner_indent, owner = pending
            pending = None
            if is_item and indent >= owner_indent:
                frames.append([indent, owner, True, lead])
                _set_nested(result, owner, [])
            elif not is_item and indent > owner_indent:
                frames.append([indent, owner, False, lead])
            # Otherwise the key has no value and stays absent.

        if not frames:
            if is_item:
                raise ValueError(f"{where}: list item {stripped!r} does not belong to a key")
            frames.append([indent, [], False, lead])
        # Close the containers this line dedents out of. A list also ends at
        # the first non-item line at its own indent (`tags:` / `- a` / `name:`).
        while len(frames) > 1 and (
            indent < frames[-1][0] or (frames[-1][2] and not is_item and indent == frames[-1][0])
        ):
            frames.pop()
        top_indent, top_path, top_is_list, top_lead = frames[-1]
        # A tab counts as two columns, so lines of one block must also agree
        # on their tabs and spaces; otherwise the nesting is only a guess.
        if indent == top_indent and top_lead is not None and lead != top_lead:
            raise ValueError(f"{where}: indentation mixes tabs and spaces differently from the lines above it")
        if top_lead is None:
            frames[-1][3] = lead

        if is_item:
            if not top_is_list or indent != top_indent:
                raise ValueError(f"{where}: list item {stripped!r} does not belong to a key")
            items = _get_nested(result, top_path)
            rest = stripped[1:]
            body = rest.strip(" \t")
            if body[:1] == "[" or body == "-" or body.startswith(("- ", "-\t")):
                raise ValueError(f"{where}: nested lists are not supported: {body!r}")
            # Split `key: value` first, as for any key, so a `#` inside the
            # quoted value is not taken for a comment. A ` #` before the
            # colon starts a comment, so the item is a scalar.
            entry = None if body[:1] in ("#", *_UNSUPPORTED_VALUE_START) else _match_key(body, where)
            if entry is not None and body[:1] not in ("'", '"') and _strip_comment(entry[0]) != entry[0]:
                entry = None
            if entry is None:
                scalar = _strip_comment(body)
                if scalar[:1] in ("|", ">"):
                    raise ValueError(f"{where}: block scalars in list items are not supported: {scalar!r}")
                items.append(_parse_scalar(scalar, where) if scalar else "")
                continue
            # `- key: value` starts a mapping item; its keys line up after the dash.
            items.append({})
            indent = indent + 1 + _measure_indent(rest)
            frames.append([indent, [*top_path, len(items) - 1], False, None])
            top_path = frames[-1][1]
            stripped = body
        elif top_is_list or indent != top_indent:
            raise ValueError(
                f"{where}: unexpected indentation in {stripped!r} "
                "(a value that continues on the next line needs a block scalar: 'key: |' or 'key: >-')"
            )

        if stripped.startswith(_UNSUPPORTED_VALUE_START):
            raise ValueError(f"{where}: {stripped!r} is not supported (flow mappings, anchors, aliases and tags)")
        entry = _match_key(stripped, where)
        if entry is None:
            if stripped[0] not in ("'", '"'):
                raise ValueError(f"{where}: expected 'key: value', got {stripped!r}")
            if _closing_quote(stripped, 0) < 0:
                raise ValueError(f"{where}: unterminated quoted key in {stripped!r}")
            raise ValueError(f"{where}: expected ':' after the quoted key in {stripped!r}")
        path = [*top_path, entry[0]]
        value = _strip_comment(entry[1] or "")
        if not value:
            # A repeated key replaces the earlier value, as in YAML, instead of
            # merging a new block into it.
            _discard_nested(result, path)
            pending = (indent, path)
        elif value in _BLOCK_SCALAR_HEADERS:
            block_indent, block_path, block_lines = indent, path, []
            block_style = _BLOCK_SCALAR_HEADERS[value]
        elif value == "{}":
            _set_nested(result, path, {})
        elif value.startswith("["):
            if not value.endswith("]"):
                raise ValueError(f"{where}: a flow sequence must close on the same line: {value!r}")
            try:
                _set_nested(result, path, _parse_flow_sequence(value[1:-1]))
            except ValueError as exc:
                raise ValueError(f"{where}: {exc}") from exc
        else:
            _set_nested(result, path, _parse_scalar(value, where))

    if block_path is not None:
        _set_nested(result, block_path, _join_block_scalar(block_lines, *block_style))
    return result


def _match_key(text: str, where: str) -> tuple[str, str | None] | None:
    """Split ``key: value`` or ``key:`` into the key and the raw value.

    Returns None when ``text`` is not a mapping entry. A quoted key may hold
    colons and escapes (``"a: b": c``).
    """
    if text[:1] in ("'", '"'):
        end = _closing_quote(text, 0)
        after = _AFTER_QUOTED_KEY.fullmatch(text, end + 1) if end >= 0 else None
        if after is None:
            return None
        try:
            return _unquote(text[: end + 1]), after["value"]
        except ValueError as exc:
            raise ValueError(f"{where}: {exc}") from exc
    match = _KEY_VALUE.fullmatch(text)
    if match is None:
        return None
    return match["key"].strip(" \t"), match["value"]


def _measure_indent(line: str) -> int:
    """Measure a line's indent in columns; a tab counts as one two-space level."""
    indent = 0
    for ch in line:
        if ch == " ":
            indent += 1
        elif ch == "\t":
            indent += 2
        else:
            break
    return indent


def _join_block_scalar(lines: list[tuple[int, int | None, str]], literal: bool, clip: bool) -> str:
    """Join the lines of a block scalar the way YAML does.

    Every text line must start with the whitespace of the first text line; the
    rest of the line is kept as written, tabs included. A whitespace-only line
    is blank when it is a prefix of that whitespace or spaces no deeper than
    it. After the first text line, whitespace past the indent is text.
    Literal (``|``) text keeps every line break. Folded (``>``) text joins
    adjacent lines with a space,
    and each blank line between them becomes a newline instead; a line that
    starts with more whitespace keeps the line breaks around it. Trailing
    blank lines are dropped, and with clip chomping (no ``-``) the text then
    ends with one newline.
    """
    first = next((entry for entry in lines if entry[1] is not None), None)
    lead = first[2][: len(first[2]) - len(first[2].lstrip(" \t"))] if first else ""
    # YAML indents with spaces only, so a tab after the first line's spaces is
    # text, not indentation. Guessing either way changes the text silently.
    if " \t" in lead:
        raise ValueError(
            f"line {first[0]}: this block scalar line is indented with spaces followed by a tab: "
            f"{first[2].strip()!r}; indent with spaces only"
        )
    text = ""
    breaks = 0
    previous_spaced: bool | None = None
    for lineno, indent, line in lines:
        if indent is None:
            if previous_spaced is None and " \t" in line:
                # Before the text, YAML reads this tab as text, not indentation.
                raise ValueError(
                    f"line {lineno}: this block scalar line is indented with spaces followed by a tab; "
                    "indent with spaces only"
                )
            # Blank: a prefix of the indentation, or spaces no deeper than it
            # (a tab-indented block may hold a shorter all-space line).
            if first is None or lead.startswith(line) or (not line.strip(" ") and len(line) <= first[1]):
                breaks += 1
                continue
            if not line.startswith(lead):
                raise ValueError(
                    f"line {lineno}: this block scalar line mixes tabs and spaces differently from its first line"
                )
            extra = line[len(lead) :]
            if previous_spaced is None:
                if not extra.strip(" "):
                    # YAML would take this line's depth as the indentation, and
                    # the text below it is indented less.
                    raise ValueError(
                        f"line {lineno}: this whitespace-only line is indented more than the text below it"
                    )
                breaks += 1
                continue
            content, spaced = extra, True
        elif not line.startswith(lead):
            if indent < first[1]:
                problem = "is less indented than its first line"
            else:
                problem = "mixes tabs and spaces differently from its first line"
            raise ValueError(f"line {lineno}: this block scalar line {problem}: {line.strip()!r}")
        else:
            content = line[len(lead) :]
            spaced = content[:1] in (" ", "\t")
        if previous_spaced is None:
            text = "\n" * breaks + content
        elif literal or spaced or previous_spaced:
            text += "\n" * (breaks + 1) + content
        else:
            text += ("\n" * breaks or " ") + content
        breaks = 0
        previous_spaced = spaced
    if clip and previous_spaced is not None:
        text += "\n"
    return text


def _closing_quote(text: str, start: int) -> int:
    """Index of the quote closing the one at ``start``, or -1 when unterminated.

    Single-quoted text escapes a quote by doubling it; double-quoted text uses
    a backslash.
    """
    quote = text[start]
    i = start + 1
    while i < len(text):
        if quote == '"' and text[i] == "\\":
            i += 2
            continue
        if text[i] == quote:
            if quote == "'" and text[i + 1 : i + 2] == "'":
                i += 2
                continue
            return i
        i += 1
    return -1


def _strip_comment(value: str) -> str:
    """Drop a trailing ``# comment`` (a ``#`` after whitespace) from a value.

    Quoted text is skipped. A quote opens at the start of the value or, inside
    a flow sequence, at the start of an item.
    """
    flow = value.startswith("[")
    token_start = True
    i = 0
    while i < len(value):
        ch = value[i]
        if token_start and ch in ("'", '"'):
            end = _closing_quote(value, i)
            if end < 0:
                return value
            i = end
            token_start = False
        elif ch == "#" and (i == 0 or value[i - 1] in " \t"):
            return value[:i].rstrip(" \t")
        elif ch not in " \t":
            token_start = flow and ch in "[,"
        i += 1
    return value


def _unquote(token: str) -> str:
    """Return the text of a complete quoted scalar, escapes resolved."""
    inner = token[1:-1]
    if token[0] == "'":
        return inner.replace("''", "'")
    if "\\" not in inner:
        return inner
    try:
        # JSON escapes cover the ones a SKILL.md needs (\" \\ \n \t \uXXXX).
        text = json.loads(f'"{inner}"', strict=False)
        # A lone surrogate (`\ud83d`) decodes but cannot be written back out.
        text.encode("utf-8")
    except (json.JSONDecodeError, UnicodeEncodeError):
        raise ValueError(f"unsupported escape sequence in {token!r}") from None
    return text


def _parse_scalar(value: str, where: str) -> str:
    """Return a scalar value (its trailing comment already removed)."""
    if value[0] in ("'", '"'):
        end = _closing_quote(value, 0)
        if end < 0:
            raise ValueError(f"{where}: unterminated quoted value {value!r}")
        if end != len(value) - 1:
            raise ValueError(f"{where}: unexpected text after the quoted value {value!r}")
        try:
            return _unquote(value)
        except ValueError as exc:
            raise ValueError(f"{where}: {exc}") from exc
    if value[0] in ("|", ">"):
        raise ValueError(
            f"{where}: block scalar header {value!r} is not supported here; "
            "write 'key: |', 'key: |-', 'key: >' or 'key: >-'"
        )
    if value.startswith(_UNSUPPORTED_VALUE_START):
        raise ValueError(f"{where}: {value!r} is not supported (flow mappings, anchors, aliases and tags)")
    return value


def _get_nested(d: Any, path: list[str | int]) -> Any:
    """Return the value at a nested path of mapping keys and list indexes."""
    for key in path:
        d = d[key]
    return d


def _discard_nested(d: dict[str, Any], path: list[str | int]) -> None:
    """Remove the value at a nested path, if there is one."""
    node: Any = d
    for key in path[:-1]:
        node = node[key] if isinstance(key, int) else node.get(key)
        if not isinstance(node, (dict, list)):
            return
    if isinstance(node, dict):
        node.pop(path[-1], None)


def _set_nested(d: dict[str, Any], path: list[str | int], value: Any) -> None:
    """Set a value at a nested path, creating intermediate dicts.

    An intermediate key that holds a scalar or a list is replaced, as a later
    duplicate key would replace it in YAML. List indexes in ``path`` address
    mapping items that already exist.
    """
    node: Any = d
    for key, next_key in zip(path, path[1:]):
        if isinstance(key, int):
            node = node[key]
            continue
        child = node.get(key)
        if not isinstance(child, list if isinstance(next_key, int) else dict):
            child = node[key] = {}
        node = child
    node[path[-1]] = value


def _parse_flow_sequence(inner: str) -> list[str]:
    """Parse the inside of a one-line flow sequence like 'a, b, "c d"'.

    Quoted items keep their text exactly; plain items are trimmed and empty
    ones skipped. An unterminated quote or a nested collection raises instead
    of swallowing the rest of the line.
    """
    items: list[str] = []
    i = 0
    while i < len(inner):
        while i < len(inner) and inner[i] in " \t":
            i += 1
        if i == len(inner):
            break
        if inner[i] in ('"', "'"):
            end = _closing_quote(inner, i)
            if end < 0:
                raise ValueError(f"unterminated quoted item in flow sequence: [{inner}]")
            items.append(_unquote(inner[i : end + 1]))
            rest = inner[end + 1 :].lstrip(" \t")
            if rest and rest[0] != ",":
                raise ValueError(f"unexpected text after a quoted item in flow sequence: [{inner}]")
            i = len(inner) - len(rest) + 1
            continue
        comma = inner.find(",", i)
        comma = len(inner) if comma < 0 else comma
        item = inner[i:comma].strip(" \t")
        if any(ch in item for ch in "[]{}") or _KEY_VALUE.fullmatch(item):
            raise ValueError(f"nested collections in a flow sequence are not supported: [{inner}]")
        if item.startswith(("&", "*", "!")):
            raise ValueError(f"anchors, aliases and tags are not supported in a flow sequence: [{inner}]")
        if item:
            items.append(item)
        i = comma + 1
    return items


def _text_field(value: Any, field: str, single_line: bool = False) -> str | None:
    """Return a frontmatter field that must be a single string.

    ``single_line`` fields (name, version, maintainer) reject line breaks, such
    as the one a ``|`` or ``>`` block scalar ends with: the catalog matches
    entries by name.
    """
    if value is None or (isinstance(value, str) and not (single_line and "\n" in value)):
        return value
    if isinstance(value, str):
        raise ValueError(f"SKILL.md field '{field}' must be a single line")
    raise ValueError(f"SKILL.md field '{field}' must be a single value, not {type(value).__name__}")


def _identifier_field(value: str | None, field: str) -> str | None:
    """Reject an identifier (name, version, DCC name) with whitespace at either end.

    The frontmatter keeps the whitespace YAML keeps, such as a trailing
    no-break or ideographic space, or any space inside quotes. The catalog
    matches these values exactly, so ``export-tools`` followed by a no-break
    space would be added beside ``export-tools`` instead of updating it.
    """
    if value and value != value.strip():
        raise ValueError(f"SKILL.md field '{field}' has whitespace at the start or end: {value!r}")
    return value


def _text_list_field(value: Any, field: str, allow_spaces: bool = True) -> list[str]:
    """Return a frontmatter field written as a list or a comma-separated string.

    Items are trimmed, and empty or repeated ones dropped: the catalog requires
    unique items, and an empty DCC name would fail every install of the entry.
    An item that spans several lines (a block scalar under the field) is
    rejected, and so is one with spaces unless ``allow_spaces``: a DCC name
    has none, while a tag such as ``low poly`` may. DCC names are trimmed of
    spaces and tabs only, so other whitespace at either end is reported.
    """
    if isinstance(value, str):
        items = value.split(",")
    elif isinstance(value, list) and all(isinstance(item, str) for item in value):
        items = value
    else:
        raise ValueError(f"SKILL.md field '{field}' must be a list of strings or a comma-separated string")
    trim = None if allow_spaces else " \t"
    cleaned = list(dict.fromkeys(item.strip(trim) for item in items if item.strip(trim)))
    for item in cleaned:
        if "\n" in item:
            raise ValueError(f"SKILL.md field '{field}' has an entry that spans several lines: {item!r}")
        if not allow_spaces:
            _identifier_field(item, field)
            if any(ch.isspace() for ch in item):
                raise ValueError(f"SKILL.md field '{field}' has an entry that contains spaces: {item!r}")
    return cleaned


def _mapping_field(value: Any, field: str) -> dict[str, Any]:
    """Return a frontmatter field that must be a mapping (absent counts as empty)."""
    if value is None:
        return {}
    if isinstance(value, dict):
        return value
    raise ValueError(f"SKILL.md field '{field}' must be a mapping, not {type(value).__name__}")


# ── CatalogEntry building ─────────────────────────────────────────────────────


def _build_catalog_entry(
    skill_md: dict[str, Any],
    install_url: str,
    install_type: str,
    install_ref: str | None,
    sha256: str | None,
    version: str | None,
    maintainer: str | None,
    icon: str | None,
    tags: list[str],
    min_core_version: str | None,
    extension_url: str | None,
) -> dict[str, Any]:
    """Build a CatalogEntry dict from SKILL.md metadata and CLI inputs."""
    if install_type == "git" and not re.fullmatch(r"[0-9a-fA-F]{40}", install_ref or ""):
        raise ValueError("git installs require a full 40-character commit object ID")
    if install_type == "zip" and not re.fullmatch(r"(?:sha256:)?[0-9a-fA-F]{64}", sha256 or ""):
        raise ValueError("zip installs require exactly 64 hexadecimal SHA-256 digits")
    metadata = _mapping_field(skill_md.get("metadata"), "metadata")
    meshy_dcc_meta = _mapping_field(metadata.get("meshy-dcc"), "metadata.meshy-dcc")

    # Name from SKILL.md frontmatter
    name = _identifier_field(_text_field(skill_md.get("name"), "name", single_line=True), "name")
    if not name:
        raise ValueError("SKILL.md frontmatter is missing required 'name' field")

    # Description from SKILL.md
    description = _text_field(skill_md.get("description"), "description") or ""

    # DCC targets from metadata.meshy-dcc.dcc
    dcc_raw = meshy_dcc_meta.get("dcc", "python")
    dcc_targets = (
        ["python"] if dcc_raw is None else _text_list_field(dcc_raw, "metadata.meshy-dcc.dcc", allow_spaces=False)
    )

    # Version: CLI override > metadata > None
    version_field = "metadata.meshy-dcc.version"
    entry_version = version or _identifier_field(
        _text_field(meshy_dcc_meta.get("version"), version_field, single_line=True), version_field
    )

    # Tags: merge metadata tags + CLI tags
    meta_tags_raw = meshy_dcc_meta.get("tags")
    meta_tags = [] if meta_tags_raw is None else _text_list_field(meta_tags_raw, "metadata.meshy-dcc.tags")
    merged_tags = list(dict.fromkeys(meta_tags + tags))  # dedupe, preserve order

    # Maintainer: CLI > metadata
    entry_maintainer = maintainer or _text_field(
        meshy_dcc_meta.get("maintainer"), "metadata.meshy-dcc.maintainer", single_line=True
    )

    entry: dict[str, Any] = {
        "name": name,
        "description": description,
        "dcc": dcc_targets,
        "install": {
            "type": install_type,
            "url": install_url,
        },
    }

    if install_ref:
        entry["install"]["ref"] = install_ref
    if sha256:
        entry["install"]["sha256"] = sha256

    if entry_version:
        entry["version"] = entry_version

    if entry_maintainer:
        entry["maintainer"] = entry_maintainer

    if icon:
        entry["icon"] = icon

    if min_core_version:
        entry["min_core_version"] = min_core_version

    if extension_url:
        entry["url"] = extension_url

    if merged_tags:
        entry["tags"] = merged_tags

    return entry


# ── marketplace.json I/O ──────────────────────────────────────────────────────


def _load_marketplace_json(path: Path) -> dict[str, Any]:
    """Load a marketplace.json file or return a default template."""
    if path.is_file():
        text = path.read_text(encoding="utf-8")
        return json.loads(text)
    return {"version": "1", "entries": []}


def _save_marketplace_json(path: Path, catalog: dict[str, Any]) -> None:
    """Write a marketplace.json file with standardised formatting."""
    path.parent.mkdir(parents=True, exist_ok=True)
    text = json.dumps(catalog, indent=2, ensure_ascii=False) + "\n"
    path.write_text(text, encoding="utf-8")


def _upsert_entry(catalog: dict[str, Any], entry: dict[str, Any]) -> tuple[dict[str, Any], bool]:
    """Insert or update an entry in the catalog by name.

    Returns (catalog, was_updated) — was_updated is True when an
    existing entry was replaced, False when a new entry was appended.
    """
    entries: list[dict[str, Any]] = catalog.setdefault("entries", [])
    name = entry["name"]

    for i, existing in enumerate(entries):
        if existing.get("name") == name:
            entries[i] = entry
            return catalog, True

    entries.append(entry)
    return catalog, False


# ── marketplace source resolution ─────────────────────────────────────────────


def _resolve_marketplace_path(raw: str) -> Path:
    """Resolve a marketplace source string to a local file Path.

    Handles:
    - GitHub slug "owner/repo" → constructs raw.githubusercontent.com URL,
      but since we can't write to a URL, returns the local representation.
      For local operations users should pass a local path.
    - Full URL → not writable locally, returns a temp note path
    - Local path → resolves to the marketplace.json file
    """
    trimmed = raw.strip()

    # GitHub slug like "owner/repo" or "meshy-dev/marketplace"
    if _looks_like_github_slug(trimmed):
        # For local write operations, the user should provide a local path.
        # We return a path relative to cwd as a sensible default.
        raise ValueError(
            f"'{trimmed}' looks like a GitHub slug. For publish operations "
            f"please provide a local path to the marketplace.json file or "
            f"the git repository directory containing it."
        )

    # URL
    if trimmed.startswith("http://") or trimmed.startswith("https://"):
        raise ValueError(
            f"'{trimmed}' is a URL. Cannot write marketplace.json to a remote "
            f"URL. Please provide a local path to the marketplace catalog file "
            f"or the git repository directory."
        )

    # Local path
    path = Path(trimmed).resolve()

    # If it's a directory, look for marketplace.json inside
    if path.is_dir():
        return path / "marketplace.json"

    # If it's a file path ending in .json, use as-is
    if path.suffix == ".json":
        return path

    # Otherwise, treat the parent as the directory
    return path / "marketplace.json"


def _looks_like_github_slug(value: str) -> bool:
    """Check if a string looks like 'owner/repo'."""
    if "/" not in value:
        return False
    parts = value.split("/")
    if len(parts) != 2:
        return False
    owner, repo = parts
    return bool(owner and repo and not value.startswith("http") and "\\" not in value and "." not in owner)


# ── Git helpers ───────────────────────────────────────────────────────────────


def _is_git_repo(path: Path) -> bool:
    """Check if a directory is inside a git working tree."""
    try:
        result = subprocess.run(
            ["git", "-C", str(path.parent), "rev-parse", "--git-dir"],
            capture_output=True,
            text=True,
            timeout=10,
        )
        return result.returncode == 0
    except (FileNotFoundError, subprocess.TimeoutExpired, OSError):
        return False


def _git_commit_and_push(
    repo_dir: Path,
    marketplace_rel_path: str,
    entry_name: str,
    was_updated: bool,
) -> dict[str, Any]:
    """Stage marketplace.json, commit, and push to origin.

    Returns a dict with git operation results.
    """
    action = "Update" if was_updated else "Add"
    message = f"{action} marketplace entry: {entry_name}"

    try:
        # Stage the file
        subprocess.run(
            ["git", "-C", str(repo_dir), "add", marketplace_rel_path],
            check=True,
            capture_output=True,
            text=True,
            timeout=30,
        )

        # Commit
        commit_result = subprocess.run(
            ["git", "-C", str(repo_dir), "commit", "-m", message],
            capture_output=True,
            text=True,
            timeout=30,
        )

        if commit_result.returncode != 0:
            # If nothing to commit, that's fine (file may not have changed)
            if "nothing to commit" in commit_result.stdout or "nothing to commit" in commit_result.stderr:
                return {
                    "committed": False,
                    "reason": "no changes to commit",
                }
            raise subprocess.CalledProcessError(
                commit_result.returncode,
                commit_result.args,
                commit_result.stdout,
                commit_result.stderr,
            )

        # Push
        push_result = subprocess.run(
            ["git", "-C", str(repo_dir), "push", "origin"],
            capture_output=True,
            text=True,
            timeout=60,
        )

        if push_result.returncode != 0:
            raise subprocess.CalledProcessError(
                push_result.returncode,
                push_result.args,
                push_result.stdout,
                push_result.stderr,
            )

        return {
            "committed": True,
            "message": message,
            "push_success": True,
            "stdout": push_result.stdout.strip(),
        }

    except subprocess.CalledProcessError as e:
        return {
            "committed": False,
            "error": f"git command failed: {e}",
            "stderr": e.stderr.strip() if e.stderr else "",
            "stdout": e.stdout.strip() if e.stdout else "",
        }


# ── Main ──────────────────────────────────────────────────────────────────────


def main() -> None:
    """Publish an extension to a marketplace catalog."""
    parser = argparse.ArgumentParser(description="Publish (register/update) an extension to a marketplace catalog.")
    parser.add_argument("--extension_dir", required=True, help="Path to the extension directory containing SKILL.md")
    parser.add_argument(
        "--marketplace_source",
        default="meshy-dev/marketplace",
        help="Marketplace catalog source (local path, or directory)",
    )
    parser.add_argument("--install_url", required=True, help="Install source URL for the CatalogEntry")
    parser.add_argument("--install_type", default="git", choices=["git", "path", "zip"], help="Install source type")
    parser.add_argument(
        "--install_ref",
        default=None,
        help="Full 40-character commit object ID for git-type installs",
    )
    parser.add_argument(
        "--sha256",
        default=None,
        help="Required 64-hex SHA-256 for zip-type installs",
    )
    parser.add_argument("--version", default=None, help="Semantic version (overrides SKILL.md metadata if set)")
    parser.add_argument("--maintainer", default=None, help="Extension maintainer name")
    parser.add_argument("--icon", default=None, help="Icon path or URL for the CatalogEntry")
    parser.add_argument("--tags", nargs="*", default=[], help="Additional tags to add to the CatalogEntry")
    parser.add_argument("--min_core_version", default=None, help="Minimum meshy-dcc-core version required")
    parser.add_argument("--extension_url", default=None, help="Canonical URL for the extension (homepage, docs, etc.)")
    parser.add_argument(
        "--commit",
        action="store_true",
        default=False,
        help="Commit and push the updated marketplace.json (git repos only)",
    )
    args = parser.parse_args()

    try:
        # 1. Resolve and validate extension directory
        ext_dir = Path(args.extension_dir).resolve()
        if not ext_dir.is_dir():
            result = {
                "success": False,
                "message": f"Extension directory not found: {ext_dir}",
            }
            print(json.dumps(result))
            sys.exit(1)

        # 2. Parse SKILL.md
        skill_md_path = ext_dir / "SKILL.md"
        try:
            skill_md = _parse_skill_md(skill_md_path)
        except (FileNotFoundError, ValueError) as e:
            result = {
                "success": False,
                "message": str(e),
            }
            print(json.dumps(result))
            sys.exit(1)

        # 3. Build CatalogEntry
        entry = _build_catalog_entry(
            skill_md=skill_md,
            install_url=args.install_url,
            install_type=args.install_type,
            install_ref=args.install_ref,
            sha256=args.sha256,
            version=args.version,
            maintainer=args.maintainer,
            icon=args.icon,
            tags=args.tags,
            min_core_version=args.min_core_version,
            extension_url=args.extension_url,
        )

        # 4. Resolve marketplace.json path
        try:
            mp_path = _resolve_marketplace_path(args.marketplace_source)
        except ValueError as e:
            result = {
                "success": False,
                "message": str(e),
            }
            print(json.dumps(result))
            sys.exit(1)

        # 5. Load, upsert, save
        catalog = _load_marketplace_json(mp_path)
        catalog, was_updated = _upsert_entry(catalog, entry)
        _save_marketplace_json(mp_path, catalog)

        entry_name = entry["name"]

        # 6. Optional git commit+push
        git_result = None
        commit_error = None
        if args.commit:
            repo_dir = mp_path.parent
            if _is_git_repo(mp_path):
                # Determine relative path for git add
                try:
                    rel_path = str(mp_path.relative_to(repo_dir)).replace("\\", "/")
                except ValueError:
                    rel_path = mp_path.name

                git_result = _git_commit_and_push(repo_dir, rel_path, entry_name, was_updated)
                if git_result.get("error"):
                    commit_error = git_result["error"]
            else:
                commit_error = f"Marketplace source directory {repo_dir} is not a git repository. Skipping commit."

        # 7. Build result
        action = "updated" if was_updated else "created"
        message = f"Successfully {action} marketplace entry: {entry_name}"

        context: dict[str, Any] = {
            "entry": entry,
            "marketplace_path": str(mp_path),
            "action": action,
            "was_updated": was_updated,
            "total_entries": len(catalog["entries"]),
        }

        if git_result:
            context["git"] = git_result

        if commit_error:
            context["commit_error"] = commit_error

        result = {
            "success": True,
            "message": message,
            "context": context,
        }
        print(json.dumps(result, ensure_ascii=False))

    except Exception as e:
        result = {
            "success": False,
            "message": f"Unexpected error: {e}",
        }
        print(json.dumps(result))
        sys.exit(1)


if __name__ == "__main__":
    main()
