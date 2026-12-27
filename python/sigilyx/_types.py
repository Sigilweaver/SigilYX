"""YXDB field type mapping and metadata classes."""

from __future__ import annotations


class FieldInfo:
    """Metadata for a single field (column) in a YXDB file.

    Attributes
    ----------
    name : str
        Column name.
    field_type : str
        YXDB field type (e.g. 'Int32', 'V_WString', 'Date').
    size : int
        Declared size (max chars for strings, precision for decimals).
    scale : int
        Scale (decimal places for FixedDecimal, 0 otherwise).
    """

    __slots__ = ("name", "field_type", "size", "scale")

    def __init__(self, d: dict):
        self.name: str = d["name"]
        self.field_type: str = d["type"]
        self.size: int = d.get("size", 0)
        self.scale: int = d.get("scale", 0)

    def __repr__(self) -> str:
        parts = f"name={self.name!r}, type={self.field_type!r}"
        if self.size:
            parts += f", size={self.size}"
        if self.scale:
            parts += f", scale={self.scale}"
        return f"FieldInfo({parts})"

    def __eq__(self, other: object) -> bool:
        if not isinstance(other, FieldInfo):
            return NotImplemented
        return (
            self.name == other.name
            and self.field_type == other.field_type
            and self.size == other.size
            and self.scale == other.scale
        )
