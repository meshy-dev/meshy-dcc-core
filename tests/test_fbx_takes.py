"""The FBX take reader, on small files built here."""

from __future__ import annotations

import errno
import io
import os
from pathlib import Path
import struct
import tracemalloc
import zlib

import pytest

from meshy_dcc_core import fbx_takes
from meshy_dcc_core.fbx_takes import FbxParseError
from meshy_dcc_core.fbx_takes import list_takes
from meshy_dcc_core.fbx_takes import split_takes
from meshy_dcc_core.fbx_takes import write_takes_patched

SECOND = 46186158000
MAGIC = b"Kaydara FBX Binary  \x00\x1a\x00"
FOOTER_ID = b"\xfa\xbc\xab\x09\xd0\xc8\xd4\x66\xb1\x76\xfb\x83\x1c\xf7\x26\x7e"
FOOTER_END = b"\xf8\x5a\x8c\x6a\xde\xf5\xd9\x7e\xec\xe9\x0c\xe3\x75\x8f\x29\x0b"

VERSIONS = pytest.mark.parametrize("version", [7400, 7500, 7700])


class Raw(bytes):
    """A property already encoded."""


def prop(value):
    if isinstance(value, Raw):
        return bytes(value)
    if isinstance(value, bytes):
        return b"S" + struct.pack("<I", len(value)) + value
    if isinstance(value, float):
        return b"D" + struct.pack("<d", value)
    return b"L" + struct.pack("<q", value)


def int32(value):
    return Raw(b"I" + struct.pack("<i", value))


def floats(values):
    data = zlib.compress(struct.pack(f"<{len(values)}f", *values))
    return Raw(b"f" + struct.pack("<III", len(values), 1, len(data)) + data)


def node(name, *props, children=None):
    return (name, props, children)


def setting(name, kind, value):
    return node(b"P", name, kind, b"", b"", value)


def encode(version, roots, version_at=0):
    """Write a file whose footer has its version ``version_at`` bytes past a multiple of 16."""
    header = struct.Struct("<QQQB" if version >= 7500 else "<IIIB")
    out = bytearray(MAGIC + struct.pack("<I", version))

    def emit(item):
        name, props, children = item
        start = len(out)
        out.extend(bytes(header.size) + name)
        data = b"".join(prop(value) for value in props)
        out.extend(data)
        if children is not None:
            for child in children:
                emit(child)
            out.extend(bytes(header.size))
        header.pack_into(out, start, len(out), len(props), len(data), len(name))

    for item in roots:
        emit(item)
    out.extend(bytes(header.size) + FOOTER_ID + bytes(4 - version_at))
    out.extend(bytes(16 - len(out) % 16 + version_at) + struct.pack("<I", version) + bytes(120) + FOOTER_END)
    return bytes(out)


def decode(data):
    """Read a whole file into the shape ``node`` builds, properties as bytes."""
    version = struct.unpack_from("<I", data, 23)[0]
    header = struct.Struct("<QQQB" if version >= 7500 else "<IIIB")

    def read(offset):
        end, count, length, name_length = header.unpack_from(data, offset)
        if end == 0:
            return None, offset + header.size
        at = offset + header.size + name_length
        name, props = data[at - name_length : at], data[at : at + length]
        at += length
        children = None if at == end else []
        while at < end:
            child, at = read(at)
            if child is not None:
                children.append(child)
        assert at == end
        return (name, count, props, children), end

    roots, offset = [], 27
    while True:
        item, offset = read(offset)
        if item is None:
            return roots, data[offset:]
        roots.append(item)


def section(roots, *path):
    found = (None, 0, b"", roots)
    for name in path:
        found = next(child for child in found[3] if child[0] == name)
    return found


def object_ids(roots, name):
    return [struct.unpack_from("<q", item[2], 1)[0] for item in section(roots, b"Objects")[3] if item[0] == name]


# One stack is 100, 200, ...; its layer, curve node and curve follow.
def rig(
    names,
    version=7400,
    takes=(),
    extra_objects=(),
    extra_links=(),
    header=(),
    settings=(),
    revision=1003,
    timed=True,
    version_at=0,
):
    objects = [
        node(b"Geometry", 1, b"mesh\x00\x01Geometry", b"Mesh", children=[node(b"Vertices", floats([1.0, 2.0]))]),
        node(b"Model", 2, b"hip\x00\x01Model", b"LimbNode"),
        node(b"Deformer", 3, b"skin\x00\x01Deformer", b"Skin", children=[node(b"Weights", floats([0.5]))]),
    ]
    links = [node(b"C", b"OO", 1, 2), node(b"C", b"OO", 3, 1), node(b"C", b"OO", 2, 0)]
    for index, name in enumerate(names):
        stack = 100 * (index + 1)
        times = [
            setting(b"LocalStart", b"KTime", index * SECOND),
            setting(b"LocalStop", b"KTime", (index + 2) * SECOND),
            setting(b"ReferenceStart", b"KTime", index * SECOND),
            setting(b"ReferenceStop", b"KTime", (index + 3) * SECOND),
        ]
        times = times if timed else []
        objects += [
            node(
                b"AnimationStack", stack, name + b"\x00\x01AnimStack", children=[node(b"Properties70", children=times)]
            ),
            node(b"AnimationLayer", stack + 1, name + b"\x00\x01AnimLayer", b""),
            node(b"AnimationCurveNode", stack + 2, b"T\x00\x01AnimCurveNode", b""),
            node(b"AnimationCurve", stack + 3, b"", children=[node(b"KeyValueFloat", floats([float(stack), 1.0]))]),
        ]
        links += [
            node(b"C", b"OO", stack, 0),
            node(b"C", b"OO", stack + 1, stack),
            node(b"C", b"OO", stack + 2, stack + 1),
            node(b"C", b"OP", stack + 2, 2, b"Lcl Translation"),
            node(b"C", b"OP", stack + 3, stack + 2, b"d|X"),
        ]
    count = len(names)
    return encode(version, [
        node(b"FBXHeaderExtension", children=[node(b"FBXHeaderVersion", int32(revision)), *header]),
        node(b"GlobalSettings", children=[node(b"Properties70", children=[
            setting(b"TimeSpanStart", b"KTime", 0),
            setting(b"TimeSpanStop", b"KTime", 9 * SECOND),
            setting(b"UnitScaleFactor", b"double", 1.0),
            *settings,
        ])]),
        node(b"Documents", children=[node(b"Document", 9, b"", b"Scene", children=[node(b"Properties70", children=[
            setting(b"ActiveAnimStackName", b"KString", names[0] if names else b""),
        ])])]),
        node(b"Definitions", children=[
            node(b"Count", int32(3 + 4 * count)),
            node(b"ObjectType", b"Model", children=[node(b"Count", int32(1))]),
            node(b"ObjectType", b"AnimationStack", children=[node(b"Count", int32(count))]),
            node(b"ObjectType", b"AnimationCurve", children=[node(b"Count", int32(count))]),
        ]),
        node(b"Objects", children=[*objects, *extra_objects]),
        node(b"Connections", children=[*links, *extra_links]),
        node(b"Takes", children=[node(b"Current", names[0] if takes else b""), *takes]),
    ], version_at)  # fmt: skip


@pytest.fixture
def model(tmp_path):
    def write(data):
        path = tmp_path / "model.fbx"
        path.write_bytes(data)
        return path

    return write


def file_names(folder):
    return [path.name for path in folder.iterdir()]


def reason(path):
    with pytest.raises(FbxParseError) as caught:
        list_takes(path)
    return caught.value.reason


class TestListTakes:
    @VERSIONS
    def test_names_and_times_come_from_the_stacks(self, model, version):
        takes = list_takes(model(rig([b"Walking", "跑步".encode()], version)))
        assert [(t.index, t.name, t.start, t.stop) for t in takes] == [
            (0, "Walking", 0.0, 2.0),
            (1, "跑步", 1.0, 3.0),
        ]

    def test_a_model_without_animation_has_no_takes(self, model):
        assert list_takes(model(rig([]))) == []

    @pytest.mark.parametrize(
        ("version", "revision", "definition", "ticks"),
        [
            (7700, 1004, 127, SECOND),
            (7700, 1004, 0, 141120000),
            # Headers before 1004 do not have the definition.
            (7700, 1003, 0, SECOND),
            (8000, 1004, None, 141120000),
        ],
    )
    def test_newer_files_may_count_time_in_other_units(self, model, version, revision, definition, ticks):
        flags = [] if definition is None else [node(b"OtherFlags", children=[node(b"TCDefinition", int32(definition))])]
        takes = list_takes(model(rig([b"Walk"], version, header=flags, revision=revision)))
        assert takes[0].stop == 2 * SECOND / ticks

    def test_times_given_only_in_the_takes_section_are_read(self, model, tmp_path):
        times = [
            node(b"LocalTime", SECOND, 3 * SECOND),
            node(b"ReferenceTime", 0, 4 * SECOND),
        ]
        path = model(rig([b"Walk", b"Run"], takes=[node(b"Take", b"Run", children=times)], timed=False))
        assert [(t.start, t.stop) for t in list_takes(path)] == [(0.0, 0.0), (1.0, 3.0)]
        write_takes_patched(path, tmp_path / "out.fbx")
        run = section(decode((tmp_path / "out.fbx").read_bytes())[0], b"Takes")[3][2]
        assert [child[2] for child in run[3][1:]] == [prop(SECOND) + prop(3 * SECOND), prop(0) + prop(4 * SECOND)]

    @pytest.mark.parametrize("data", [b"", b"; FBX 7.4.0 project file\nObjects: {\n}\n", b"glTF\x02\x00\x00\x00"])
    def test_a_file_that_is_not_binary_fbx_is_none(self, model, data):
        assert list_takes(model(data)) is None

    def test_a_missing_file_is_an_os_error(self, tmp_path):
        with pytest.raises(FileNotFoundError):
            list_takes(tmp_path / "missing.fbx")

    def test_repr_and_errors_leave_the_name_out(self, model):
        path = model(rig([b"secret dance"]))
        assert "secret" not in repr(list_takes(path))
        path.write_bytes(path.read_bytes()[:-400])
        with pytest.raises(FbxParseError) as caught:
            list_takes(path)
        assert "secret" not in str(caught.value) and str(path) not in str(caught.value)


class TestDamagedFiles:
    def test_an_old_version_is_refused(self, model):
        assert reason(model(MAGIC + struct.pack("<I", 6100) + bytes(200))) == "unsupported_version"

    @VERSIONS
    def test_a_file_cut_anywhere_never_reads_as_whole(self, model, version):
        data = rig([b"Walk", b"Run"], version)
        nodes_end = len(data) - len(decode(data)[1])
        path = model(data)
        for length in range(23, nodes_end, 7):
            path.write_bytes(data[:length])
            assert reason(path) in ("truncated", "malformed"), length

    @pytest.mark.parametrize("byte", [b"\xff", b"I"])
    @VERSIONS
    def test_any_changed_byte_is_read_or_refused(self, model, version, byte):
        data = rig([b"Walk", b"Run"], version)
        path = model(data)
        out = path.with_name("out.fbx")
        # "I" makes an integer of a property that says it is something else.
        changed = (
            range(23, len(data), 3) if byte == b"\xff" else [at for at in range(27, len(data)) if data[at] in b"SLDf"]
        )
        for at in changed:
            path.write_bytes(data[:at] + byte + data[at + 1 :])
            try:
                with split_takes(path, path.parent) as copies:
                    written = [copy for _, copy in _reading(copies)]
                write_takes_patched(path, out)
                out.unlink()
            except FbxParseError:
                continue
            finally:
                assert file_names(path.parent) == ["model.fbx"]
            # What is copied can be copied again.
            for copy in written:
                path.write_bytes(copy)
                with split_takes(path, path.parent) as copies:
                    assert len(list(copies)) == 1

    def test_a_node_that_ends_outside_its_parent_is_refused(self, model):
        data = bytearray(rig([b"Walk"]))
        # The first root's first child.
        child = 27 + 13 + len(b"FBXHeaderExtension")
        struct.pack_into("<I", data, child, len(data) - 1)
        with pytest.raises(FbxParseError) as caught, split_takes(model(bytes(data))) as copies:
            list(copies)
        assert caught.value.reason == "malformed"

    def test_a_node_that_ends_before_it_starts_is_refused(self, model):
        data = bytearray(rig([b"Walk"]))
        struct.pack_into("<I", data, 27, 5)
        assert reason(model(bytes(data))) == "malformed"

    def test_deep_nesting_is_refused(self, model):
        deep = node(b"N", children=[])
        for _ in range(200):
            deep = node(b"N", children=[deep])
        # Behind the dropped stacks, so a copy has to walk it.
        path = model(rig([b"Walk", b"Run"], extra_objects=[deep]))
        assert len(list_takes(path)) == 2
        with pytest.raises(FbxParseError) as caught, split_takes(path, path.parent) as copies:
            list(copies)
        assert caught.value.reason == "too_complex"
        assert file_names(path.parent) == ["model.fbx"]

    def test_a_file_of_too_many_nodes_is_refused(self, model, monkeypatch):
        path = model(rig([b"Walk"]))
        monkeypatch.setattr(fbx_takes, "_MAX_NODES", 20)
        assert reason(path) == "too_complex"

    @pytest.mark.parametrize(
        ("name", "props"),
        [
            (b"TimeSpanStart", [b"KTime", b"Time", b"", int32(5)]),
            (b"TimeSpanStop", [b"KTime", b"Time", b"", Raw(b"Y\x05\x00")]),
            (b"TimeSpanStop", [b"KTime", b"Time", b"", Raw(b"C\x01")]),
            (b"TimeSpanStart", [b"KTime", b"Time", b"", 1.0]),
            (b"TimeSpanStart", [b"KTime", b"Time", b"", b"5"]),
            (b"TimeSpanStart", [b"KTime", int32(0), b"", 5]),
            (b"TimeSpanStart", [b"KTime", b"Time", 5]),
            (b"ActiveAnimStackName", [int32(0), b"", b"", b"Walk"]),
            (b"ActiveAnimStackName", [b"KString", b"", int32(0), b"Walk"]),
            (b"ActiveAnimStackName", [b"KString", b"", b"", int32(5)]),
            (b"ActiveAnimStackName", [b"KString", b"", b"", int32(0)]),
        ],
    )
    def test_a_setting_that_a_copy_changes_has_to_be_well_formed(self, model, name, props):
        path = model(rig([b"Walk", b"Run"], settings=[node(b"P", name, *props)]))
        with pytest.raises(FbxParseError) as caught, split_takes(path, path.parent) as copies:
            list(copies)
        assert caught.value.reason == "malformed"
        assert file_names(path.parent) == ["model.fbx"]

    def test_a_huge_property_where_a_name_belongs_is_refused(self, model):
        assert reason(model(rig([b"x" * (2 << 20)]))) == "malformed"

    def test_an_array_that_claims_to_unpack_to_gigabytes_is_only_copied(self, model):
        bomb = Raw(b"d" + struct.pack("<III", 0xFFFFFFFF, 1, 4) + b"\x78\x9c\x00\x00")
        path = model(
            rig([b"Walk", b"Run"], extra_objects=[node(b"Geometry", 7, b"", b"", children=[node(b"V", bomb)])])
        )
        with split_takes(path) as copies:
            for _, copy in copies:
                assert bomb in Path(copy).read_bytes()


class TestSplitTakes:
    @VERSIONS
    def test_each_copy_holds_one_take_and_the_whole_rig(self, model, version):
        path = model(rig([b"Walk", b"Run", b"Jump"], version))
        source, footer = decode(path.read_bytes())
        with split_takes(path) as copies:
            for index, (take, copy) in enumerate(copies):
                roots, copied_footer = decode(Path(copy).read_bytes())
                stack = 100 * (index + 1)
                assert [t.name for t in list_takes(copy)] == [take.name]
                assert object_ids(roots, b"AnimationStack") == [stack]
                kept = {0, 1, 2, 3, stack, stack + 1, stack + 2, stack + 3}
                expected = [o for o in section(source, b"Objects")[3] if struct.unpack_from("<q", o[2], 1)[0] in kept]
                assert section(roots, b"Objects")[3] == expected
                links = [struct.unpack_from("<xqxq", c[2], 7) for c in section(roots, b"Connections")[3]]
                assert len(links) == 8 and all(set(link) <= kept for link in links)
                assert copied_footer.strip(b"\x00")[-20:] == footer.strip(b"\x00")[-20:]
                assert Path(copy).stat().st_size % 16 == len(path.read_bytes()) % 16

    def test_the_copy_says_what_it_holds(self, model):
        with split_takes(model(rig([b"Walk", b"Run"]))) as copies:
            _, copy = list(_reading(copies))[1]
        roots = decode(copy)[0]
        counts = [struct.unpack("<xi", section(roots, b"Definitions", b"Count")[2])[0]]
        counts += [struct.unpack("<xi", t[3][0][2])[0] for t in section(roots, b"Definitions")[3][1:]]
        assert counts == [7, 1, 1, 1]
        spans = section(roots, b"GlobalSettings", b"Properties70")[3]
        assert [struct.unpack("<q", item[2][-8:])[0] for item in spans[:2]] == [SECOND, 3 * SECOND]
        active = section(roots, b"Documents", b"Document", b"Properties70", b"P")
        assert active[2].endswith(prop(b"Run"))

    @pytest.mark.parametrize("listed", [False, True])
    @pytest.mark.parametrize("fill", [False, True])
    def test_the_takes_section_lists_only_the_copied_take(self, model, listed, fill):
        takes = [node(b"Take", name, children=[node(b"FileName", name + b".tak")]) for name in (b"Walk", b"Run")]
        path = model(rig([b"Walk", b"Run"], takes=takes if listed else ()))
        with split_takes(path, fill_takes=fill) as copies:
            _, copy = list(_reading(copies))[1]
        found = [(name, props) for name, _, props, _ in section(decode(copy)[0], b"Takes")[3]]
        assert found == ([(b"Current", prop(b"Run")), (b"Take", prop(b"Run"))] if fill else [(b"Current", prop(b""))])

    def test_what_takes_share_and_what_no_take_uses_stays(self, model):
        shared = [node(b"AnimationCurve", 900, b"", b""), node(b"AnimationCurve", 901, b"", b"")]
        links = [node(b"C", b"OP", 900, 102, b"d|Y"), node(b"C", b"OP", 900, 202, b"d|Y")]
        with split_takes(model(rig([b"Walk", b"Run"], extra_objects=shared, extra_links=links))) as copies:
            for take, copy in copies:
                curves = object_ids(decode(Path(copy).read_bytes())[0], b"AnimationCurve")
                assert curves == [100 * (take.index + 1) + 3, 900, 901]

    def test_one_copy_exists_at_a_time_and_none_after(self, model, tmp_path):
        path = model(rig([b"secret walk", b"secret run"]))
        folder = tmp_path / "copies"
        folder.mkdir()
        with split_takes(path, folder) as copies:
            for take, copy in copies:
                name = Path(copy).name
                assert file_names(folder) == [name]
                assert name.startswith(f"take_{take.index + 1:03}_") and name.endswith(".fbx") and "secret" not in name
            assert file_names(folder) == []
        assert list(tmp_path.glob("*.fbx")) == [path]

    @pytest.mark.parametrize("stop", ["break", "raise"])
    def test_leaving_early_deletes_the_copy(self, model, tmp_path, stop):
        path = model(rig([b"Walk", b"Run"]))
        try:
            with split_takes(path, tmp_path) as copies:
                for _ in copies:
                    if stop == "raise":
                        raise RuntimeError("the import failed")
                    break
        except RuntimeError:
            pass
        assert file_names(tmp_path) == ["model.fbx"]

    def test_a_copy_the_host_still_reads_is_deleted_at_the_end(self, model, tmp_path, monkeypatch):
        path = model(rig([b"Walk", b"Run"]))
        unlink, held = os.unlink, []

        def locked(target, **kwargs):
            if held and target == held[0]:
                raise PermissionError(target)
            unlink(target, **kwargs)

        monkeypatch.setattr(fbx_takes.os, "unlink", locked)
        with split_takes(path, tmp_path) as copies:
            held.append(next(copies)[1])
            assert next(copies)[0].name == "Run"
            assert Path(held[0]).exists()
            del held[:]
        assert file_names(tmp_path) == ["model.fbx"]

    def test_an_ascii_file_says_so(self, model):
        with pytest.raises(FbxParseError) as caught, split_takes(model(b"; FBX 7.4.0 project file\n")):
            pass
        assert caught.value.reason == "not_binary"

    def test_large_files_are_not_read_into_memory(self, model, tmp_path):
        weight = 48 << 20
        mesh = node(b"Geometry", 7, b"", b"", children=[
            node(b"V", Raw(b"f" + struct.pack("<III", weight // 4, 0, weight) + bytes(weight))),
        ])  # fmt: skip
        path = model(rig([b"Walk", b"Run"], extra_objects=[mesh]))
        del mesh
        tracemalloc.start()
        try:
            with split_takes(path, tmp_path) as copies:
                assert sum(Path(copy).stat().st_size > weight for _, copy in copies) == 2
            write_takes_patched(path, tmp_path / "out.fbx")
            peak = tracemalloc.get_traced_memory()[1]
        finally:
            tracemalloc.stop()
        assert peak < 8 << 20


class TestWriteTakesPatched:
    @VERSIONS
    def test_the_takes_section_lists_every_take(self, model, tmp_path, version):
        path = model(rig([b"Walk", b"Run"], version))
        takes = write_takes_patched(path, tmp_path / "out.fbx")
        assert takes == list_takes(path) == list_takes(tmp_path / "out.fbx")
        before, _ = decode(path.read_bytes())
        data = (tmp_path / "out.fbx").read_bytes()
        after, _ = decode(data)
        assert after[:-1] == before[:-1]
        current, walk, run = section(after, b"Takes")[3]
        assert current[2] == prop(b"Walk")
        assert [walk[2], run[2]] == [prop(b"Walk"), prop(b"Run")]
        assert run[3] == [
            (b"FileName", 1, prop(b"Run.tak"), None),
            (b"LocalTime", 2, prop(SECOND) + prop(3 * SECOND), None),
            (b"ReferenceTime", 2, prop(SECOND) + prop(4 * SECOND), None),
        ]
        # Padded as a file written from scratch is.
        assert data[-144:] == path.read_bytes()[-144:]
        assert len(data) % 16 == len(path.read_bytes()) % 16

    @VERSIONS
    @pytest.mark.parametrize("version_at", [0, 4])
    @pytest.mark.parametrize("name", [b"Walk" + b"k" * extra for extra in range(0, 16, 5)])
    def test_the_footer_keeps_its_layout(self, model, tmp_path, version, version_at, name):
        path = model(rig([name], version, version_at=version_at))
        write_takes_patched(path, tmp_path / "out.fbx")
        with split_takes(path) as copies:
            written = [copy for _, copy in _reading(copies)] + [(tmp_path / "out.fbx").read_bytes()]
        for data in written:
            footer = decode(data)[1]
            assert footer.startswith(FOOTER_ID) and footer.endswith(
                struct.pack("<I", version) + bytes(120) + FOOTER_END
            )
            assert (len(data) - 140) % 16 == version_at
            assert 5 <= len(footer) - 16 - 140 <= 20

    def test_an_existing_file_is_not_overwritten(self, model):
        path = model(rig([b"Walk"]))
        before = path.read_bytes()
        with pytest.raises(FileExistsError):
            write_takes_patched(path, path)
        assert path.read_bytes() == before

    def test_a_disk_full_at_the_last_bytes_leaves_no_file(self, model, tmp_path, monkeypatch):
        path = model(rig([b"Walk"]))

        class FullDisk(io.FileIO):
            def write(self, data):
                if bytes(data).endswith(FOOTER_END):
                    raise OSError(errno.ENOSPC, "No space left on device")
                return super().write(data)

        def open_file(name, mode):
            return io.BufferedRandom(FullDisk(name, "x+")) if "x" in mode else open(name, mode)  # noqa: PTH123

        monkeypatch.setattr(fbx_takes, "open", open_file, raising=False)
        with pytest.raises(OSError, match="No space left"):
            write_takes_patched(path, tmp_path / "out.fbx")
        assert file_names(tmp_path) == ["model.fbx"]


def _reading(copies):
    for take, copy in copies:
        yield take, Path(copy).read_bytes()
