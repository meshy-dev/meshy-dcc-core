"""P0 coverage for the hand-rolled SKILL.md frontmatter parser.

``_parse_simple_yaml`` and its helpers (``_set_nested``, ``_parse_flow_sequence``)
live in ``skills/marketplace-publish-extension/scripts/publish.py`` and parse the
frontmatter of every extension that gets published. One mis-parsed character
silently lands a wrong description, tag list, or DCC list in ``marketplace.json``
and no downstream step asserts otherwise.

Expected values match what a YAML loader returns for the same text, with every
scalar kept as a string. Input the parser cannot represent faithfully raises
``ValueError`` naming the line instead of producing a different value.
"""

from __future__ import annotations

import importlib.util
from pathlib import Path

import pytest

from conftest import REPO_ROOT

_SCRIPT = REPO_ROOT / "skills" / "marketplace-publish-extension" / "scripts" / "publish.py"
_SPEC = importlib.util.spec_from_file_location("marketplace_publish_frontmatter_yaml", _SCRIPT)
assert _SPEC is not None and _SPEC.loader is not None
_PUBLISH = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(_PUBLISH)

_parse_simple_yaml = _PUBLISH._parse_simple_yaml
_parse_flow_sequence = _PUBLISH._parse_flow_sequence
_set_nested = _PUBLISH._set_nested


# 1. Plain `key: value` scalars


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        pytest.param("name: maya-tools\n", {"name": "maya-tools"}, id="single-scalar"),
        pytest.param(
            "name: maya-tools\nversion: 1.2.3\nlicense: MIT-0\n",
            {"name": "maya-tools", "version": "1.2.3", "license": "MIT-0"},
            id="multiple-scalars",
        ),
        pytest.param('name: "quoted name"\n', {"name": "quoted name"}, id="double-quoted-value"),
        pytest.param("name: 'quoted name'\n", {"name": "quoted name"}, id="single-quoted-value"),
        pytest.param(
            'compatibility: "Python 3.7+, meshy-dcc-core 0.17+"\n',
            {"compatibility": "Python 3.7+, meshy-dcc-core 0.17+"},
            id="quoted-value-with-punctuation",
        ),
        pytest.param(
            'version: "0.1.0"\n',
            {"version": "0.1.0"},
            id="quoted-version-stays-a-string",
        ),
        pytest.param(
            "allowed-tools: Bash Read Write Edit\n",
            {"allowed-tools": "Bash Read Write Edit"},
            id="space-separated-value-kept-verbatim",
        ),
        pytest.param("meshy-dcc: yes\n", {"meshy-dcc": "yes"}, id="dashed-key"),
        pytest.param("name: a\nname: b\n", {"name": "b"}, id="duplicate-key-last-wins"),
        pytest.param("name: a\nname:\n", {}, id="duplicate-key-without-value-clears-it"),
        pytest.param(
            "metadata:\n  meshy-dcc:\n    dcc: maya\nmetadata:\n  other: x\n",
            {"metadata": {"other": "x"}},
            id="duplicate-block-key-replaces-the-block",
        ),
        pytest.param("name: x  # trailing comment\n", {"name": "x"}, id="trailing-comment-stripped"),
        pytest.param(
            'version: "0.18.9"  # x-release-please-version\n',
            {"version": "0.18.9"},
            id="trailing-comment-after-a-quoted-value",
        ),
        pytest.param("note: a#b c #d\n", {"note": "a#b c"}, id="hash-without-leading-space-is-content"),
        pytest.param('note: "a # b"\n', {"note": "a # b"}, id="hash-inside-quotes-is-content"),
        pytest.param("note: it's # c\n", {"note": "it's"}, id="apostrophe-inside-a-plain-value"),
        pytest.param("name: 'it''s'\n", {"name": "it's"}, id="single-quote-escape"),
        pytest.param('name: "say \\"hi\\"\\tnow"\n', {"name": 'say "hi"\tnow'}, id="double-quote-escapes"),
        pytest.param("name:\n", {}, id="key-without-value-creates-no-entry"),
        pytest.param("name: x\n# a: comment\nversion: 1\n", {"name": "x", "version": "1"}, id="comment-line-skipped"),
        pytest.param('"a: b": c\n', {"a: b": "c"}, id="double-quoted-key-with-colon"),
        pytest.param("'a: b': c\n", {"a: b": "c"}, id="single-quoted-key-with-colon"),
        pytest.param("'it''s': c\n", {"it's": "c"}, id="single-quoted-key-escape"),
        pytest.param('"a\\"b": c\n', {'a"b': "c"}, id="double-quoted-key-escape"),
        pytest.param('"\\u00e9": c\n', {"\u00e9": "c"}, id="double-quoted-key-unicode-escape"),
        pytest.param(
            'metadata:\n  "meshy-dcc":\n    dcc: maya\n',
            {"metadata": {"meshy-dcc": {"dcc": "maya"}}},
            id="quoted-key-opens-a-block",
        ),
        # Only spaces and tabs are YAML whitespace: other whitespace stays.
        pytest.param("name: x\u3000\n", {"name": "x\u3000"}, id="trailing-ideographic-space"),
        pytest.param("name: x\u00a0\n", {"name": "x\u00a0"}, id="trailing-no-break-space"),
        pytest.param("\u00a0name: x\n", {"\u00a0name": "x"}, id="key-after-a-no-break-space"),
        pytest.param("name\u00a0: x\n", {"name\u00a0": "x"}, id="key-before-a-no-break-space"),
        pytest.param("x: a\u00a0 # c\n", {"x": "a\u00a0"}, id="no-break-space-before-a-comment"),
        pytest.param("tags: [a\u00a0, b]\n", {"tags": ["a\u00a0", "b"]}, id="no-break-space-in-a-flow-item"),
        pytest.param("l:\n- a\u00a0\n- b\n", {"l": ["a\u00a0", "b"]}, id="no-break-space-in-a-list-item"),
        pytest.param("l:\n- k: a\u00a0\n", {"l": [{"k": "a\u00a0"}]}, id="no-break-space-in-a-mapping-item"),
    ],
)
def test_plain_key_value_pairs(text: str, expected: dict) -> None:
    assert _parse_simple_yaml(text) == expected


# 2. Values that contain colons


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        pytest.param(
            "description: Use this: carefully\n",
            {"description": "Use this: carefully"},
            id="colon-inside-value",
        ),
        pytest.param("title: a:b:c\n", {"title": "a:b:c"}, id="repeated-colons"),
        pytest.param(
            "url: https://example.com/docs:latest\n",
            {"url": "https://example.com/docs:latest"},
            id="url-with-colon-and-port-like-suffix",
        ),
        pytest.param(
            "name: maya-tools\ndescription: Use this: carefully\n",
            {"name": "maya-tools", "description": "Use this: carefully"},
            id="colon-value-does-not-disturb-neighbours",
        ),
    ],
)
def test_values_containing_colons(text: str, expected: dict) -> None:
    assert _parse_simple_yaml(text) == expected


# 3. `>-` folded block scalars


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        pytest.param(
            "description: >-\n  Line one\n  Line two\n",
            {"description": "Line one Line two"},
            id="two-line-fold",
        ),
        pytest.param(
            "description: >-\n  Only line\n",
            {"description": "Only line"},
            id="single-line-fold",
        ),
        pytest.param(
            "description: >-\n  Folded text\nname: after\n",
            {"description": "Folded text", "name": "after"},
            id="fold-terminated-by-next-key",
        ),
        pytest.param(
            "name: before\ndescription: >-\n  Folded at eof\n",
            {"name": "before", "description": "Folded at eof"},
            id="fold-finalised-at-eof",
        ),
        pytest.param(
            "metadata:\n  meshy-dcc:\n    search-hint: >-\n      alpha beta\n      gamma\n",
            {"metadata": {"meshy-dcc": {"search-hint": "alpha beta gamma"}}},
            id="fold-inside-nested-block",
        ),
        # The folded key stays in the block it was opened in, whatever line
        # ends the fold.
        pytest.param(
            "metadata:\n  meshy-dcc:\n    description: >-\n      A\n      B\n  other: x\n",
            {"metadata": {"meshy-dcc": {"description": "A B"}, "other": "x"}},
            id="fold-ends-at-a-dedented-sibling",
        ),
        pytest.param(
            "metadata:\n  meshy-dcc:\n    description: >-\n      A\n      B\nname: x\n",
            {"metadata": {"meshy-dcc": {"description": "A B"}}, "name": "x"},
            id="fold-ends-at-a-top-level-key",
        ),
        pytest.param(
            "metadata:\n  meshy-dcc:\n    description: >-\n      A\n      B\n    version: 1.0.0\n",
            {"metadata": {"meshy-dcc": {"description": "A B", "version": "1.0.0"}}},
            id="fold-ends-at-a-sibling-in-the-same-block",
        ),
        # Blank lines inside the fold become newlines; trailing ones are chomped.
        pytest.param(
            "description: >-\n  Line one\n  Line two\n\n  Line three\n",
            {"description": "Line one Line two\nLine three"},
            id="blank-line-folds-to-a-newline",
        ),
        pytest.param(
            "description: >-\n  Line one\n\n  Line two\n\n  Line three\n",
            {"description": "Line one\nLine two\nLine three"},
            id="each-blank-line-folds-to-a-newline",
        ),
        pytest.param(
            "description: >-\n  A\n\n\n  B\n",
            {"description": "A\n\nB"},
            id="two-blank-lines-keep-two-newlines",
        ),
        pytest.param(
            "description: >-\n  A\n\nlicense: MIT\n",
            {"description": "A", "license": "MIT"},
            id="trailing-blank-line-is-not-part-of-the-scalar",
        ),
        pytest.param(
            "description: >-\n  A\n\n  B\n\n\nlicense: MIT\n",
            {"description": "A\nB", "license": "MIT"},
            id="trailing-blank-lines-dropped-between-paragraphs-kept",
        ),
        # More-indented lines keep their line breaks and extra indent.
        pytest.param(
            "description: >-\n  Intro\n    code line\n  Outro\n",
            {"description": "Intro\n  code line\nOutro"},
            id="more-indented-line-keeps-its-breaks",
        ),
        pytest.param(
            "description: >-\n  # not a comment\n  text\n",
            {"description": "# not a comment text"},
            id="hash-inside-fold-is-content",
        ),
        pytest.param(
            "description: >-\n  keep the  ---  dashes\n  ---\n",
            {"description": "keep the  ---  dashes ---"},
            id="dashes-inside-fold-are-content",
        ),
        pytest.param("description: >-\nname: x\n", {"description": "", "name": "x"}, id="empty-fold"),
        pytest.param(
            "b: >-\n    # text\n  # comment\nname: x\n",
            {"b": "# text", "name": "x"},
            id="less-indented-comment-ends-the-fold",
        ),
        pytest.param("description: >-  # note\n  A\n", {"description": "A"}, id="comment-after-fold-header"),
    ],
)
def test_folded_block_scalars(text: str, expected: dict) -> None:
    assert _parse_simple_yaml(text) == expected


# 3b. `|`, `|-` and `>` block scalars


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        pytest.param(
            "description: |-\n  Set up: the host\n  second line\n",
            {"description": "Set up: the host\nsecond line"},
            id="literal-strip",
        ),
        pytest.param(
            "description: |\n  line one\n  line two\nname: x\n",
            {"description": "line one\nline two\n", "name": "x"},
            id="literal-clip-keeps-one-newline",
        ),
        pytest.param(
            "description: |\n  a\n\n\nname: x\n",
            {"description": "a\n", "name": "x"},
            id="literal-clip-drops-extra-trailing-newlines",
        ),
        pytest.param(
            "description: |-\n  a\n\n  b\n\n",
            {"description": "a\n\nb"},
            id="literal-keeps-blank-lines-between",
        ),
        pytest.param(
            "description: |\n  a\n    code\n  b\n",
            {"description": "a\n  code\nb\n"},
            id="literal-keeps-extra-indent",
        ),
        pytest.param("description: |-\n\n  a\n", {"description": "\na"}, id="literal-leading-blank-line"),
        pytest.param("description: |\nname: x\n", {"description": "", "name": "x"}, id="empty-literal"),
        pytest.param("description: |  # note\n  a\n", {"description": "a\n"}, id="comment-after-literal-header"),
        pytest.param(
            "description: |\n  Run:\n  \tmake install\n",
            {"description": "Run:\n\tmake install\n"},
            id="literal-keeps-a-tab-after-the-indent",
        ),
        pytest.param(
            "description: >-\n  a\n  \tb\n  c\n",
            {"description": "a\n\tb\nc"},
            id="folded-line-starting-with-a-tab-keeps-its-breaks",
        ),
        pytest.param(
            "metadata:\n\tnotes: |-\n\t\ta\n\t\t  b\n",
            {"metadata": {"notes": "a\n  b"}},
            id="tab-indented-literal",
        ),
        pytest.param(
            "b: |\n    text\n\n  # comment\nname: x\n",
            {"b": "text\n", "name": "x"},
            id="less-indented-comment-ends-the-literal",
        ),
        pytest.param(
            "description: >\n  a\n  b\n\nname: x\n",
            {"description": "a b\n", "name": "x"},
            id="folded-clip",
        ),
        pytest.param(
            "meta:\n  - name: x\n    description: |-\n      A\n        B\n  - name: y\n",
            {"meta": [{"name": "x", "description": "A\n  B"}, {"name": "y"}]},
            id="literal-inside-a-mapping-item",
        ),
        pytest.param(
            "metadata:\n  meshy-dcc:\n    notes: |-\n      # not a comment\n      ---\n    dcc: maya\n",
            {"metadata": {"meshy-dcc": {"notes": "# not a comment\n---", "dcc": "maya"}}},
            id="literal-inside-a-nested-block",
        ),
    ],
)
def test_literal_and_clipped_block_scalars(text: str, expected: dict) -> None:
    assert _parse_simple_yaml(text) == expected


# 3c. Whitespace-only lines inside a block scalar: spaces past the text's
# indentation are text, so the line is more-indented, not empty.


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        pytest.param(
            "d: >-\n  First paragraph.\n    \n  Second paragraph.\n",
            {"d": "First paragraph.\n  \nSecond paragraph."},
            id="folded-strip",
        ),
        pytest.param(
            "d: >\n  First paragraph.\n    \n  Second paragraph.\n",
            {"d": "First paragraph.\n  \nSecond paragraph.\n"},
            id="folded-clip",
        ),
        pytest.param(
            "d: |\n  First paragraph.\n    \n  Second paragraph.\n",
            {"d": "First paragraph.\n  \nSecond paragraph.\n"},
            id="literal-clip",
        ),
        pytest.param(
            "d: |-\n  First paragraph.\n    \n  Second paragraph.\n",
            {"d": "First paragraph.\n  \nSecond paragraph."},
            id="literal-strip",
        ),
        pytest.param("d: |-\n  a\n      \n", {"d": "a\n    "}, id="trailing-line-is-text-not-chomped"),
        pytest.param("d: >\n  a\n    \n\n", {"d": "a\n  \n"}, id="trailing-line-then-empty-line"),
        pytest.param("d: >-\n  a\n\n    \n  b\n", {"d": "a\n\n  \nb"}, id="empty-then-whitespace-line"),
        pytest.param("d: >-\n  a\n    \n    \n  b\n", {"d": "a\n  \n  \nb"}, id="two-whitespace-lines"),
        pytest.param("d: |\n  a\n  \t\n  b\n", {"d": "a\n\t\nb\n"}, id="tab-past-the-indentation"),
        pytest.param("d: >-\n  a\n \n  b\n", {"d": "a\nb"}, id="shorter-line-stays-empty"),
        pytest.param("d: |\n  \n  a\n", {"d": "\na\n"}, id="leading-line-as-deep-as-the-text-is-empty"),
        # Only spaces and tabs are YAML white space: other whitespace is text.
        pytest.param("d: >-\n  a\n  \u3000\n  b\n", {"d": "a \u3000 b"}, id="ideographic-space-is-text"),
        pytest.param("d: |\n  \u3000\n  a\n", {"d": "\u3000\na\n"}, id="ideographic-space-first-line"),
        pytest.param("d: |-\n  a\n  \u00a0\n  b\n", {"d": "a\n\u00a0\nb"}, id="no-break-space-is-text"),
        # In a tab-indented block, a tab-only line no deeper than the text is blank.
        pytest.param(
            "metadata:\n\tnotes: |-\n\t\ta\n\t\t\n\t\n\t\tb\n",
            {"metadata": {"notes": "a\n\n\nb"}},
            id="tab-only-lines-in-a-tab-indented-block",
        ),
        # A space-only line no deeper than tab-indented text is blank too.
        pytest.param(
            "description: |-\n\ta\n \n\tb\n", {"description": "a\n\nb"}, id="space-line-in-a-tab-indented-literal"
        ),
        pytest.param(
            "metadata:\n\tnotes: >-\n\t\ta\n \n  \n\t\tb\n",
            {"metadata": {"notes": "a\n\nb"}},
            id="space-lines-in-a-tab-indented-fold",
        ),
        pytest.param("d: |-\n  \n\ta\n", {"d": "\na"}, id="space-line-before-tab-indented-text"),
        pytest.param("d: |\n\ta\n \n", {"d": "a\n"}, id="trailing-space-line-after-tab-indented-text"),
        pytest.param(
            "d: >\n     \n        \n      # hash\nn: x\n",
            {"d": "", "n": "x"},
            id="deeper-leading-blank-line-makes-a-shallower-hash-line-a-comment",
        ),
        pytest.param(
            "items:\n  - name: x\n    d: >-\n      a\n        \n      b\n",
            {"items": [{"name": "x", "d": "a\n  \nb"}]},
            id="inside-a-mapping-item",
        ),
    ],
)
def test_block_scalar_whitespace_only_lines(text: str, expected: dict) -> None:
    assert _parse_simple_yaml(text) == expected


# 4. Flow sequences


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        pytest.param("tags: [a, b, c]\n", {"tags": ["a", "b", "c"]}, id="bare-items"),
        pytest.param(
            'tags: ["marketplace", "extension", "maya"]\n',
            {"tags": ["marketplace", "extension", "maya"]},
            id="quoted-items",
        ),
        pytest.param("tags: [maya]\n", {"tags": ["maya"]}, id="single-item"),
        pytest.param('tags: [a, b, "c"]\n', {"tags": ["a", "b", "c"]}, id="mixed-quoting"),
        pytest.param(
            'tags: ["a, b", c]\n',
            {"tags": ["a, b", "c"]},
            id="double-quoted-item-containing-a-comma",
        ),
        pytest.param(
            "tags: ['a, b', c]\n",
            {"tags": ["a, b", "c"]},
            id="single-quoted-item-containing-a-comma",
        ),
        pytest.param(
            'tags: ["it\'s", x]\n',
            {"tags": ["it's", "x"]},
            id="apostrophe-inside-double-quoted-item",
        ),
        pytest.param("tags: [a:b, c]\n", {"tags": ["a:b", "c"]}, id="item-containing-a-colon"),
        pytest.param("tags: []\n", {"tags": []}, id="empty-sequence"),
        pytest.param("tags: [   ]\n", {"tags": []}, id="whitespace-only-sequence"),
        pytest.param(
            "tags: [a, b]\nname: x\n",
            {"tags": ["a", "b"], "name": "x"},
            id="sequence-followed-by-scalar",
        ),
        pytest.param('tags: [" a ", b]\n', {"tags": [" a ", "b"]}, id="quoted-item-keeps-its-spaces"),
        pytest.param("tags: [don't, x]\n", {"tags": ["don't", "x"]}, id="apostrophe-inside-a-plain-item"),
        pytest.param("tags: [a, b,]\n", {"tags": ["a", "b"]}, id="trailing-comma"),
        pytest.param("tags: [a, b]  # note\n", {"tags": ["a", "b"]}, id="trailing-comment-after-the-sequence"),
        pytest.param("side-effects: {}  # none\nname: x\n", {"side-effects": {}, "name": "x"}, id="empty-flow-mapping"),
    ],
)
def test_flow_sequences(text: str, expected: dict) -> None:
    assert _parse_simple_yaml(text) == expected


# 5. Nested blocks and block sequences


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        pytest.param(
            "metadata:\n  meshy-dcc:\n    dcc: maya\n",
            {"metadata": {"meshy-dcc": {"dcc": "maya"}}},
            id="two-level-nesting",
        ),
        pytest.param(
            'metadata:\n  meshy-dcc:\n    dcc: maya\n    version: "1.0"\n    layer: domain\n',
            {"metadata": {"meshy-dcc": {"dcc": "maya", "version": "1.0", "layer": "domain"}}},
            id="meshy-dcc-metadata-block",
        ),
        pytest.param(
            "metadata:\n  meshy-dcc:\n    dcc: maya\n  other:\n    k: v\n",
            {"metadata": {"meshy-dcc": {"dcc": "maya"}, "other": {"k": "v"}}},
            id="sibling-parent-key-dedents-back-one-level",
        ),
        pytest.param(
            "metadata:\n  meshy-dcc:\n    dcc: maya\n  other: x\n",
            {"metadata": {"meshy-dcc": {"dcc": "maya"}, "other": "x"}},
            id="sibling-scalar-after-nested-block-lands-next-to-it",
        ),
        pytest.param(
            "a:\n  b:\n    c:\n      d: leaf\n",
            {"a": {"b": {"c": {"d": "leaf"}}}},
            id="four-level-nesting",
        ),
        pytest.param("a:\n    b: 1\n", {"a": {"b": "1"}}, id="four-space-indent-under-parent"),
        pytest.param(
            "metadata:\n  meshy-dcc:\n    dcc: maya\nlicense: MIT-0\n",
            {"metadata": {"meshy-dcc": {"dcc": "maya"}}, "license": "MIT-0"},
            id="top-level-scalar-after-nested-block-is-not-swallowed",
        ),
        pytest.param(
            "metadata:\n  meshy-dcc:\n    dcc: maya\n\n# comment\nlicense: MIT-0\n",
            {"metadata": {"meshy-dcc": {"dcc": "maya"}}, "license": "MIT-0"},
            id="blank-and-comment-lines-between-blocks",
        ),
        pytest.param(
            "metadata:\n\tmeshy-dcc:\n\t\tdcc: maya\n\tother: x\nlicense: MIT-0\n",
            {"metadata": {"meshy-dcc": {"dcc": "maya"}, "other": "x"}, "license": "MIT-0"},
            id="tab-indent-nests-under-metadata",
        ),
        pytest.param(
            "metadata:\n\tmeshy-dcc:\n\t\tdescription: >-\n\t\t\tA\n\t\t\tB\n",
            {"metadata": {"meshy-dcc": {"description": "A B"}}},
            id="tab-indented-fold",
        ),
        pytest.param(
            "items:\n  - a\n  - b\n",
            {"items": ["a", "b"]},
            id="block-sequence",
        ),
        pytest.param(
            "items:\n  - a\n  - b\nname: x\n",
            {"items": ["a", "b"], "name": "x"},
            id="block-sequence-followed-by-a-scalar",
        ),
        pytest.param(
            "items:\n- a\n- b\n",
            {"items": ["a", "b"]},
            id="block-sequence-at-the-indent-of-its-key",
        ),
        pytest.param(
            "items:\n- a\nname: x\n",
            {"items": ["a"], "name": "x"},
            id="same-indent-block-sequence-followed-by-a-scalar",
        ),
        pytest.param(
            "metadata:\n  meshy-dcc:\n    tags:\n      - maya\n      - blender\n",
            {"metadata": {"meshy-dcc": {"tags": ["maya", "blender"]}}},
            id="block-sequence-inside-a-nested-block",
        ),
        pytest.param(
            "metadata:\n  meshy-dcc:\n    dcc:\n    - maya\n    - blender\n    version: 1.0.0\n",
            {"metadata": {"meshy-dcc": {"dcc": ["maya", "blender"], "version": "1.0.0"}}},
            id="same-indent-block-sequence-inside-a-nested-block",
        ),
        pytest.param(
            "items:\n\n  # first\n  - 'a, b'\n  - \"c\"\n",
            {"items": ["a, b", "c"]},
            id="block-sequence-with-quoted-items-and-comments",
        ),
        pytest.param(
            "links:\n  - https://example.com/a:b\n",
            {"links": ["https://example.com/a:b"]},
            id="block-sequence-item-with-a-colon-but-no-space",
        ),
        pytest.param("items:\n  -\n", {"items": [""]}, id="bare-dash-yields-one-empty-item"),
        pytest.param("items:\n  - maya  # primary\n", {"items": ["maya"]}, id="block-sequence-item-comment"),
        pytest.param(
            "metadata:  # host data\n  meshy-dcc:\n    dcc: maya\n",
            {"metadata": {"meshy-dcc": {"dcc": "maya"}}},
            id="comment-after-a-parent-key",
        ),
        pytest.param(
            "install:\n  - kind: node\n    package: prettier\n    bins: [prettier]\n  - kind: brew\nname: x\n",
            {"install": [{"kind": "node", "package": "prettier", "bins": ["prettier"]}, {"kind": "brew"}], "name": "x"},
            id="block-sequence-of-mappings",
        ),
        pytest.param(
            'pre:\n- type: software\n  version: ">=4.0"\n  opts:\n    strict: yes\n  tags:\n  - a\n- type: selection\n',
            {
                "pre": [
                    {"type": "software", "version": ">=4.0", "opts": {"strict": "yes"}, "tags": ["a"]},
                    {"type": "selection"},
                ]
            },
            id="mapping-items-with-nested-blocks",
        ),
        pytest.param(
            "install:\n\t- kind: node\n\t  package: x\n\t- kind: brew\n",
            {"install": [{"kind": "node", "package": "x"}, {"kind": "brew"}]},
            id="tab-indented-mapping-items",
        ),
        # A quoted value on the first line of a mapping item keeps its `#`,
        # exactly like the same value on a plain key or a later item line.
        pytest.param(
            'items:\n  - label: "Issue #12"\n', {"items": [{"label": "Issue #12"}]}, id="item-first-line-quoted-hash"
        ),
        pytest.param(
            "items:\n  - kind: 'see #chan'\n",
            {"items": [{"kind": "see #chan"}]},
            id="item-first-line-single-quoted-hash",
        ),
        pytest.param('items:\n  - bins: ["a # b"]\n', {"items": [{"bins": ["a # b"]}]}, id="item-first-line-flow-hash"),
        pytest.param(
            'items:\n  - label: "Issue #12"  # trailing\n    kind: x\n',
            {"items": [{"label": "Issue #12", "kind": "x"}]},
            id="item-first-line-quoted-hash-and-comment",
        ),
        pytest.param(
            'items:\n  - name: x\n    label: "Issue #12"\n    kind: \'see #chan\'\n    bins: ["a # b"]\n',
            {"items": [{"name": "x", "label": "Issue #12", "kind": "see #chan", "bins": ["a # b"]}]},
            id="item-later-lines-quoted-hash",
        ),
        pytest.param(
            'label: "Issue #12"\nkind: \'see #chan\'\nbins: ["a # b"]\n',
            {"label": "Issue #12", "kind": "see #chan", "bins": ["a # b"]},
            id="plain-keys-quoted-hash",
        ),
        pytest.param("items:\n  - maya # note: x\n", {"items": ["maya"]}, id="item-comment-holding-a-colon"),
        pytest.param(
            'items:\n  - "a: b": c\n    d: e\n',
            {"items": [{"a: b": "c", "d": "e"}]},
            id="item-with-a-quoted-key",
        ),
        pytest.param(
            "pre:\n  - name: x\n    description: >-\n      A\n      B\n  - name: y\n",
            {"pre": [{"name": "x", "description": "A B"}, {"name": "y"}]},
            id="fold-inside-a-mapping-item",
        ),
    ],
)
def test_nested_blocks(text: str, expected: dict) -> None:
    assert _parse_simple_yaml(text) == expected


# 6. Input outside the supported subset raises instead of guessing


@pytest.mark.parametrize(
    ("text", "message"),
    [
        pytest.param('tags: ["a, b]\n', "unterminated quoted item", id="flow-unterminated-double-quote"),
        pytest.param("tags: ['a, b]\n", "unterminated quoted item", id="flow-unterminated-single-quote"),
        pytest.param('tags: [ok, "broken]\n', "unterminated quoted item", id="flow-unterminated-quote-later-item"),
        pytest.param("tags: [a, b\n", "must close on the same line", id="flow-sequence-not-closed"),
        pytest.param("tags: [a, b] note\n", "must close on the same line", id="flow-sequence-trailing-text"),
        pytest.param("tags: [[a], b]\n", "nested", id="flow-sequence-nested"),
        pytest.param("tags: [a], [b]\n", "nested", id="flow-sequence-two-groups"),
        pytest.param('name: "unterminated\n', "unterminated quoted value", id="scalar-unterminated-quote"),
        pytest.param('name: "quoted" tail\n', "unexpected text after the quoted value", id="scalar-text-after-quote"),
        pytest.param('name: "bad \\q escape"\n', "unsupported escape sequence", id="scalar-unsupported-escape"),
        pytest.param('tags: ["a" b, c]\n', "unexpected text after a quoted item", id="flow-text-after-quote"),
        pytest.param("description: |+\n  text\n", "block scalar header '|+'", id="literal-keep"),
        pytest.param("description: >+\n  text\n", "block scalar header '>+'", id="folded-keep"),
        pytest.param("description: |2\n  text\n", "block scalar header '|2'", id="literal-indent-indicator"),
        pytest.param("description: >2-\n  text\n", "block scalar header '>2-'", id="folded-indent-indicator"),
        pytest.param("description: |\n  a\n\tb\n", "mixes tabs and spaces differently", id="literal-mixed-lead"),
        pytest.param("d: |\n    \n  a\n", "indented more than the text", id="leading-whitespace-line-too-deep-literal"),
        pytest.param("d: |\n \t\n  # h\nn: x\n", "spaces followed by a tab", id="space-tab-blank-line-before-the-text"),
        pytest.param("d: |-\n  \t\n", "spaces followed by a tab", id="space-tab-only-line"),
        pytest.param("d: |\n  a\n\t\n  b\n", "mixes tabs and spaces", id="tab-blank-line-in-a-space-indent"),
        pytest.param("d: |\n  a\n \t\n  b\n", "mixes tabs and spaces", id="space-tab-blank-line-after-the-text"),
        pytest.param(
            "description: |-\n\ta\n   \n\tb\n",
            "mixes tabs and spaces",
            id="space-line-reaching-into-tab-indented-text",
        ),
        # A no-break space is text, so a `#` after it does not start a comment.
        pytest.param("d: |-\n  \n \u00a0# Heading\n", "indented more than the text", id="no-break-space-before-a-hash"),
        pytest.param(
            "d: |-\n    a\n  \u00a0# x\n", "less indented than its first line", id="no-break-space-hash-after-text"
        ),
        pytest.param(
            "m:\n  n: |-\n    a\n  \u00a0# x\n", "expected 'key: value'", id="no-break-space-hash-at-the-key-indent"
        ),
        pytest.param(
            "m:\n  a: 1\n  \u00a0# c\n  b: 2\n", "expected 'key: value'", id="no-break-space-hash-in-a-mapping"
        ),
        pytest.param("\u00a0\nname: x\n", "expected 'key: value'", id="no-break-space-only-line"),
        pytest.param("d: >-\n    \n  a\n", "indented more than the text", id="leading-whitespace-line-too-deep-folded"),
        # YAML indents with spaces only: a tab after the first line's spaces is
        # text, not indentation, so it is rejected rather than dropped.
        pytest.param("d: |\n  \tfoo\n  \tbar\n", "spaces followed by a tab", id="literal-clip-first-line-space-tab"),
        pytest.param("d: |-\n  \tfoo\n  \tbar\n", "spaces followed by a tab", id="literal-strip-first-line-space-tab"),
        pytest.param("d: >\n  \tfoo\n  \tbar\n", "spaces followed by a tab", id="folded-clip-first-line-space-tab"),
        pytest.param("d: >-\n  \tfoo\n  \tbar\n", "spaces followed by a tab", id="folded-strip-first-line-space-tab"),
        pytest.param(
            "d: |\n  \tfoo\n  # bar\nname: x\n",
            "spaces followed by a tab",
            id="space-tab-first-line-does-not-swallow-a-hash-line",
        ),
        pytest.param('"k":v\n', "expected ':' after the quoted key", id="quoted-key-colon-without-space"),
        pytest.param("'k':v\n", "expected ':' after the quoted key", id="single-quoted-key-colon-without-space"),
        pytest.param("tags:\n  - >-\n    hello\n", "block scalars in list items", id="block-scalar-list-item"),
        pytest.param("tags: [&a maya, *a]\n", "anchors, aliases and tags", id="flow-anchor-and-alias"),
        pytest.param("dcc: [!!str maya]\n", "anchors, aliases and tags", id="flow-tag"),
        pytest.param("tags: [maya, *a]\n", "anchors, aliases and tags", id="flow-alias"),
        pytest.param('"a" b: c\n', "expected ':' after the quoted key", id="quoted-key-followed-by-text"),
        pytest.param('"a: c\n', "unterminated quoted key", id="quoted-key-unterminated"),
        pytest.param('"bad \\q": c\n', "unsupported escape sequence", id="quoted-key-bad-escape"),
        pytest.param("links: {repo: x}\n", "not supported", id="flow-mapping"),
        pytest.param("{repo: x}\n", "not supported", id="flow-mapping-line"),
        pytest.param("install:\n  - {kind: node}\n", "not supported", id="flow-mapping-item"),
        pytest.param("tags: [kind: tool, x]\n", "nested", id="flow-sequence-mapping-item"),
        pytest.param('name: "bad \\ud83d here"\n', "unsupported escape sequence", id="lone-surrogate-escape"),
        pytest.param(
            "metadata:\n\tmeshy-dcc:\n\t\tversion: 1\n    dcc: maya\n",
            "mixes tabs and spaces",
            id="tab-block-continued-with-spaces",
        ),
        pytest.param(
            "metadata:\n  meshy-dcc: x\n\tother: y\n",
            "mixes tabs and spaces",
            id="space-block-continued-with-a-tab",
        ),
        pytest.param("name: &anchor x\n", "not supported", id="anchor"),
        pytest.param("no colon anywhere\n", "expected 'key: value'", id="line-without-colon"),
        pytest.param("dcc:maya\n", "expected 'key: value'", id="colon-without-space"),
        pytest.param(
            "description: first line\n  continues here\n",
            "unexpected indentation",
            id="multi-line-plain-scalar",
        ),
        pytest.param("name: x\n  version: 1\n", "unexpected indentation", id="indented-key-after-scalar"),
        pytest.param(
            "metadata:\n    a: 1\n  b: 2\n",
            "unexpected indentation",
            id="dedent-to-an-indent-no-block-uses",
        ),
        pytest.param("- a\n- b\n", "does not belong to a key", id="top-level-sequence"),
        pytest.param("name: x\n- a\n", "does not belong to a key", id="sequence-after-a-scalar"),
        pytest.param(
            "metadata:\n  meshy-dcc:\n    dcc: maya\n    - blender\n",
            "does not belong to a key",
            id="sequence-item-inside-a-mapping",
        ),
        pytest.param(
            "metadata:\n  meshy-dcc:\n    dcc: maya\n  - blender\n",
            "does not belong to a key",
            id="sequence-item-at-a-mapping-indent",
        ),
        pytest.param("items:\n  - a\n - b\n", "does not belong to a key", id="sequence-items-misaligned"),
        pytest.param(
            "links:\n  - repo: x\n   bad: y\n",
            "unexpected indentation",
            id="mapping-item-key-misaligned",
        ),
        pytest.param("items:\n  - - a\n", "nested lists", id="nested-block-sequence"),
        pytest.param("items:\n  - [a, b]\n", "nested lists", id="flow-sequence-in-block-sequence"),
        pytest.param(
            "description: >-\n    deep\n  shallow\n",
            "less indented than its first line",
            id="fold-line-less-indented-than-first",
        ),
    ],
)
def test_unsupported_yaml_raises_with_the_line(text: str, message: str) -> None:
    with pytest.raises(ValueError, match=r"line \d+") as excinfo:
        _parse_simple_yaml(text)
    assert message in str(excinfo.value)


def test_error_line_numbers_are_offset_by_first_line() -> None:
    with pytest.raises(ValueError, match=r"^line 12: "):
        _parse_simple_yaml("name: x\n- a\n", first_line=11)


# 7. Empty / comment-only input


@pytest.mark.parametrize(
    "text",
    [
        pytest.param("", id="empty-string"),
        pytest.param("\n", id="single-newline"),
        pytest.param("\n\n\n", id="blank-lines-only"),
        pytest.param("   \n  \n", id="whitespace-only"),
        pytest.param("# just a comment\n", id="comment-only"),
    ],
)
def test_empty_input_yields_empty_mapping(text: str) -> None:
    assert _parse_simple_yaml(text) == {}


# 8. CRLF line endings


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        pytest.param(
            "name: maya-tools\r\nversion: 1.2.3\r\n",
            {"name": "maya-tools", "version": "1.2.3"},
            id="crlf-scalars",
        ),
        pytest.param(
            "name: a\r\nversion: 1\n",
            {"name": "a", "version": "1"},
            id="mixed-line-endings",
        ),
        pytest.param(
            "description: >-\r\n  Line one\r\n  Line two\r\n",
            {"description": "Line one Line two"},
            id="crlf-folded-scalar",
        ),
        pytest.param(
            "metadata:\r\n  meshy-dcc:\r\n    dcc: maya\r\n",
            {"metadata": {"meshy-dcc": {"dcc": "maya"}}},
            id="crlf-nested-block",
        ),
        pytest.param(
            'tags: [a, "b, c"]\r\n',
            {"tags": ["a", "b, c"]},
            id="crlf-flow-sequence",
        ),
        pytest.param(
            "tags:\r\n- a\r\n- b\r\n",
            {"tags": ["a", "b"]},
            id="crlf-block-sequence",
        ),
    ],
)
def test_crlf_line_endings(text: str, expected: dict) -> None:
    assert _parse_simple_yaml(text) == expected


# Helper-level unit coverage


@pytest.mark.parametrize(
    ("inner", "expected"),
    [
        pytest.param("a, b, c", ["a", "b", "c"], id="bare-items"),
        pytest.param('"a", "b"', ["a", "b"], id="quoted-items"),
        pytest.param('"a, b", c', ["a, b", "c"], id="quoted-comma"),
        pytest.param("", [], id="empty-inner"),
        pytest.param("   ", [], id="blank-inner"),
        pytest.param("a,,b", ["a", "b"], id="empty-item-skipped"),
        pytest.param("  a  ,  b  ", ["a", "b"], id="surrounding-whitespace-trimmed"),
        pytest.param("'a, b'", ["a, b"], id="single-quoted-comma"),
    ],
)
def test_parse_flow_sequence(inner: str, expected: list) -> None:
    assert _parse_flow_sequence(inner) == expected


@pytest.mark.parametrize("inner", ['"a, b', "ok, 'broken"])
def test_parse_flow_sequence_rejects_an_unterminated_quote(inner: str) -> None:
    with pytest.raises(ValueError, match="unterminated quoted item"):
        _parse_flow_sequence(inner)


def test_set_nested_creates_intermediate_dicts_and_overwrites_leaves() -> None:
    root: dict = {}
    _set_nested(root, ["a", "b", "c"], "leaf")
    assert root == {"a": {"b": {"c": "leaf"}}}

    _set_nested(root, ["a", "b", "c"], "replaced")
    assert root["a"]["b"]["c"] == "replaced"

    _set_nested(root, ["a", "sibling"], 1)
    assert root["a"]["sibling"] == 1
    assert root["a"]["b"] == {"c": "replaced"}


def test_set_nested_replaces_a_scalar_that_a_later_block_reopens() -> None:
    root: dict = {"metadata": "x"}
    _set_nested(root, ["metadata", "meshy-dcc"], "y")
    assert root == {"metadata": {"meshy-dcc": "y"}}


def test_a_skill_md_using_every_supported_form_builds_the_expected_entry(tmp_path: Path) -> None:
    """Block lists, tabs, siblings after nested blocks and folded paragraphs all
    reach the catalog entry unchanged.
    """
    skill_md = tmp_path / "SKILL.md"
    skill_md.write_text(
        "---\n"
        "name: maya-pipeline-tools\n"
        "description: >-\n"
        "  Publish Maya pipeline tools.\n"
        "\n"
        "  Second paragraph.\n"
        "metadata:\n"
        "\tmeshy-dcc:\n"
        "\t\tdcc:\n"
        "\t\t- maya\n"
        "\t\t- blender\n"
        "\t\ttags:\n"
        "\t\t\t- rigging\n"
        "\t\t\t- 'export, fbx'\n"
        "\tother: x\n"
        "license: MIT-0\n"
        "---\n"
        "\n"
        "# Body\n",
        encoding="utf-8",
    )

    entry = _PUBLISH._build_catalog_entry(
        skill_md=_PUBLISH._parse_skill_md(skill_md),
        install_url="https://github.com/meshy-dev/example.git",
        install_type="git",
        install_ref="a" * 40,
        sha256=None,
        version=None,
        maintainer=None,
        icon=None,
        tags=[],
        min_core_version=None,
        extension_url=None,
    )

    assert entry["name"] == "maya-pipeline-tools"
    assert entry["description"] == "Publish Maya pipeline tools.\nSecond paragraph."
    assert entry["dcc"] == ["maya", "blender"]
    assert entry["tags"] == ["rigging", "export, fbx"]
