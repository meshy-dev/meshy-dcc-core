"""List the takes (animations) of a binary FBX file, and write copies of it.

Some hosts bring in one take of an FBX file at most, or find none when the
file's ``Takes`` section is empty. :func:`list_takes` reads the takes from the
animation stacks instead, :func:`split_takes` writes temporary copies that
each hold one take, and :func:`write_takes_patched` writes a copy whose
``Takes`` section lists them all::

    takes = list_takes(path)
    if takes and len(takes) > 1:
        with split_takes(path) as copies:
            for take, copy in copies:
                import_into_host(copy, take.name, take.start, take.stop)

Files are read piece by piece and arrays are never decompressed, so neither
their size nor what they claim to unpack to matters. A copy keeps every byte
of the meshes, skins, bones and curves it holds.

This module uses only the standard library, runs on Python 3.7 and later, and
imports nothing from this package: a plugin that ships without
``meshy_dcc_core`` can take this one file along.
"""

from __future__ import annotations

from collections.abc import Generator
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from dataclasses import field
import os
import struct
import tempfile
from typing import Any
from typing import BinaryIO
from typing import Callable
from typing import NamedTuple
from typing import Optional

__all__ = ["FbxParseError", "FbxTake", "list_takes", "split_takes", "write_takes_patched"]

_MAGIC = b"Kaydara FBX Binary  \x00\x1a\x00"
_FOOTER_END = b"\xf8\x5a\x8c\x6a\xde\xf5\xd9\x7e\xec\xe9\x0c\xe3\x75\x8f\x29\x0b"

# How many times of an FBX file make a second. 7.7 files may opt in to the
# value of version 8.
_TICKS_V7 = 46186158000
_TICKS_V8 = 141120000

# Limits far above those of real files. A file over them is refused rather
# than read for minutes.
_MAX_DEPTH = 64
_MAX_NODES = 2_000_000
_MAX_PARSED_BYTES = 1 << 20
_CHUNK = 1 << 20

_SCALARS = {"Y": "<h", "C": "<b", "I": "<i", "F": "<f", "D": "<d", "L": "<q"}
_ARRAYS = "fdlibc"
_ANIMATION_KINDS = (b"AnimationStack", b"AnimationLayer", b"AnimationCurveNode", b"AnimationCurve")


class FbxParseError(ValueError):
    """The file is no binary FBX file this module can read or copy.

    ``reason`` says why: ``not_binary`` (an ASCII FBX file, or no FBX file),
    ``unsupported_version`` (before 7.0), ``truncated``, ``malformed``,
    ``too_complex`` or ``too_large``. The message holds no name and no path.
    """

    def __init__(self, reason: str, offset: Optional[int] = None) -> None:
        where = "" if offset is None else f" at byte {offset}"
        super().__init__(f"cannot read the FBX file: {reason}{where}")
        self.reason = reason


@dataclass(frozen=True)
class FbxTake:
    """One take of a file. Users choose the names, so ``repr`` leaves them out."""

    index: int
    name: str = field(repr=False)
    #: Seconds.
    start: float
    stop: float


def list_takes(path: str | os.PathLike[str]) -> Optional[list[FbxTake]]:
    """Return the takes of the FBX file at ``path``, in file order.

    ``None`` when it is not a binary FBX file (it may be an ASCII one). A file
    without animation has an empty list. A file with only a rig can have one
    placeholder take of a single frame.

    Raises
    ------
    FbxParseError
        The file is damaged, or of a kind this module does not read.
    OSError
        The file cannot be opened or read.

    """
    try:
        with _open(path) as source:
            return source.takes
    except FbxParseError as error:
        if error.reason == "not_binary":
            return None
        raise


@contextmanager
def split_takes(
    path: str | os.PathLike[str], directory: str | os.PathLike[str] | None = None, fill_takes: bool = True
) -> Iterator[Iterator[tuple[FbxTake, str]]]:
    """Give each take of ``path`` with the path of a copy that holds only it.

    One copy exists at a time: it is written when the loop reaches it and
    deleted when the loop goes on or the ``with`` block ends, however it ends.
    Finish with a copy (let the host close it) inside the loop.

    The copies go to ``directory``, by default the system's temporary folder.
    A host looks for loose texture files next to the model, so pass the
    model's own folder when it has some. File names hold no take name.

    The ``Takes`` section of a copy lists its take. With ``fill_takes=False``
    it is empty, for a host that does better without.

    Raises
    ------
    FbxParseError
        The file cannot be read or copied. This includes an ASCII FBX file.
    OSError
        The file cannot be read, or a copy cannot be written.

    """
    kept: list[str] = []
    with _open(path) as source:
        copies = _copies(source, None if directory is None else os.fspath(directory), fill_takes, kept)
        try:
            yield copies
        finally:
            copies.close()
            # What a host still held open when its turn ended.
            for copy in kept:
                _remove(copy)


def write_takes_patched(path: str | os.PathLike[str], output: str | os.PathLike[str]) -> list[FbxTake]:
    """Copy ``path`` to the new file ``output`` with its takes listed in ``Takes``.

    Hosts that count takes from that section find them all in the copy.
    Everything before the section stays as it is. Returns the takes.

    Raises
    ------
    FbxParseError
        The file cannot be read or copied. This includes an ASCII FBX file.
    OSError
        The file cannot be read, or ``output`` exists or cannot be written.

    """
    with _open(path) as source:
        # Not over an existing file, which could be ``path`` itself.
        out = open(output, "x+b")  # noqa: PTH123, SIM115 - closed below
        try:
            # Closing writes the last bytes, which can fail too.
            with out:
                _Copy(source, out).with_all_takes()
        except BaseException:
            _remove(os.fspath(output))
            raise
        return source.takes


def _copies(
    source: _Source, directory: Optional[str], fill_takes: bool, kept: list[str]
) -> Generator[tuple[FbxTake, str], None, None]:
    for take, stack in zip(source.takes, source.stacks):
        handle, copy = tempfile.mkstemp(prefix=f"take_{take.index + 1:03}_", suffix=".fbx", dir=directory)
        try:
            with os.fdopen(handle, "w+b") as out:
                _Copy(source, out).with_one_take(stack, fill_takes)
            yield take, copy
        finally:
            if not _remove(copy):
                kept.append(copy)


def _remove(path: str) -> bool:
    try:
        os.unlink(path)  # noqa: PTH108
    except FileNotFoundError:
        return True
    except OSError:
        return False
    return True


class _Node(NamedTuple):
    """A node record: where it is in the file, not what it holds."""

    name: bytes
    start: int
    #: Number of properties, and where they start.
    prop_count: int
    props: int
    #: Where the child nodes start, ``end`` when there are none.
    children: int
    end: int


class _Stack(NamedTuple):
    id: int
    name: bytes
    #: Start and stop, in ticks.
    local: tuple[int, int]
    reference: tuple[int, int]


@contextmanager
def _open(path: str | os.PathLike[str]) -> Iterator[_Source]:
    with open(path, "rb") as file:  # noqa: PTH123
        yield _Source(file)


class _Source:
    """A binary FBX file and the animation objects in it."""

    def __init__(self, file: BinaryIO) -> None:
        self._file = file
        self.size = file.seek(0, os.SEEK_END)
        self._left = _MAX_NODES
        head = self._read(0, min(self.size, len(_MAGIC) + 4))
        if not head.startswith(_MAGIC):
            raise FbxParseError("not_binary")
        if len(head) < len(_MAGIC) + 4:
            raise FbxParseError("truncated", self.size)
        self.version = struct.unpack_from("<I", head, len(_MAGIC))[0]
        if self.version < 7000:
            raise FbxParseError("unsupported_version")
        self.header = struct.Struct("<QQQB" if self.version >= 7500 else "<IIIB")
        self.roots: list[_Node] = []
        offset = len(head)
        while True:
            node = self._node(offset, self.size)
            if node is None:
                break
            self.roots.append(node)
            offset = node.end
        #: Where the footer starts.
        self.footer = offset + self.header.size

        #: The times of the takes in ``Takes``, by take name and field.
        self._listed: dict[bytes, dict[bytes, tuple[int, int]]] = {}
        for takes in self._roots(b"Takes"):
            for node in self.children(takes):
                if node.name == b"Take":
                    self._listed[self._name(node, 0)] = self._take_times(node)
        self.stacks: list[_Stack] = []
        #: The kind of each animation object, by ID.
        self.kinds: dict[int, bytes] = {}
        #: The animation objects connected to each animation object.
        self._parts: dict[int, list[int]] = {}
        for objects in self._roots(b"Objects"):
            for node in self.children(objects):
                if node.name in _ANIMATION_KINDS:
                    self.kinds[self.object_id(node)] = node.name
                    if node.name == b"AnimationStack":
                        self.stacks.append(self._stack(node))
        for connections in self._roots(b"Connections"):
            for node in self.children(connections):
                ends = self.connection(node)
                if ends and ends[0] in self.kinds and ends[1] in self.kinds:
                    self._parts.setdefault(ends[1], []).append(ends[0])
        ticks = self._ticks_per_second()
        self.takes = [
            FbxTake(index, stack.name.decode("utf-8", "replace"), stack.local[0] / ticks, stack.local[1] / ticks)
            for index, stack in enumerate(self.stacks)
        ]

    def without(self, stack: _Stack) -> set[int]:
        """Return the animation objects that only other stacks than ``stack`` use."""
        others = [other.id for other in self.stacks if other.id != stack.id]
        return self._reach(others) - self._reach([stack.id])

    def _reach(self, ids: list[int]) -> set[int]:
        found: set[int] = set()
        queue = list(ids)
        while queue:
            current = queue.pop()
            if current not in found:
                found.add(current)
                queue.extend(self._parts.get(current, ()))
        return found

    def allow_another_pass(self) -> None:
        """Give the node limit back: it bounds one pass over the file."""
        self._left = _MAX_NODES

    def _roots(self, name: bytes) -> list[_Node]:
        return [node for node in self.roots if node.name == name]

    def _read(self, offset: int, length: int) -> bytes:
        self._file.seek(offset)
        data = self._file.read(length)
        if len(data) != length:
            raise FbxParseError("truncated", offset)
        return data

    def _node(self, offset: int, limit: int) -> Optional[_Node]:
        """Return the node at ``offset``, ``None`` for the record that ends a list."""
        self._left -= 1
        if self._left < 0:
            raise FbxParseError("too_complex", offset)
        after = offset + self.header.size
        if after > limit:
            raise FbxParseError("truncated" if limit == self.size else "malformed", offset)
        end, count, props_length, name_length = self.header.unpack(self._read(offset, self.header.size))
        if end == 0:
            if count or props_length or name_length:
                raise FbxParseError("malformed", offset)
            return None
        props = after + name_length
        children = props + props_length
        if end > self.size:
            raise FbxParseError("truncated", offset)
        if children > end or end > limit:
            raise FbxParseError("malformed", offset)
        return _Node(self._read(after, name_length), offset, count, props, children, end)

    def children(self, node: _Node) -> Iterator[_Node]:
        offset = node.children
        while offset < node.end:
            child = self._node(offset, node.end)
            if child is None:
                if offset + self.header.size != node.end:
                    raise FbxParseError("malformed", offset)
                return
            yield child
            offset = child.end

    def props(self, node: _Node) -> bytes:
        length = node.children - node.props
        if length > _MAX_PARSED_BYTES:
            raise FbxParseError("malformed", node.start)
        return self._read(node.props, length)

    def values(self, node: _Node) -> list[Any]:
        """Return the properties of ``node``; an array is ``None``."""
        data = self.props(node)
        values: list[Any] = []
        at = 0

        def take(length: int) -> int:
            nonlocal at
            start = at
            at += length
            if at > len(data):
                raise FbxParseError("malformed", node.start)
            return start

        for _ in range(node.prop_count):
            kind = chr(data[take(1)])
            if kind in _SCALARS:
                form = _SCALARS[kind]
                values.append(struct.unpack_from(form, data, take(struct.calcsize(form)))[0])
            elif kind in "SR":
                length = struct.unpack_from("<I", data, take(4))[0]
                start = take(length)
                values.append(data[start : start + length])
            elif kind in _ARRAYS:
                take(struct.unpack_from("<III", data, take(12))[2])
                values.append(None)
            else:
                raise FbxParseError("malformed", node.start)
        return values

    def object_id(self, node: _Node) -> int:
        # Only the ID: another object may hold large properties.
        if node.prop_count and node.children - node.props >= 9:
            data = self._read(node.props, 9)
            if data[:1] == b"L":
                return struct.unpack_from("<q", data, 1)[0]
        raise FbxParseError("malformed", node.start)

    def connection(self, node: _Node) -> Optional[tuple[int, int]]:
        """Return the IDs of the source and the destination of a connection."""
        if node.name != b"C":
            return None
        ids = [value for value in self.values(node)[1:] if isinstance(value, int)]
        if len(ids) != 2:
            raise FbxParseError("malformed", node.start)
        return ids[0], ids[1]

    def _stack(self, node: _Node) -> _Stack:
        name = self._name(node, 1).split(b"\x00\x01")[0]
        times: dict[Any, int] = {}
        for block in self.children(node):
            if block.name == b"Properties70":
                for prop in self.children(block):
                    found = self.values(prop)
                    if len(found) == 5 and isinstance(found[4], int):
                        times[found[0]] = found[4]
        # Some files give the times only in ``Takes``.
        listed = self._listed.get(name, {})
        start, stop = listed.get(b"LocalTime", (0, 0))
        local = (times.get(b"LocalStart", start), times.get(b"LocalStop", stop))
        start, stop = listed.get(b"ReferenceTime", local)
        reference = (times.get(b"ReferenceStart", start), times.get(b"ReferenceStop", stop))
        return _Stack(self.object_id(node), name, local, reference)

    def _name(self, node: _Node, index: int) -> bytes:
        values = self.values(node)
        if len(values) <= index or not isinstance(values[index], bytes):
            raise FbxParseError("malformed", node.start)
        return values[index]

    def _take_times(self, take: _Node) -> dict[bytes, tuple[int, int]]:
        times = {}
        for node in self.children(take):
            if node.name in (b"LocalTime", b"ReferenceTime"):
                values = self.values(node)
                if len(values) == 2 and all(isinstance(value, int) for value in values):
                    times[node.name] = (values[0], values[1])
        return times

    def _ticks_per_second(self) -> int:
        revision, definition = 0, None
        for extension in self._roots(b"FBXHeaderExtension"):
            for node in self.children(extension):
                if node.name == b"FBXHeaderVersion":
                    revision = (self.values(node) or [0])[0]
                elif node.name == b"OtherFlags":
                    for flag in self.children(node):
                        if flag.name == b"TCDefinition":
                            definition = self.values(flag)
        # Headers before revision 1004 do not have the definition.
        if definition is not None and isinstance(revision, int) and revision >= 1004:
            return _TICKS_V7 if definition == [127] else _TICKS_V8
        return _TICKS_V8 if self.version >= 8000 else _TICKS_V7

    def chunks(self, start: int, end: int) -> Iterator[bytes]:
        while start < end:
            data = self._read(start, min(_CHUNK, end - start))
            yield data
            start += len(data)


class _Copy:
    """Writes the nodes of a source to a new file, some of them changed.

    Nodes name the offset they end at, so every node after a change has to be
    written with new offsets.
    """

    def __init__(self, source: _Source, out: BinaryIO) -> None:
        self._source = source
        self._out = out
        source.allow_another_pass()

    def with_one_take(self, stack: _Stack, fill_takes: bool) -> None:
        source = self._source
        dropped = source.without(stack)
        removed = {kind: 0 for kind in _ANIMATION_KINDS}
        for dropped_id in dropped:
            removed[source.kinds[dropped_id]] += 1
        # The settings that name the take or its times: how each is written, and the new value.
        settings: dict[Any, tuple[Callable[[Any], bytes], Any]] = {
            b"TimeSpanStart": (_int64, stack.local[0]),
            b"TimeSpanStop": (_int64, stack.local[1]),
            b"ActiveAnimStackName": (_string, stack.name),
        }

        def lower_count(node: _Node, by: int) -> None:
            props = source.props(node)
            if node.name == b"Count" and by and len(props) == 5 and props[:1] == b"I":
                self._leaf(b"Count", 1, b"I" + struct.pack("<i", max(struct.unpack("<i", props[1:])[0] - by, 0)))
            else:
                self._node(node)

        def definition(node: _Node) -> None:
            kind = source.values(node)[:1] if node.name == b"ObjectType" else []
            by = removed.get(kind[0], 0) if kind else 0
            if by:
                self._changed(node, lambda child: lower_count(child, by))
            else:
                lower_count(node, sum(removed.values()))

        def setting(node: _Node) -> None:
            values = source.values(node)
            if not values or values[0] not in settings:
                self._node(node)
                return
            encode, new = settings[values[0]]
            *kept, old = values
            if (
                len(kept) != 4
                or not all(isinstance(value, bytes) for value in kept)
                or not isinstance(old, type(new))
                or source.props(node) != b"".join(map(_string, kept)) + encode(old)
            ):
                raise FbxParseError("malformed", node.start)
            if old != b"":
                old = new
            self._leaf(node.name, 5, b"".join(map(_string, kept)) + encode(old))

        def in_properties(node: _Node) -> None:
            if node.name == b"Properties70":
                self._changed(node, setting)
            else:
                self._node(node)

        def document(node: _Node) -> None:
            if node.name == b"Document":
                self._changed(node, in_properties)
            else:
                self._node(node)

        def animation_object(node: _Node) -> None:
            if node.name not in _ANIMATION_KINDS or source.object_id(node) not in dropped:
                self._node(node)

        def connection(node: _Node) -> None:
            if dropped.isdisjoint(source.connection(node) or ()):
                self._node(node)

        changes = {
            b"GlobalSettings": in_properties,
            b"Documents": document,
            b"Definitions": definition,
            b"Objects": animation_object,
            b"Connections": connection,
        }
        self._start()
        for node in source.roots:
            if node.name in changes:
                self._changed(node, changes[node.name])
            elif node.name != b"Takes":
                self._node(node)
        if fill_takes:
            self._takes([stack], stack.name)
        else:
            self._takes([], b"")
        self._finish()

    def with_all_takes(self) -> None:
        source = self._source
        names = [stack.name for stack in source.stacks]
        self._start()
        current = b""
        for node in source.roots:
            if node.name == b"Takes":
                for child in source.children(node):
                    if child.name == b"Current":
                        current = (source.values(child) or [b""])[0]
            else:
                self._node(node)
        # A current take that does not exist hides the others from some hosts.
        if current not in names:
            active = self._active_stack()
            current = active if active in names else (names or [b""])[0]
        self._takes(source.stacks, current)
        self._finish()

    def _takes(self, stacks: list[_Stack], current: bytes) -> None:
        takes = self._begin(b"Takes", 0)
        self._leaf(b"Current", 1, _string(current))
        for stack in stacks:
            take = self._begin(b"Take", 1, _string(stack.name))
            self._leaf(b"FileName", 1, _string(stack.name + b".tak"))
            self._leaf(b"LocalTime", 2, b"".join(map(_int64, stack.local)))
            self._leaf(b"ReferenceTime", 2, b"".join(map(_int64, stack.reference)))
            self._end(*take)
        self._end(*takes)

    def _active_stack(self) -> Any:
        source = self._source
        for documents in source.roots:
            if documents.name != b"Documents":
                continue
            for document in source.children(documents):
                for block in source.children(document):
                    if block.name == b"Properties70":
                        for prop in source.children(block):
                            values = source.values(prop)
                            if len(values) == 5 and values[0] == b"ActiveAnimStackName":
                                return values[4]
        return None

    def _start(self) -> None:
        self._raw(0, len(_MAGIC) + 4)

    def _finish(self) -> None:
        """End the node list, then write the footer.

        Zeros in it place the version where a multiple of 16 bytes (Blender) or
        4 bytes more (Autodesk) come before it, so their number changes with
        the length of the nodes.
        """
        source, out = self._source, self._out
        out.write(bytes(source.header.size))
        # The version, 120 zeros and the end mark.
        tail = 4 + 120 + len(_FOOTER_END)
        if 16 + 5 + tail <= source.size - source.footer <= 16 + 20 + tail:
            footer = b"".join(source.chunks(source.footer, source.size))
            if footer.endswith(_FOOTER_END):
                out.write(footer[:16])
                out.write(bytes(5 + (source.size - tail - out.tell() - 5) % 16))
                out.write(footer[-tail:])
                return
        self._raw(source.footer, source.size)

    def _raw(self, start: int, end: int) -> None:
        for data in self._source.chunks(start, end):
            self._out.write(data)

    def _node(self, node: _Node, depth: int = 0) -> None:
        """Write ``node`` as it is, with the offsets of its new place."""
        if self._out.tell() == node.start:
            self._raw(node.start, node.end)
            return
        if depth > _MAX_DEPTH:
            raise FbxParseError("too_complex", node.start)
        self._changed(node, lambda child: self._node(child, depth + 1))

    def _changed(self, node: _Node, write: Callable[[_Node], None]) -> None:
        """Write ``node`` with the children that ``write`` writes."""
        start = self._begin(node.name, node.prop_count)
        self._raw(node.props, node.children)
        length = self._out.tell() - start[1]
        for child in self._source.children(node):
            write(child)
        self._end(start[0], start[1], length, node.children < node.end)

    def _leaf(self, name: bytes, count: int, props: bytes) -> None:
        self._end(*self._begin(name, count, props), block=False)

    def _begin(self, name: bytes, count: int, props: bytes = b"") -> tuple[int, int, int]:
        start = self._out.tell()
        # The end and the length of the properties are filled in later.
        self._out.write(self._source.header.pack(0, count, 0, len(name)))
        self._out.write(name)
        self._out.write(props)
        return start, start + self._source.header.size + len(name), len(props)

    def _end(self, start: int, props: int, length: int, block: bool = True) -> None:
        out, header = self._out, self._source.header
        if block:
            out.write(bytes(header.size))
        end = out.tell()
        if header.size == 13 and end >= 1 << 32:
            raise FbxParseError("too_large", start)
        out.seek(start)
        _, count, _, name_length = header.unpack(out.read(header.size))
        out.seek(start)
        out.write(header.pack(end, count, length, name_length))
        out.seek(end)


def _string(value: bytes) -> bytes:
    return b"S" + struct.pack("<I", len(value)) + value


def _int64(value: int) -> bytes:
    return b"L" + struct.pack("<q", value)
