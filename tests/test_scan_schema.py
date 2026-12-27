"""The scan planner must use the same logical types as the reader."""

from datetime import date, datetime, time
from decimal import Decimal
import io
import struct

import polars as pl
import pytest
import sigilyx as yx
from sigilyx._writers import _YxdbStreamWriter


def test_e1_decimal_width_includes_sign_and_point(tmp_path):
    path = tmp_path / "amount.yxdb"
    df = pl.DataFrame({"amount": [Decimal("-12.34")]}, schema={"amount": pl.Decimal(12, 2)})
    yx.write_yxdb(path, df)
    scan = yx.scan_yxdb(path)
    assert scan.collect_schema() == df.schema
    assert scan.collect().equals(df)


def _write_e2(path, fields, records):
    """Write an E2 file by hand. SigilYX has no E2 writer."""
    xml = b"<RecordInfo>" + fields + b"</RecordInfo>"
    header = bytearray(100)
    header[:24] = b"Alteryx e2 Database file"
    struct.pack_into("<II", header, 64, 0x00440208, 0x40000001)
    struct.pack_into("<I", header, 96, len(xml))
    out = bytes(header) + xml
    if records:
        body = b"".join(struct.pack("<I", len(r)) + r for r in records)
        inner = struct.pack("<II", len(body) + 8, len(records)) + body
        # One uncompressed Snappy literal, which needs no Snappy library.
        assert 61 <= len(inner) < 128
        snappy = bytes([len(inner), 60 << 2, len(inner) - 1]) + inner
        out += b"\x02" + struct.pack("<I", len(snappy) + 1) + b"\x0a" + snappy
    path.write_bytes(out + b"\x00")


E2_FIELDS = (b'<Field name="day" type="Date"/>'
             b'<Field name="stamp" type="DateTime"/>'
             b'<Field name="amount" type="FixedDecimal" size="18" scale="2"/>'
             b'<Field name="wide" type="FixedDecimal" size="254" scale="2"/>')
E2_SCHEMA = {"day": pl.Date, "stamp": pl.Datetime("us"),
             "amount": pl.Decimal(18, 2), "wide": pl.String}


def test_e2_empty_file_keeps_native_schema(tmp_path):
    path = tmp_path / "empty.yxdb"
    _write_e2(path, E2_FIELDS, [])
    assert yx.read_yxdb(path).schema == E2_SCHEMA
    assert yx.scan_yxdb(path).collect_schema() == E2_SCHEMA
    assert yx.scan_yxdb(path).collect().schema == E2_SCHEMA


def test_e2_eager_lazy_and_batch_reads_agree(tmp_path):
    path = tmp_path / "rows.yxdb"
    day = b"\x0d\x7a\xa6\x00"  # 2016-09-05
    stamp = b"\x0e\x85\x21\x78\x70\xaf\x00"  # 2022-12-17 21:52:09.01
    _write_e2(path, E2_FIELDS, [
        day + stamp + b"\x04\x03\x82\x12\x34" + b"\x04\x03\x02\x12\x34",
        b"\x4d\x4e\x4c\x4c",  # each type has its own null marker
        # Wire scale 0 in a scale 2 field, and a zero at the declared scale.
        day + stamp + b"\x04\x01\x00\x24" + b"\x04\x00\x02\x00",
    ])
    eager = yx.read_yxdb(path)
    assert eager.schema == E2_SCHEMA
    first = (date(2016, 9, 5), datetime(2022, 12, 17, 21, 52, 9, 10_000))
    assert eager.rows() == [
        (*first, Decimal("-12.34"), "12.34"),
        (None, None, None, None),
        (*first, Decimal("24.00"), "0.00"),
    ]
    scan = yx.scan_yxdb(path)
    assert scan.collect_schema() == E2_SCHEMA
    assert scan.collect().equals(eager)
    wanted = ["amount", "day"]
    assert scan.select(wanted).collect().equals(eager.select(wanted))
    later = pl.col("stamp") > datetime(2022, 1, 1)
    assert scan.filter(later).collect().equals(eager.filter(later))
    assert pl.concat(yx.read_yxdb_batches(path, batch_size=2)).equals(eager)


def test_e2_time_is_native_when_opted_in(tmp_path):
    path = tmp_path / "time.yxdb"
    pad = b"\x04\x3f\x00" + b"\x11" * 32  # pushes the block past 61 bytes
    fields = (b'<Field name="t" type="Time"/>'
              b'<Field name="pad" type="FixedDecimal" size="254"/>')
    _write_e2(path, fields, [b"\x0f\x85\x21\x78" + pad, b"\x4f" + pad])
    df = yx.read_yxdb(path, allow_unverified_e2_types=True)
    assert df["t"].to_list() == [time(21, 52, 9, 10_000), None]


def test_e1_decimal_that_does_not_fit_is_refused(tmp_path):
    df = pl.DataFrame({"r": [Decimal("-0.99")]}, schema={"r": pl.Decimal(2, 2)})
    with pytest.raises(Exception, match="needs 5 characters"):
        yx.write_yxdb(tmp_path / "ratio.yxdb", df)


def test_stream_writer_refuses_to_finish_after_a_failed_batch(tmp_path):
    path = tmp_path / "ratio.yxdb"
    schema = {"r": pl.Decimal(2, 2)}
    good = pl.DataFrame({"r": [Decimal("0.10")]}, schema=schema)
    bad = pl.DataFrame({"r": [Decimal("0.20"), Decimal("-0.99")]}, schema=schema)

    def ipc(df):
        buf = io.BytesIO()
        df.write_ipc(buf)
        return buf.getvalue()

    with pytest.raises(Exception, match="needs 5 characters"):
        with _YxdbStreamWriter(str(path), ipc(good.clear())) as writer:
            writer.write_batch(ipc(good))
            writer.write_batch(ipc(bad))
    assert not path.exists()

    writer = _YxdbStreamWriter(str(path), ipc(good.clear()))
    with pytest.raises(Exception, match="needs 5 characters"):
        writer.write_batch(ipc(bad))
    with pytest.raises(Exception, match="earlier batch failed"):
        writer.write_batch(ipc(good))
    with pytest.raises(Exception, match="earlier batch failed"):
        writer.finish()
    assert not path.exists()


def _write_with_scale(path, values, scale):
    df = pl.DataFrame({"d": values}, schema={"d": pl.Decimal(10, 2)})
    override = {"d": {"type": "FixedDecimal", "size": 14, "scale": scale}}
    yx.write_yxdb_with_overrides(path, df, override)
    return yx.read_yxdb(path)["d"].to_list()


def test_scale_override_keeps_decimal_values(tmp_path):
    path = tmp_path / "scale.yxdb"
    values = [Decimal("12.34"), Decimal("-0.50"), None]
    assert _write_with_scale(path, values, 3) == values
    assert _write_with_scale(path, values, 2) == values
    assert _write_with_scale(path, [Decimal("-0.50"), None], 1) == [Decimal("-0.5"), None]
    for bad_scale in (1, 0, 39):
        with pytest.raises(Exception, match="cannot be written exactly"):
            _write_with_scale(path, values, bad_scale)
