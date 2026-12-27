"""The scan planner must use the same logical types as the reader."""

from decimal import Decimal
import struct

import polars as pl
import sigilyx as yx


def test_e1_decimal_width_includes_sign_and_point(tmp_path):
    path = tmp_path / "amount.yxdb"
    df = pl.DataFrame({"amount": [Decimal("-12.34")]}, schema={"amount": pl.Decimal(12, 2)})
    yx.write_yxdb(path, df)
    scan = yx.scan_yxdb(path)
    assert scan.collect_schema() == df.schema
    assert scan.collect().equals(df)


def test_e2_scan_native_types_and_wide_decimal(tmp_path):
    xml = (b'<RecordInfo><Field name="day" type="Date"/>'
           b'<Field name="stamp" type="DateTime"/>'
           b'<Field name="amount" type="FixedDecimal" size="18" scale="2"/>'
           b'<Field name="wide" type="FixedDecimal" size="254" scale="2"/></RecordInfo>')
    header = bytearray(100)
    header[:24] = b"Alteryx e2 Database file"
    struct.pack_into("<II", header, 64, 0x00440208, 0x40000001)
    struct.pack_into("<I", header, 96, len(xml))
    path = tmp_path / "empty.yxdb"
    path.write_bytes(header + xml + b"\x00")
    expected = {"day": pl.Date, "stamp": pl.Datetime("us"),
                "amount": pl.Decimal(18, 2), "wide": pl.String}
    assert yx.read_yxdb(path).schema == expected
    assert yx.scan_yxdb(path).collect_schema() == expected
