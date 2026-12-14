"""Runtime namespace discovery tools for DCC host interpreters (issue #426).

Provides four read-only MCP tools that let AI agents inspect the live DCC
Python namespace without burning tokens on web searches or relying on stale
training data:

- ``dcc_introspect__list_module`` — list exported names in a module
- ``dcc_introspect__signature``   — get the signature and docstring of a callable
- ``dcc_introspect__search``      — regex-search names across a module
- ``dcc_introspect__eval``        — evaluate a short read-only expression

All tools are registered with ``read_only_hint=True, idempotent_hint=True``
and hard-cap their output to avoid blowing the agent's context window.

Usage::

    from meshy_dcc_core.introspect import register_introspect_tools

    # Attach tools before server.start()
    register_introspect_tools(server, dcc_name="maya")

"""

from __future__ import annotations

import ast
import builtins
import contextlib
import functools
import importlib
import inspect
import logging
import re
import sys
import traceback
import types
from typing import Any
from typing import NoReturn

from meshy_dcc_core import json_loads
from meshy_dcc_core._tool_registration import ToolSpec
from meshy_dcc_core._tool_registration import register_tools
from meshy_dcc_core.constants import CATEGORY_INTROSPECT
from meshy_dcc_core.result_envelope import ToolResultEnvelope

logger = logging.getLogger(__name__)

# Hard output caps
_MAX_NAMES = 200  # max entries from list_module
_MAX_HITS = 50  # max hits from search
_DOC_MAX_CHARS = 800  # max chars for docstring truncation
_REPR_MAX_CHARS = 500  # max chars for eval repr
_EVAL_MAX_CHARS = 2_000
_EVAL_MAX_AST_NODES = 256
_EVAL_MAX_CONTAINER_ITEMS = 10_000
_EVAL_MAX_INT_BITS = 4_096

_SAFE_EVAL_BUILTINS: dict[str, Any] = {
    name: getattr(builtins, name)
    for name in (
        "abs",
        "all",
        "any",
        "bool",
        "dict",
        "float",
        "int",
        "len",
        "list",
        "max",
        "min",
        "range",
        "repr",
        "round",
        "set",
        "sorted",
        "str",
        "sum",
        "tuple",
        "type",
    )
}


class _UnsafeExpression(ValueError):
    """Raised when a purported read-only expression leaves the safe subset."""


def _constant_value(node: ast.AST) -> tuple[bool, Any]:
    if isinstance(node, ast.Constant):
        return True, node.value
    legacy_attribute = {
        "Num": "n",
        "Str": "s",
        "Bytes": "s",
        "NameConstant": "value",
    }.get(type(node).__name__)
    if legacy_attribute is not None:
        return True, getattr(node, legacy_attribute)
    return False, None


def _literal_int(node: ast.AST) -> int | None:
    is_constant, value = _constant_value(node)
    if is_constant and isinstance(value, int) and not isinstance(value, bool):
        return value
    if isinstance(node, ast.UnaryOp) and isinstance(node.op, (ast.UAdd, ast.USub)):
        operand = _literal_int(node.operand)
        if operand is not None:
            return operand if isinstance(node.op, ast.UAdd) else -operand
    return None


def _is_numeric_expression(node: ast.AST) -> bool:
    is_constant, value = _constant_value(node)
    if is_constant:
        return isinstance(value, (int, float, complex)) and not isinstance(value, bool)
    if isinstance(node, ast.UnaryOp):
        return isinstance(node.op, (ast.UAdd, ast.USub, ast.Invert)) and _is_numeric_expression(node.operand)
    if isinstance(node, ast.BinOp):
        return _is_numeric_expression(node.left) and _is_numeric_expression(node.right)
    return False


def _integer_bit_bound(node: ast.AST) -> int | None:
    value = _literal_int(node)
    if value is not None:
        return max(1, abs(value).bit_length())
    if isinstance(node, ast.UnaryOp) and isinstance(node.op, (ast.UAdd, ast.USub, ast.Invert)):
        return _integer_bit_bound(node.operand)
    if not isinstance(node, ast.BinOp):
        return None
    left = _integer_bit_bound(node.left)
    right = _integer_bit_bound(node.right)
    if left is None or right is None:
        return None
    if isinstance(node.op, (ast.Add, ast.Sub)):
        return max(left, right) + 1
    if isinstance(node.op, ast.Mult):
        return left + right
    if isinstance(node.op, ast.Pow):
        exponent = _literal_int(node.right)
        if exponent is not None and exponent >= 0:
            return left * exponent
        return None
    if isinstance(node.op, ast.LShift):
        shift = _literal_int(node.right)
        return left + shift if shift is not None and shift >= 0 else None
    if isinstance(node.op, ast.RShift):
        shift = _literal_int(node.right)
        return max(1, left - shift) if shift is not None and shift >= 0 else None
    if isinstance(node.op, (ast.FloorDiv, ast.Mod, ast.BitAnd, ast.BitOr, ast.BitXor)):
        return max(left, right)
    return None


class _ReadOnlyExpressionValidator(ast.NodeVisitor):
    """Validate the literal-only expression subset accepted by introspect_eval."""

    def __init__(self) -> None:
        self._materialized_items = 0

    def reject(self, node: ast.AST, reason: str) -> NoReturn:
        raise _UnsafeExpression(f"{reason} ({type(node).__name__})")

    def generic_visit(self, node: ast.AST) -> None:
        self.reject(node, "construct is not allowed")

    def visit_Expression(self, node: ast.Expression) -> None:
        self.visit(node.body)

    def visit_Constant(self, node: ast.Constant) -> None:
        self._validate_constant(node, node.value)

    def visit_Num(self, node: ast.AST) -> None:
        self._validate_constant(node, _constant_value(node)[1])

    def visit_Str(self, node: ast.AST) -> None:
        self._validate_constant(node, _constant_value(node)[1])

    def visit_Bytes(self, node: ast.AST) -> None:
        self._validate_constant(node, _constant_value(node)[1])

    def visit_NameConstant(self, node: ast.AST) -> None:
        self._validate_constant(node, _constant_value(node)[1])

    def _validate_constant(self, node: ast.AST, value: Any) -> None:
        if value is None or isinstance(value, (bool, float, complex)):
            return
        if isinstance(value, int):
            if abs(value).bit_length() > _EVAL_MAX_INT_BITS:
                self.reject(node, "integer literal exceeds the size limit")
            return
        if isinstance(value, (str, bytes)) and len(value) <= _EVAL_MAX_CHARS:
            return
        self.reject(node, "constant type or size is not allowed")

    def visit_List(self, node: ast.List) -> None:
        self._visit_values(node, node.elts)

    def visit_Tuple(self, node: ast.Tuple) -> None:
        self._visit_values(node, node.elts)

    def visit_Set(self, node: ast.Set) -> None:
        self._visit_values(node, node.elts)

    def _visit_values(self, node: ast.AST, values: list[ast.expr]) -> None:
        self._reserve_items(node, len(values))
        for value in values:
            self.visit(value)

    def _reserve_items(self, node: ast.AST, count: int) -> None:
        self._materialized_items += count
        if self._materialized_items > _EVAL_MAX_CONTAINER_ITEMS:
            self.reject(node, "expression exceeds the materialized-item limit")

    def visit_Dict(self, node: ast.Dict) -> None:
        self._reserve_items(node, len(node.keys))
        for key, value in zip(node.keys, node.values):
            if key is None:
                self.reject(node, "dictionary unpacking is not allowed")
            self.visit(key)
            self.visit(value)

    def visit_Name(self, node: ast.Name) -> None:
        if node.id not in _SAFE_EVAL_BUILTINS:
            self.reject(node, f"name {node.id!r} is not available")

    def visit_Call(self, node: ast.Call) -> None:
        if not isinstance(node.func, ast.Name) or node.func.id not in _SAFE_EVAL_BUILTINS:
            self.reject(node, "only direct calls to safe builtins are allowed")
        if len(node.args) + len(node.keywords) > _EVAL_MAX_CONTAINER_ITEMS:
            self.reject(node, "call exceeds the argument limit")
        allowed_keywords = {"reverse"} if node.func.id == "sorted" else set()
        for keyword in node.keywords:
            if keyword.arg is None or keyword.arg not in allowed_keywords:
                self.reject(keyword, f"keyword argument is not allowed for {node.func.id}")
            self.visit(keyword.value)
        for argument in node.args:
            self.visit(argument)
        if node.func.id == "range":
            self._validate_range(node)

    def _validate_range(self, node: ast.Call) -> None:
        values = [_literal_int(argument) for argument in node.args]
        if not 1 <= len(values) <= 3 or any(value is None for value in values):
            self.reject(node, "range arguments must be one to three integer literals")
        try:
            item_count = len(range(*values))  # type: ignore[arg-type]
        except (OverflowError, ValueError) as exc:
            raise _UnsafeExpression(f"invalid range: {exc}") from exc
        if item_count > _EVAL_MAX_CONTAINER_ITEMS:
            self.reject(node, "range exceeds the item limit")
        self._reserve_items(node, item_count)

    def visit_UnaryOp(self, node: ast.UnaryOp) -> None:
        if not isinstance(node.op, (ast.UAdd, ast.USub, ast.Not, ast.Invert)):
            self.reject(node, "unary operator is not allowed")
        self.visit(node.operand)

    def visit_BinOp(self, node: ast.BinOp) -> None:
        if not isinstance(
            node.op,
            (
                ast.Add,
                ast.Sub,
                ast.Mult,
                ast.Div,
                ast.FloorDiv,
                ast.Mod,
                ast.Pow,
                ast.BitAnd,
                ast.BitOr,
                ast.BitXor,
                ast.LShift,
                ast.RShift,
            ),
        ):
            self.reject(node, "binary operator is not allowed")
        self.visit(node.left)
        self.visit(node.right)
        if isinstance(node.op, (ast.Mult, ast.Pow, ast.LShift, ast.RShift)):
            self._validate_expanding_operation(node)
        bit_bound = _integer_bit_bound(node)
        if bit_bound is not None and bit_bound > _EVAL_MAX_INT_BITS:
            self.reject(node, "integer result exceeds the size limit")

    def _validate_expanding_operation(self, node: ast.BinOp) -> None:
        if not _is_numeric_expression(node.left) or not _is_numeric_expression(node.right):
            self.reject(node, "sequence expansion is not allowed")
        if isinstance(node.op, ast.Pow):
            exponent = _literal_int(node.right)
            base_bits = _integer_bit_bound(node.left)
            if exponent is None or not -1_000 <= exponent <= 1_000:
                self.reject(node, "power exponent must be a bounded integer literal")
            if exponent > 0 and base_bits is not None and base_bits * exponent > _EVAL_MAX_INT_BITS:
                self.reject(node, "power result exceeds the size limit")
        if isinstance(node.op, (ast.LShift, ast.RShift)):
            shift = _literal_int(node.right)
            if shift is None or not 0 <= shift <= _EVAL_MAX_INT_BITS:
                self.reject(node, "shift count must be a bounded integer literal")

    def visit_BoolOp(self, node: ast.BoolOp) -> None:
        if not isinstance(node.op, (ast.And, ast.Or)):
            self.reject(node, "boolean operator is not allowed")
        self._visit_values(node, node.values)

    def visit_Compare(self, node: ast.Compare) -> None:
        allowed = (ast.Eq, ast.NotEq, ast.Lt, ast.LtE, ast.Gt, ast.GtE, ast.Is, ast.IsNot, ast.In, ast.NotIn)
        if not all(isinstance(operator, allowed) for operator in node.ops):
            self.reject(node, "comparison operator is not allowed")
        self.visit(node.left)
        for comparator in node.comparators:
            self.visit(comparator)

    def visit_IfExp(self, node: ast.IfExp) -> None:
        self.visit(node.test)
        self.visit(node.body)
        self.visit(node.orelse)

    def visit_Subscript(self, node: ast.Subscript) -> None:
        self.visit(node.value)
        self.visit(node.slice)

    def visit_Index(self, node: ast.AST) -> None:
        self.visit(node.value)  # type: ignore[attr-defined]

    def visit_Slice(self, node: ast.Slice) -> None:
        for value in (node.lower, node.upper, node.step):
            if value is not None:
                self.visit(value)


# ── Core introspection helpers ────────────────────────────────────────────


# Namespaces whose members exist only behind attribute hooks. Blender builds
# ``bpy.ops`` operator groups and operators, and ``bpy.types`` RNA classes, on
# demand in ``__getattr__`` and lists them in ``__dir__``. Every other namespace
# is read without running hooks: a hook can do arbitrary work, for example
# ``ctypes.cdll.<name>`` loads a shared library into the DCC process. Maya's
# ``pymel`` and 3ds Max's ``pymxs.runtime`` stay out on purpose: these tools run
# on the server's request thread, not the host's main thread, and both hosts
# ship main-thread introspection tools for those namespaces.
_DYNAMIC_NAMESPACES = ("bpy.ops", "bpy.types")

# This package's facades export names through fixed lazy maps (see
# ``meshy_dcc_core._lazy``). Introspection imports a mapped source module
# directly instead of running the facade's ``__getattr__``.
_LAZY_EXPORT_MAPS = {
    "meshy_dcc_core": "_LAZY",
    "meshy_dcc_core.experimental": "_EXPERIMENTAL_LAZY",
    "meshy_dcc_core.skills_helper": "_LAZY_EXPORTS",
    "meshy_dcc_core._server": "_LAZY_EXPORTS",
}

# Members Python binds to a receiver when they are read from an instance.
_INSTANCE_METHOD_TYPES = (types.FunctionType, types.MethodDescriptorType, types.WrapperDescriptorType)

# Callables implemented by the interpreter: reading their metadata runs no Python code.
_PLAIN_CALLABLE_TYPES = (
    types.FunctionType,
    types.BuiltinFunctionType,
    types.MethodDescriptorType,
    types.WrapperDescriptorType,
    types.MethodWrapperType,
    types.ClassMethodDescriptorType,
)

# Class members that read a dunder attribute without running Python code.
_PLAIN_MEMBER_TYPES = (
    *_PLAIN_CALLABLE_TYPES,
    staticmethod,
    classmethod,
    types.GetSetDescriptorType,
    types.MemberDescriptorType,
)

_PLAIN_DOC_TYPES = (*_PLAIN_CALLABLE_TYPES, property, types.GetSetDescriptorType, types.MemberDescriptorType)

# Lookups made by inspect.signature and the source-file lookup it guards.
_SIGNATURE_METADATA = (
    "__class__",
    "__dict__",
    "__eq__",  # Older inspect versions compare callables with type and object.
    "__func__",
    "__getattr__",
    "__getattribute__",
    "__module__",
    "__name__",
    "__repr__",
    "__self__",
    "__signature__",
    "__text_signature__",
    "__wrapped__",
    "_partialmethod",
    "__partialmethod__",
)
_CLASS_SIGNATURE_ATTRIBUTES = (*_SIGNATURE_METADATA, "__init__", "__mro__", "__new__")
_CALLABLE_TYPE_SIGNATURE_ATTRIBUTES = (
    *_SIGNATURE_METADATA,
    "__annotate__",
    "__annotations__",
    "__call__",
    "__code__",
    "__defaults__",
    "__delete__",
    "__file__",
    "__get__",
    "__globals__",
    "__kwdefaults__",
    "__set__",
)


class _LazyExportError(AttributeError):
    """A mapped lazy export whose source module cannot be imported."""


def _is_dynamic_namespace(path: str) -> bool:
    return any(path == root or path.startswith(root + ".") for root in _DYNAMIC_NAMESPACES)


def _is_library_loader(obj: Any) -> bool:
    """Whether *obj* is a ``ctypes`` loader such as ``cdll`` or ``windll``."""
    loader_type = getattr(sys.modules.get("ctypes"), "LibraryLoader", None)
    return isinstance(loader_type, type) and issubclass(type(obj), loader_type)


def _is_class(obj: Any) -> bool:
    return issubclass(type(obj), type)


def _is_module(obj: Any) -> bool:
    return issubclass(type(obj), types.ModuleType)


def _static_mro(klass: type) -> tuple[type, ...]:
    return type.__dict__["__mro__"].__get__(klass)


def _class_dict(klass: type) -> Any:
    return type.__dict__["__dict__"].__get__(klass)


def _static_has(klass: type, name: str) -> bool:
    return any(name in _class_dict(base) for base in _static_mro(klass))


def _type_name(obj: Any) -> str:
    return type.__dict__["__name__"].__get__(type(obj))


def _own_dict(obj: Any) -> dict[str, Any]:
    """Return *obj*'s instance dict without running a ``__dict__`` property.

    Like :func:`inspect.getattr_static`, the dict is read only when the first
    ``__dict__`` entry in the type's MRO is the interpreter's own descriptor.
    """
    for klass in _static_mro(type(obj)):
        entry = _class_dict(klass).get("__dict__")
        if entry is None:
            continue
        if not (
            (type(entry) is types.GetSetDescriptorType or type(entry) is types.MemberDescriptorType)
            and entry.__name__ == "__dict__"
            and entry.__objclass__ is klass
        ):
            return {}
        break
    try:
        found = object.__getattribute__(obj, "__dict__")
    except AttributeError:
        return {}
    return found if type(found) is dict else {}


def _type_hook_free(kind: type, names: tuple[str, ...], *, instance_hooks: bool = True) -> bool:
    """Whether reading *names* through *kind* runs no Python-level hook.

    *instance_hooks* also counts ``__getattr__`` and ``__getattribute__``,
    which apply to instances of *kind* but not to *kind* itself.
    """
    for klass in _static_mro(kind):
        members = _class_dict(klass)
        for name in names:
            if name not in members:
                continue
            value = members[name]
            value_type = type(value)
            if name in ("__getattr__", "__getattribute__"):
                if instance_hooks and value_type is not types.WrapperDescriptorType:
                    return False
                continue
            if any(value_type is plain for plain in _PLAIN_MEMBER_TYPES):
                if value_type is classmethod and type(value.__func__) is not types.FunctionType:
                    return False
                continue
            if _static_has(value_type, "__get__"):
                return False
    return True


def _hook_free(obj: Any) -> bool:
    """Check for hooks on attributes that :mod:`inspect` reads for a signature.

    Signature inspection can still consult extension metadata and formatting can
    call ``repr`` on defaults or annotations.
    """
    kind = type(obj)
    if kind is types.MethodType:
        return _hook_free(obj.__func__) and _hook_free(obj.__self__)
    if kind is functools.partial:
        return _hook_free(obj.func)
    if any(kind is plain for plain in _PLAIN_CALLABLE_TYPES):
        return True
    if _is_class(obj):
        return _type_hook_free(kind, (*_CLASS_SIGNATURE_ATTRIBUTES, "__call__")) and _type_hook_free(
            obj, _CLASS_SIGNATURE_ATTRIBUTES, instance_hooks=False
        )
    return _type_hook_free(kind, _CALLABLE_TYPE_SIGNATURE_ATTRIBUTES) and _type_hook_free(
        type(kind), _CALLABLE_TYPE_SIGNATURE_ATTRIBUTES
    )


def _wrapped_chain_hook_free(obj: Any) -> bool:
    """Whether every object :func:`inspect.unwrap` would visit is hook-free."""
    seen = set()
    while id(obj) not in seen:
        seen.add(id(obj))
        if type(obj) is types.MethodType:
            obj = obj.__func__
        try:
            obj = inspect.getattr_static(obj, "__wrapped__")
        except AttributeError:
            return True
        if not _hook_free(obj):
            return False
    return True


def _lazy_export_source(namespace: Any, name: str) -> str | None:
    """Return the source module this package's lazy map gives for *name*."""
    if not _is_module(namespace):
        return None
    attrs = _own_dict(namespace)
    module_name = attrs.get("__name__")
    map_name = _LAZY_EXPORT_MAPS.get(module_name) if type(module_name) is str else None
    exports = (
        attrs.get(map_name)
        if map_name is not None and type(module_name) is str and sys.modules.get(module_name) is namespace
        else None
    )
    source = exports.get(name) if type(exports) is dict else None
    return source if type(source) is str and source.startswith("meshy_dcc_core.") and source != module_name else None


def _binds_receiver(namespace: Any, name: str, value: Any) -> bool:
    """Whether ``getattr(namespace, name)`` would bind *value* to a receiver."""
    if _is_module(namespace):
        return False
    is_class = _is_class(namespace)
    if not is_class and name in _own_dict(namespace):
        return False
    kind = type(value)
    if kind is classmethod or kind is types.ClassMethodDescriptorType:
        return True
    if not any(kind is method_type for method_type in _INSTANCE_METHOD_TYPES):
        return False
    if is_class:
        # Found on the metaclass rather than the class: bound to the class.
        return not any(name in _class_dict(klass) for klass in _static_mro(namespace))
    return True


def _static_member(namespace: Any, name: str, *, load_lazy: bool) -> tuple[Any, bool]:
    """Read *name* without running hooks; also say whether Python would bind it."""
    try:
        value = inspect.getattr_static(namespace, name)
    except AttributeError:
        source = _lazy_export_source(namespace, name) if load_lazy else None
        if source is None:
            raise
        try:
            module = importlib.import_module(source)
        except Exception as exc:
            raise _LazyExportError(f"Cannot load lazy export '{name}' from '{source}': {exc}") from exc
        return _static_member(module, name, load_lazy=False)
    bound = _binds_receiver(namespace, name, value)
    if type(value) is staticmethod or type(value) is classmethod:
        value = value.__func__
    return value, bound


def _member(namespace: Any, path: str, name: str, *, load_lazy: bool = True) -> tuple[Any, bool]:
    """Read *name* from the namespace at *path*, running hooks only in dynamic namespaces."""
    if _is_dynamic_namespace(path):
        return getattr(namespace, name), False
    return _static_member(namespace, name, load_lazy=load_lazy)


def _read_optional(namespace: Any, path: str, name: str) -> Any:
    try:
        return _member(namespace, path, name, load_lazy=False)[0]
    except AttributeError:
        return None


def _signature_text(name: str, obj: Any, bound: bool, *, dynamic: bool) -> str:
    try:
        signature = inspect.signature(obj, follow_wrapped=dynamic or _wrapped_chain_hook_free(obj))
    except (ValueError, TypeError):
        return f"{name}(...)"
    parameters = list(signature.parameters.values())
    if (
        bound
        and parameters
        and parameters[0].kind in (parameters[0].POSITIONAL_ONLY, parameters[0].POSITIONAL_OR_KEYWORD)
    ):
        signature = signature.replace(parameters=parameters[1:])
    return f"{name}{signature}"


def _doc(obj: Any, *, dynamic: bool) -> str:
    """Read a stored docstring without descriptor binding outside Blender's dynamic namespaces."""
    if dynamic:
        return inspect.getdoc(obj) or ""
    if type(obj) is types.MethodType:
        obj = obj.__func__
    if any(type(obj) is plain for plain in _PLAIN_DOC_TYPES):
        doc = obj.__doc__
    else:
        doc = inspect.getattr_static(obj, "__doc__", None)
        if doc is None and _is_class(obj):
            for base in _static_mro(obj)[1:]:
                doc = _class_dict(base).get("__doc__")
                if type(doc) is str:
                    break
    return inspect.cleandoc(doc) if type(doc) is str else ""


def _static_dir(namespace: Any) -> list[str]:
    """Return what ``dir()`` lists by default, without calling a custom ``__dir__``."""
    names = set() if _is_class(namespace) else set(_own_dict(namespace))
    for klass in _static_mro(namespace if _is_class(namespace) else type(namespace)):
        names.update(_class_dict(klass))
    return sorted(name for name in names if type(name) is str)


def _declared_exports(namespace: Any) -> list[str] | None:
    """Return a module's ``__all__`` when it is a list or tuple of strings."""
    if not _is_module(namespace):
        return None
    exported = _own_dict(namespace).get("__all__")
    if (type(exported) is list or type(exported) is tuple) and all(type(item) is str for item in exported):
        return list(exported)
    return None


def _export_names(namespace: Any, path: str) -> list[str]:
    """Return the public names of a module or object namespace without running hooks."""
    exported = _declared_exports(namespace)
    if exported is not None:
        return exported
    names = dir(namespace) if _is_dynamic_namespace(path) else _static_dir(namespace)
    return [item for item in names if not item.startswith("_")]


def _is_data_descriptor(value: Any) -> bool:
    kind = type(value)
    return not _is_class(value) and (_static_has(kind, "__set__") or _static_has(kind, "__delete__"))


def _resolve_namespace(name: str) -> tuple[Any, str | None]:
    """Resolve a module or an attribute namespace rooted in a module.

    Outside :data:`_DYNAMIC_NAMESPACES`, namespace members are read statically.
    Imports still run module initialization and can probe a package's
    ``__path__``. ``ctypes`` library loaders are refused.
    """
    parts = name.split(".")
    if not all(part.isidentifier() for part in parts):
        return None, _invalid_name(name)

    for end in range(len(parts), 0, -1):
        prefix = ".".join(parts[:end])
        try:
            namespace = importlib.import_module(prefix)
        except ModuleNotFoundError as exc:
            if end > 1 and exc.name and (exc.name == prefix or prefix.startswith(exc.name + ".")):
                continue
            return None, f"Cannot import module '{prefix}': {exc}"
        except Exception as exc:
            return None, f"Error importing module '{prefix}': {exc}"

        for depth in range(end, len(parts) + 1):
            path = ".".join(parts[:depth])
            if _is_library_loader(namespace):
                return None, f"Refusing to inspect ctypes library loader '{path}'"
            if depth == len(parts):
                return namespace, None
            parent = namespace
            try:
                namespace = _member(parent, path, parts[depth])[0]
            except Exception as exc:
                return None, f"Cannot resolve namespace '{name}': {exc}"
            if (
                not _is_dynamic_namespace(path)
                and not _is_class(parent)
                and not _is_module(parent)
                and _is_data_descriptor(namespace)
            ):
                return None, f"Cannot resolve namespace '{name}': '{parts[depth]}' is computed on access"

    return None, f"Cannot import module '{name}'"


def _invalid_name(name: str) -> str:
    return f"Expected a dotted Python name, got {name!r}"


def introspect_list_module(module_name: str, *, limit: int = _MAX_NAMES) -> dict[str, Any]:
    """Return exported names from a module or namespace.

    Parameters
    ----------
    module_name:
        Dotted Python name (e.g. ``"maya.cmds"`` or ``"bpy.ops.object"``).
    limit:
        Maximum number of names to return (default :data:`_MAX_NAMES`).

    Returns
    -------
    dict
        ``{"names": [...], "count": N, "truncated": bool}``

    """
    mod, err = _resolve_namespace(module_name)
    if err:
        return ToolResultEnvelope(success=False, message=err).to_dict()

    names = sorted(_export_names(mod, module_name))
    truncated = len(names) > limit
    return ToolResultEnvelope.ok(
        f"{len(names)} names in {module_name}" + (" (truncated)" if truncated else ""),
        module=module_name,
        names=names[:limit],
        count=len(names),
        truncated=truncated,
    ).to_dict()


def introspect_signature(qualname: str) -> dict[str, Any]:
    """Return signature and docstring for *qualname*.

    Parameters
    ----------
    qualname:
        Fully-qualified name such as ``"maya.cmds.polyCube"`` or
        ``"bpy.ops.object.join"``.

    Returns
    -------
    dict
        ``{"signature": str, "doc": str, "source_file": str|None}``

    """
    parts = qualname.rsplit(".", 1)
    if len(parts) == 1:
        module_name, attr = "builtins", parts[0]
    else:
        module_name, attr = parts

    if not attr.isidentifier():
        return ToolResultEnvelope(success=False, message=_invalid_name(qualname)).to_dict()
    mod, err = _resolve_namespace(module_name)
    if err:
        return ToolResultEnvelope(success=False, message=err).to_dict()

    try:
        obj, bound = _member(mod, module_name, attr)
    except _LazyExportError as exc:
        return ToolResultEnvelope(success=False, message=str(exc)).to_dict()
    except AttributeError:
        if attr in (_declared_exports(mod) or ()):
            message = f"'{attr}' is a lazy export of '{module_name}'; static introspection does not load it"
        else:
            message = f"'{attr}' not found in '{module_name}'"
        return ToolResultEnvelope(success=False, message=message).to_dict()
    if obj is None:
        return ToolResultEnvelope(success=False, message=f"'{attr}' not found in '{module_name}'").to_dict()
    if _is_library_loader(obj):
        return ToolResultEnvelope(
            success=False, message=f"Refusing to inspect ctypes library loader '{qualname}'"
        ).to_dict()

    # Outside dynamic namespaces, objects whose metadata sits behind hooks get
    # a placeholder signature and only a docstring stored as text.
    dynamic = _is_dynamic_namespace(module_name)
    plain = dynamic or _hook_free(obj)
    sig_str = _signature_text(attr, obj, bound, dynamic=dynamic) if plain else f"{attr}(...)"

    doc = _doc(obj, dynamic=dynamic)
    if len(doc) > _DOC_MAX_CHARS:
        doc = doc[:_DOC_MAX_CHARS] + "\n...(truncated)"

    source_file: str | None = None
    if plain:
        with contextlib.suppress(TypeError, OSError):
            source_file = inspect.getfile(obj)

    return ToolResultEnvelope.ok(
        f"Signature for {qualname}",
        qualname=qualname,
        signature=sig_str,
        doc=doc,
        source_file=source_file,
        kind=_type_name(obj),
    ).to_dict()


def introspect_search(
    pattern: str,
    module_name: str,
    *,
    limit: int = _MAX_HITS,
) -> dict[str, Any]:
    """Regex-search exported names in a module or namespace.

    Parameters
    ----------
    pattern:
        Regular expression (case-insensitive).
    module_name:
        Dotted Python name to search.
    limit:
        Maximum hits to return (default :data:`_MAX_HITS`).

    Returns
    -------
    dict
        ``{"hits": [{"qualname": str, "summary": str}, ...], "count": int}``

    """
    try:
        regex = re.compile(pattern, re.IGNORECASE)
    except re.error as exc:
        return ToolResultEnvelope(success=False, message=f"Invalid regex '{pattern}': {exc}").to_dict()

    mod, err = _resolve_namespace(module_name)
    if err:
        return ToolResultEnvelope(success=False, message=err).to_dict()

    hits: list[dict[str, str]] = []
    dynamic = _is_dynamic_namespace(module_name)

    for name in _export_names(mod, module_name):
        if not regex.search(name):
            continue
        obj = _read_optional(mod, module_name, name)
        summary = ""
        if obj is not None:
            raw_doc = _doc(obj, dynamic=dynamic)
            first_line = raw_doc.split("\n", 1)[0].strip()
            summary = first_line[:120] if first_line else _type_name(obj)
        hits.append({"qualname": f"{module_name}.{name}", "summary": summary})
        if len(hits) >= limit:
            break

    return ToolResultEnvelope.ok(
        f"{len(hits)} matches for '{pattern}' in '{module_name}'",
        pattern=pattern,
        module=module_name,
        hits=hits,
        count=len(hits),
        truncated=len(hits) >= limit,
    ).to_dict()


def introspect_eval(expression: str) -> dict[str, Any]:
    """Evaluate a bounded literal expression and return its repr.

    The accepted subset contains literals, bounded operators, indexing, and a
    small allowlist of pure builtins. Attribute access, comprehensions,
    imports, assignments, lambdas, and dynamic builtin lookup are unavailable.

    Parameters
    ----------
    expression:
        A short expression string (for example ``"type([1, 2, 3])"`` or
        ``"sorted([3, 1, 2], reverse=True)"``).

    Returns
    -------
    dict
        ``{"repr": str}`` on success, or ``{"success": False, "message": err}``
        on any error.

    """
    stripped = expression.strip()
    if not stripped:
        return ToolResultEnvelope(success=False, message="Expression must not be empty.").to_dict()
    if len(stripped) > _EVAL_MAX_CHARS:
        return ToolResultEnvelope(
            success=False,
            message=f"Expression exceeds the {_EVAL_MAX_CHARS}-character limit.",
        ).to_dict()

    try:
        tree = ast.parse(stripped, mode="eval")
        if sum(1 for _ in ast.walk(tree)) > _EVAL_MAX_AST_NODES:
            raise _UnsafeExpression(f"expression exceeds the {_EVAL_MAX_AST_NODES}-node limit")
        _ReadOnlyExpressionValidator().visit(tree)
        compiled = compile(tree, "<dcc-introspect>", "eval")
        result = eval(compiled, {"__builtins__": {}}, _SAFE_EVAL_BUILTINS)
        repr_str = repr(result)
        if len(repr_str) > _REPR_MAX_CHARS:
            repr_str = repr_str[:_REPR_MAX_CHARS] + "...(truncated)"
    except _UnsafeExpression as exc:
        return ToolResultEnvelope(
            success=False,
            message=f"Expression is outside the read-only subset: {exc}",
        ).to_dict()
    except Exception:
        tb = traceback.format_exc()
        return ToolResultEnvelope(
            success=False,
            message=f"Evaluation failed: {tb.splitlines()[-1]}",
            context={"traceback": tb},
        ).to_dict()

    return ToolResultEnvelope.ok("Expression evaluated.", expression=expression, repr=repr_str).to_dict()


# ── JSON schemas for MCP tools ─────────────────────────────────────────────

_LIST_MODULE_SCHEMA: dict[str, Any] = {
    "type": "object",
    "properties": {
        "module": {
            "type": "string",
            "description": "Dotted module path, e.g. 'maya.cmds' or 'bpy.ops.object'.",
        },
        "limit": {
            "type": "integer",
            "description": f"Max names to return (default {_MAX_NAMES}).",
            "default": _MAX_NAMES,
        },
    },
    "required": ["module"],
    "additionalProperties": False,
}

_SIGNATURE_SCHEMA: dict[str, Any] = {
    "type": "object",
    "properties": {
        "qualname": {
            "type": "string",
            "description": "Fully-qualified name, e.g. 'maya.cmds.polyCube'.",
        },
    },
    "required": ["qualname"],
    "additionalProperties": False,
}

_SEARCH_SCHEMA: dict[str, Any] = {
    "type": "object",
    "properties": {
        "pattern": {
            "type": "string",
            "description": "Case-insensitive regex to match against exported names.",
        },
        "module": {
            "type": "string",
            "description": "Module to search within, e.g. 'maya.cmds'.",
        },
        "limit": {
            "type": "integer",
            "description": f"Max hits to return (default {_MAX_HITS}).",
            "default": _MAX_HITS,
        },
    },
    "required": ["pattern", "module"],
    "additionalProperties": False,
}

_EVAL_SCHEMA: dict[str, Any] = {
    "type": "object",
    "properties": {
        "expression": {
            "type": "string",
            "description": "Short read-only Python expression to evaluate in the DCC interpreter.",
        },
    },
    "required": ["expression"],
    "additionalProperties": False,
}

_LIST_MODULE_DESCRIPTION = (
    "List exported names in a Python module loaded in the DCC interpreter. "
    "When to use: before writing a script — discover what functions are available "
    "without browsing offline docs. "
    "How to use: pass the dotted module path; use dcc_introspect__search to narrow results."
)

_SIGNATURE_DESCRIPTION = (
    "Return the signature and docstring for a callable in the live DCC interpreter. "
    "When to use: when you have a function name from dcc_introspect__list_module or "
    "dcc_introspect__search and need parameter names and defaults. "
    "How to use: pass the fully-qualified name, e.g. 'maya.cmds.polyCube'."
)

_SEARCH_DESCRIPTION = (
    "Regex-search exported names in a DCC module. "
    "When to use: when you need to find a function but only remember part of its name. "
    "How to use: pass a regex pattern + module; use dcc_introspect__signature on hits."
)

_EVAL_DESCRIPTION = (
    "Evaluate a bounded expression built from literals and allowlisted pure builtins, then return its repr. "
    "When to use: for small type, shape, ordering, or arithmetic checks. "
    "Use list_module, search, and signature for DCC APIs; attributes, imports, comprehensions, and dynamic builtins "
    "are unavailable."
)


# ── MCP tool registration ─────────────────────────────────────────────────


def register_introspect_tools(
    server: Any,
    *,
    dcc_name: str = "dcc",
) -> None:
    """Register the four ``dcc_introspect__*`` tools on *server*.

    All tools are annotated ``read_only_hint=True, idempotent_hint=True``.
    Register them **before** calling ``server.start()``.

    Parameters
    ----------
    server:
        An ``McpHttpServer`` compatible object with ``server.registry``
        and ``server.register_handler(name, fn)``.
    dcc_name:
        DCC name string for tool metadata tagging.

    Example
    -------
    .. code-block:: python

        from meshy_dcc_core import McpHttpServer, McpHttpConfig
        from meshy_dcc_core.introspect import register_introspect_tools

        server = McpHttpServer(registry, McpHttpConfig(port=8765))
        register_introspect_tools(server, dcc_name="maya")
        handle = server.start()

    """

    def _handler(fn):
        """Wrap a function to accept JSON string or dict params."""

        def wrapper(params: Any) -> Any:
            args: dict[str, Any] = json_loads(params) if isinstance(params, str) else (params or {})
            args.pop("_meta", None)
            return fn(**args)

        return wrapper

    specs = [
        ToolSpec(
            name="dcc_introspect__list_module",
            description=_LIST_MODULE_DESCRIPTION,
            input_schema=_LIST_MODULE_SCHEMA,
            handler=_handler(lambda module, limit=_MAX_NAMES: introspect_list_module(module, limit=limit)),
            category=CATEGORY_INTROSPECT,
        ),
        ToolSpec(
            name="dcc_introspect__signature",
            description=_SIGNATURE_DESCRIPTION,
            input_schema=_SIGNATURE_SCHEMA,
            handler=_handler(lambda qualname: introspect_signature(qualname)),
            category=CATEGORY_INTROSPECT,
        ),
        ToolSpec(
            name="dcc_introspect__search",
            description=_SEARCH_DESCRIPTION,
            input_schema=_SEARCH_SCHEMA,
            handler=_handler(lambda pattern, module, limit=_MAX_HITS: introspect_search(pattern, module, limit=limit)),
            category=CATEGORY_INTROSPECT,
        ),
        ToolSpec(
            name="dcc_introspect__eval",
            description=_EVAL_DESCRIPTION,
            input_schema=_EVAL_SCHEMA,
            handler=_handler(lambda expression: introspect_eval(expression)),
            category=CATEGORY_INTROSPECT,
        ),
    ]

    register_tools(
        server,
        specs,
        dcc_name=dcc_name,
        log_prefix="register_introspect_tools",
        logger=logger,
    )


# ── Public API ─────────────────────────────────────────────────────────────

__all__ = [
    "introspect_eval",
    "introspect_list_module",
    "introspect_search",
    "introspect_signature",
    "register_introspect_tools",
]
