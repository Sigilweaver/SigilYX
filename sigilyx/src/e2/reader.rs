//! E2 YXDB reader - block decompression and record framing.
//!
//! The E2 format uses Snappy-compressed blocks with compact variable-length
//! record encoding. This module handles:
//! - Reading blocks (type 0x02 Snappy, type 0x01 blob, type 0x00 sentinel)
//! - Snappy decompression
//! - Record framing (inter-record u32 LE size prefixes)
//! - DataFrame construction via Polars

use std::io::{BufReader, Read};
use std::path::Path;

use polars::prelude::*;

use super::header::{self, E2Header, HEADER_SIZE};
use super::record::{self, is_e2_verified_type, FieldValue};
use crate::error::{Result, YxdbError};
use crate::field::{FieldMeta, FieldType};

/// Maximum byte length we accept for a single block's declared size.
///
/// 512 MiB is far beyond any observed E2 block (largest seen in the wild is
/// a 1.3 MB blob). `block_size` is an untrusted u32 read straight off the
/// wire, so without this cap a corrupt/malicious file can force a
/// multi-gigabyte allocation before the block is actually read.
const MAX_BLOCK_SIZE: usize = 512 * 1024 * 1024;

/// An E2 YXDB reader.
///
/// Reads E2-format YXDB files (magic "Alteryx e2 Database file"),
/// decompresses Snappy blocks, and decodes compact-encoded records.
pub struct E2Reader {
    stream: BufReader<std::fs::File>,
    pub header: E2Header,
    pub fields: Vec<FieldMeta>,
    pub meta_xml: String,
    /// Blob data from type 0x01 blocks, keyed by file offset.
    /// For 0x11 references (Day12 style): single entry at key 0 with concatenated data.
    /// For 0x12/0x13 references: one entry per blob, keyed by the file offset
    /// at which the type 0x01 block starts.
    blob_blocks: std::collections::HashMap<usize, Vec<u8>>,
    /// Most recently read blob block. String-style 0x11 references are
    /// relative to this block rather than an arbitrary cached block.
    last_blob_offset: Option<usize>,
    /// Whether to allow reading unverified E2 field types.
    allow_unverified: bool,
    /// Current file position (tracked for blob block offset keying).
    file_pos: u64,
    /// Decompressed bytes of the record block currently being consumed.
    current_block: Vec<u8>,
    /// `(offset, length)` of each record within `current_block`.
    current_spans: Vec<(usize, usize)>,
    /// Index of the next unconsumed span in `current_spans`.
    current_span_idx: usize,
    /// Number of records successfully emitted so far.
    records_decoded: u64,
    /// Set once the block stream has reached its end sentinel or EOF.
    exhausted: bool,
    /// Whether the verified-field-type gate has already been applied.
    types_checked: bool,
}

impl E2Reader {
    /// Open an E2 YXDB file for reading.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let file = std::fs::File::open(path.as_ref())?;
        let mut stream = BufReader::new(file);

        // Read 100-byte header
        let mut header_buf = [0u8; HEADER_SIZE];
        match stream.read_exact(&mut header_buf) {
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Err(YxdbError::InvalidFile(
                    "file too small to be a valid E2 YXDB (< 100 bytes)".into(),
                ));
            }
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
        let header = E2Header::parse(&header_buf)?;

        // Read UTF-8 metadata (size is in bytes)
        let meta_size = header.metadata_size as usize;
        let mut meta_bytes = vec![0u8; meta_size];
        stream.read_exact(&mut meta_bytes)?;

        let meta_xml = String::from_utf8(meta_bytes)
            .map_err(|e| YxdbError::InvalidFile(format!("E2 metadata is not valid UTF-8: {e}")))?;

        let fields = header::parse_meta_xml(&meta_xml)?;

        let file_pos = (HEADER_SIZE + meta_size) as u64;

        Ok(Self {
            stream,
            header,
            fields,
            meta_xml,
            blob_blocks: std::collections::HashMap::new(),
            last_blob_offset: None,
            allow_unverified: false,
            file_pos,
            current_block: Vec::new(),
            current_spans: Vec::new(),
            current_span_idx: 0,
            records_decoded: 0,
            exhausted: false,
            types_checked: false,
        })
    }

    /// Set whether to allow reading unverified E2 field types.
    ///
    /// By default, E2 files containing field types that have never been
    /// verified against real corpus data (Time and WString)
    /// will produce an error. Call this with `true` to attempt reading
    /// them anyway - the decoders are speculative and may produce incorrect
    /// results.
    pub fn set_allow_unverified(&mut self, allow: bool) {
        self.allow_unverified = allow;
    }

    /// Check that all field types in this file have been verified against
    /// real E2 corpus data. Returns an error listing any unverified types.
    fn check_verified_types(&self) -> Result<()> {
        let unverified: Vec<&str> = self
            .fields
            .iter()
            .filter(|f| !is_e2_verified_type(f.field_type))
            .map(|f| f.field_type.as_xml_str())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();

        if unverified.is_empty() {
            return Ok(());
        }

        Err(YxdbError::InvalidFile(format!(
            "this E2 file contains field types whose decoders have never been \
             verified against real data: {}. Reading may produce incorrect \
             results. To attempt reading anyway, set allow_unverified_e2_types=True.",
            unverified.join(", ")
        )))
    }

    /// Default number of records decoded per batch by [`Self::into_dataframe`].
    pub const DEFAULT_BATCH_SIZE: usize = 65_536;

    /// Read all records and return a Polars DataFrame.
    ///
    /// Records are decoded in batches and stacked, so the intermediate
    /// [`FieldValue`] form of only one batch is resident at a time.
    pub fn into_dataframe(self) -> Result<DataFrame> {
        self.into_dataframe_projected(None)
    }

    /// Read all records, materialising only the named columns.
    ///
    /// See [`Self::next_batch`] for how `columns` is interpreted. `None`
    /// returns all fields in file order.
    pub fn into_dataframe_projected(mut self, columns: Option<&[&str]>) -> Result<DataFrame> {
        let mut out: Option<DataFrame> = None;
        while let Some(batch) = self.next_batch(Self::DEFAULT_BATCH_SIZE, columns)? {
            match out.as_mut() {
                Some(df) => {
                    df.vstack_mut_owned(batch)
                        .map_err(|e| YxdbError::ConversionError(e.to_string()))?;
                }
                None => out = Some(batch),
            }
        }

        match out {
            Some(df) => Ok(df),
            None => self.empty_dataframe(columns),
        }
    }

    /// Count the records in the file without decoding them.
    ///
    /// The E2 header carries no record count, so this walks the block stream
    /// and sums each record block's declared count. Record blocks are
    /// decompressed but their records are never framed or decoded.
    ///
    /// Consumes the reader, since it reads the block stream to the end.
    pub fn count_records(mut self) -> Result<u64> {
        let mut total = 0u64;
        while let Some(block) = self.read_block()? {
            if let Block::Record(decompressed) = block {
                if decompressed.len() < 8 {
                    return Err(YxdbError::InvalidFile(
                        "E2 decompressed block too small for record count".into(),
                    ));
                }
                total += u32::from_le_bytes(decompressed[4..8].try_into().unwrap()) as u64;
            }
        }
        Ok(total)
    }

    /// Decode up to `batch_size` records into a Polars DataFrame.
    ///
    /// Returns `None` once every record in the file has been consumed. Calls
    /// resume where the previous one stopped, including part-way through a
    /// block, so a sequence of calls yields every record exactly once.
    ///
    /// `columns` names the fields to materialise. Every field of every record
    /// is still decoded, because E2 records are row-interleaved and each
    /// field's width depends on the preceding ones, but only the named columns
    /// are collected into the result. `None` returns all fields in file order.
    pub fn next_batch(
        &mut self,
        batch_size: usize,
        columns: Option<&[&str]>,
    ) -> Result<Option<DataFrame>> {
        if !self.allow_unverified && !self.types_checked {
            self.check_verified_types()?;
        }
        self.types_checked = true;

        let projection = self.resolve_projection(columns)?;
        let mut builders: Vec<Vec<FieldValue>> = projection
            .iter()
            .map(|_| Vec::with_capacity(batch_size.min(Self::DEFAULT_BATCH_SIZE)))
            .collect();

        let mut produced = 0usize;
        while produced < batch_size {
            if self.current_span_idx >= self.current_spans.len() {
                if !self.advance_to_record_block()? {
                    break;
                }
                continue;
            }

            let (offset, length) = self.current_spans[self.current_span_idx];
            let record_number = self.records_decoded;
            let decoded = self.decode_record(&self.current_block[offset..offset + length]);
            self.current_span_idx += 1;

            let mut row = decoded.map_err(|e| {
                YxdbError::ConversionError(format!(
                    "E2 failed to decode record {record_number}: {e}"
                ))
            })?;
            self.records_decoded += 1;
            // Projection indices are unique, so each value is taken once.
            for (slot, &field_idx) in builders.iter_mut().zip(projection.iter()) {
                slot.push(std::mem::replace(
                    &mut row[field_idx],
                    FieldValue::Bool(None),
                ));
            }
            produced += 1;
        }

        if produced == 0 {
            return Ok(None);
        }
        self.build_dataframe(&projection, builders, produced)
            .map(Some)
    }

    /// Resolve `columns` to indices into [`Self::fields`], preserving the
    /// requested order. `None` selects every field in file order.
    fn resolve_projection(&self, columns: Option<&[&str]>) -> Result<Vec<usize>> {
        let Some(names) = columns else {
            return Ok((0..self.fields.len()).collect());
        };

        let by_name: std::collections::HashMap<&str, usize> = self
            .fields
            .iter()
            .enumerate()
            .map(|(i, f)| (f.name.as_str(), i))
            .collect();

        let unknown: Vec<&str> = names
            .iter()
            .copied()
            .filter(|n| !by_name.contains_key(n))
            .collect();
        if !unknown.is_empty() {
            return Err(YxdbError::InvalidFile(format!(
                "requested columns not found in file: {unknown:?}"
            )));
        }

        Ok(names
            .iter()
            .filter_map(|n| by_name.get(n).copied())
            .collect())
    }

    /// Read blocks until one holds at least one record, making it current.
    ///
    /// Blob blocks encountered on the way are cached for reference resolution.
    /// Returns `false` when the block stream ends first.
    fn advance_to_record_block(&mut self) -> Result<bool> {
        loop {
            if self.exhausted {
                return Ok(false);
            }
            match self.read_block()? {
                None => {
                    self.exhausted = true;
                    return Ok(false);
                }
                Some(Block::Blob(offset, data)) => {
                    self.blob_blocks.insert(offset, data);
                    self.last_blob_offset = Some(offset);
                }
                Some(Block::Record(decompressed)) => {
                    let spans = self.frame_record_spans(&decompressed)?;
                    self.current_block = decompressed;
                    self.current_spans = spans;
                    self.current_span_idx = 0;
                    if !self.current_spans.is_empty() {
                        return Ok(true);
                    }
                }
            }
        }
    }

    /// Turn decoded column values into a DataFrame of the projected fields.
    fn build_dataframe(
        &self,
        projection: &[usize],
        builders: Vec<Vec<FieldValue>>,
        height: usize,
    ) -> Result<DataFrame> {
        let cols: Vec<Column> = projection
            .iter()
            .zip(builders)
            .map(|(&field_idx, values)| {
                let field = &self.fields[field_idx];
                field_values_to_series(field, values).map(|s| s.into_column())
            })
            .collect::<Result<Vec<_>>>()?;

        if cols.is_empty() {
            return Ok(DataFrame::empty());
        }
        DataFrame::new(height, cols)
            .map_err(|e| YxdbError::ConversionError(format!("failed to build DataFrame: {e}")))
    }

    /// Build a zero-row DataFrame carrying the projected columns' schema.
    /// This only uses metadata and does not decode records.
    pub fn empty_dataframe(&self, columns: Option<&[&str]>) -> Result<DataFrame> {
        let projection = self.resolve_projection(columns)?;
        let builders = projection.iter().map(|_| Vec::new()).collect();
        self.build_dataframe(&projection, builders, 0)
    }

    /// Read a single block from the stream.
    ///
    /// Returns `None` for 0x00 sentinel or EOF.
    fn read_block(&mut self) -> Result<Option<Block>> {
        let mut type_byte = [0u8; 1];
        match self.stream.read_exact(&mut type_byte) {
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }

        // The file offset of this block's type byte
        let block_start = self.file_pos as usize;
        self.file_pos += 1;

        match type_byte[0] {
            0x00 => Ok(None),
            0x01 => {
                // Blob block structure:
                //   [type=0x01] [block_size:u32] [uncompressed_size:u32] [hash:16] [0x0A] [snappy data]
                // block_size counts only the 0x0A marker + snappy data.
                // Total on-disk = 1(type) + 4(block_size) + 4(uncomp_size) + 16(hash) + block_size
                let mut size_buf = [0u8; 4];
                self.stream.read_exact(&mut size_buf)?;
                let block_size = u32::from_le_bytes(size_buf) as usize;
                self.file_pos += 4;
                if block_size > MAX_BLOCK_SIZE {
                    return Err(YxdbError::InvalidFile(format!(
                        "E2 type 0x01 block size {block_size} exceeds limit of {MAX_BLOCK_SIZE} (corrupt file?)",
                    )));
                }

                // Read uncompressed_size (4 bytes) + hash (16 bytes) = 20 bytes
                let mut header_buf = [0u8; 20];
                self.stream.read_exact(&mut header_buf)?;
                self.file_pos += 20;

                // Read the Snappy data (block_size bytes: 0x0A marker + actual Snappy)
                let mut snappy_with_marker = vec![0u8; block_size];
                self.stream.read_exact(&mut snappy_with_marker)?;
                self.file_pos += block_size as u64;

                if snappy_with_marker.is_empty() || snappy_with_marker[0] != 0x0A {
                    return Err(YxdbError::InvalidFile(
                        "E2 type 0x01 block missing 0x0A marker".into(),
                    ));
                }

                let snappy_data = &snappy_with_marker[1..];
                let decompressed = snap::raw::Decoder::new()
                    .decompress_vec(snappy_data)
                    .map_err(|e| {
                        YxdbError::InvalidFile(format!(
                            "E2 Snappy decompression failed (blob block): {e}"
                        ))
                    })?;

                Ok(Some(Block::Blob(block_start, decompressed)))
            }
            0x02 => {
                // Record block
                let mut size_buf = [0u8; 4];
                self.stream.read_exact(&mut size_buf)?;
                let block_size = u32::from_le_bytes(size_buf) as usize;
                self.file_pos += 4;
                if block_size > MAX_BLOCK_SIZE {
                    return Err(YxdbError::InvalidFile(format!(
                        "E2 type 0x02 block size {block_size} exceeds limit of {MAX_BLOCK_SIZE} (corrupt file?)",
                    )));
                }

                let mut block_data = vec![0u8; block_size];
                self.stream.read_exact(&mut block_data)?;
                self.file_pos += block_size as u64;

                if block_data.is_empty() || block_data[0] != 0x0A {
                    return Err(YxdbError::InvalidFile(
                        "E2 type 0x02 block missing 0x0A marker".into(),
                    ));
                }

                let snappy_data = &block_data[1..];
                let decompressed = snap::raw::Decoder::new()
                    .decompress_vec(snappy_data)
                    .map_err(|e| {
                        YxdbError::InvalidFile(format!("E2 Snappy decompression failed: {e}"))
                    })?;

                Ok(Some(Block::Record(decompressed)))
            }
            0x03 | 0x04 => {
                // Spatial index blocks - skip them.
                // Structure: [type] [block_size:u32] [inner_size:u32] [0x0A] [snappy data]
                // The Snappy data extends 4 bytes past the declared block_size,
                // but inner_size (4 bytes) is already outside the block_size count.
                let mut size_buf = [0u8; 4];
                self.stream.read_exact(&mut size_buf)?;
                let block_size = u32::from_le_bytes(size_buf) as usize;
                self.file_pos += 4;
                if block_size > MAX_BLOCK_SIZE {
                    return Err(YxdbError::InvalidFile(format!(
                        "E2 spatial index block size {block_size} exceeds limit of {MAX_BLOCK_SIZE} (corrupt file?)",
                    )));
                }

                // Read inner_size (4 bytes, not counted in block_size)
                let mut inner_buf = [0u8; 4];
                self.stream.read_exact(&mut inner_buf)?;
                self.file_pos += 4;

                // Skip the block data (block_size bytes)
                let mut skip_buf = vec![0u8; block_size];
                self.stream.read_exact(&mut skip_buf)?;
                self.file_pos += block_size as u64;

                // Continue reading the next block
                self.read_block()
            }
            other => Err(YxdbError::InvalidFile(format!(
                "unknown E2 block type: 0x{other:02X}"
            ))),
        }
    }

    /// Frame records from decompressed block data.
    ///
    /// Returns the `(offset, length)` of each record within `decompressed`.
    fn frame_record_spans(&self, decompressed: &[u8]) -> Result<Vec<(usize, usize)>> {
        if decompressed.len() < 12 {
            return Err(YxdbError::InvalidFile(
                "E2 decompressed block too small for header".into(),
            ));
        }

        let _inner_size = u32::from_le_bytes(decompressed[0..4].try_into().unwrap()) & 0x7FFF_FFFF;
        let record_count = u32::from_le_bytes(decompressed[4..8].try_into().unwrap()) as usize;
        let first_record_size =
            (u32::from_le_bytes(decompressed[8..12].try_into().unwrap()) & 0x7FFF_FFFF) as usize;

        if record_count == 0 {
            return Ok(Vec::new());
        }

        let mut records = Vec::with_capacity(record_count);
        let mut pos = 12;

        // First record
        let end = pos + first_record_size;
        if end > decompressed.len() {
            return Err(YxdbError::InvalidFile(format!(
                "E2 first record extends past block end ({end} > {})",
                decompressed.len()
            )));
        }
        records.push((pos, first_record_size));
        pos = end;

        // Subsequent records: [u32 LE size] [record data]
        for i in 1..record_count {
            if pos + 4 > decompressed.len() {
                return Err(YxdbError::InvalidFile(format!(
                    "E2 record {i}: not enough bytes for size prefix"
                )));
            }
            let rec_size = (u32::from_le_bytes(decompressed[pos..pos + 4].try_into().unwrap())
                & 0x7FFF_FFFF) as usize;
            pos += 4;

            let end = pos + rec_size;
            if end > decompressed.len() {
                return Err(YxdbError::InvalidFile(format!(
                    "E2 record {i}: extends past block end ({end} > {})",
                    decompressed.len()
                )));
            }
            records.push((pos, rec_size));
            pos = end;
        }

        Ok(records)
    }

    /// Decode all fields from a single record.
    ///
    /// A record must be consumed completely with no trailing bytes.
    fn decode_record(&self, record_data: &[u8]) -> Result<Vec<FieldValue>> {
        let mut offset = 0;
        let mut values = Vec::with_capacity(self.fields.len());

        for field in &self.fields {
            let (val, consumed) = record::decode_field_at(
                record_data,
                offset,
                field.field_type,
                record::TemporalOutput::Physical,
            )
            .map_err(|e| {
                YxdbError::ConversionError(format!(
                    "E2 decode error in field '{}' (offset {offset}): {e}",
                    field.name
                ))
            })?;
            offset += consumed;
            values.push(val);
        }

        if offset != record_data.len() {
            return Err(YxdbError::ConversionError(format!(
                "E2 record has {} trailing byte(s) after its declared fields",
                record_data.len() - offset
            )));
        }

        // Resolve BlobRef values against stored blob blocks.
        //
        // BlobRef(offset, len) where len != usize::MAX:
        //   Old-style "0x11" reference: offset+length into a single blob_data block (Day12 style).
        //   The corresponding blob block is stored at key 0 or at whatever file offset was used.
        //
        // BlobRef(file_offset, usize::MAX):
        //   New-style "0x12"/"0x13" reference: lookup by exact file offset key.
        //   The entire decompressed block is the blob value.
        if !self.blob_blocks.is_empty() {
            for (i, val) in values.iter_mut().enumerate() {
                if let FieldValue::BlobRef(off, len) = val {
                    let off = *off;
                    let len = *len;
                    let ft = self.fields[i].field_type;

                    let resolved = if len == usize::MAX {
                        self.blob_blocks.get(&off).map(|data| data.as_slice())
                    } else {
                        self.last_blob_offset.and_then(|last_blob_offset| {
                            self.blob_blocks.get(&last_blob_offset).and_then(|blob| {
                                off.checked_add(len)
                                    .filter(|&end| end <= blob.len())
                                    .map(|end| &blob[off..end])
                            })
                        })
                    };

                    *val = match resolved {
                        Some(slice) => match ft {
                            FieldType::Blob | FieldType::SpatialObj => {
                                FieldValue::Blob(Some(slice.to_vec()))
                            }
                            _ => FieldValue::String(Some(
                                String::from_utf8_lossy(slice).into_owned(),
                            )),
                        },
                        None => {
                            return Err(YxdbError::ConversionError(format!(
                                "E2 blob reference in field '{}' could not be resolved \
                                 (offset {off}, length {})",
                                self.fields[i].name,
                                if len == usize::MAX {
                                    "whole block".to_owned()
                                } else {
                                    len.to_string()
                                }
                            )));
                        }
                    };
                }
            }
        } else {
            for (i, val) in values.iter_mut().enumerate() {
                if matches!(val, FieldValue::BlobRef(_, _)) {
                    return Err(YxdbError::ConversionError(format!(
                        "E2 blob reference in field '{}' has no preceding blob block",
                        self.fields[i].name
                    )));
                }
            }
        }

        Ok(values)
    }
}

/// Internal block types.
enum Block {
    Record(Vec<u8>),
    /// Blob block: (file_offset_of_block_start, decompressed_data)
    Blob(usize, Vec<u8>),
}

/// The BCD decoder supplies signed decimal digits with the wire scale.
/// A smaller wire scale is padded with zeros, which is exact. A larger one is
/// an error, because fitting it could drop digits.
fn unscaled_decimal(field: &FieldMeta, text: &str) -> Result<i128> {
    let scale = text.split_once('.').map_or(0, |(_, frac)| frac.len());
    let Some(padding) = field.scale.checked_sub(scale) else {
        return Err(YxdbError::ConversionError(format!(
            "E2 decimal in field '{}' has scale {scale}, more than the declared {}",
            field.name, field.scale
        )));
    };
    let digits = text.replace('.', "") + &"0".repeat(padding);
    digits.parse::<i128>().map_err(|e| {
        YxdbError::ConversionError(format!("invalid E2 decimal in field '{}': {e}", field.name))
    })
}

/// Convert a column of FieldValues to a Polars Series.
fn field_values_to_series(field: &FieldMeta, values: Vec<FieldValue>) -> Result<Series> {
    let name = field.name.as_str();
    match field.field_type {
        FieldType::Bool => {
            let ca: BooleanChunked = values
                .into_iter()
                .map(|v| match v {
                    FieldValue::Bool(b) => b,
                    _ => None,
                })
                .collect_ca(PlSmallStr::from(name));
            Ok(ca.into_series())
        }
        FieldType::Byte => {
            // Map Byte (u8) to Int16 to match E1 behaviour and avoid
            // pyo3-polars UInt8 conversion issues.
            let ca: Int16Chunked = values
                .into_iter()
                .map(|v| match v {
                    FieldValue::Byte(b) => b.map(|v| v as i16),
                    _ => None,
                })
                .collect_ca(PlSmallStr::from(name));
            Ok(ca.into_series())
        }
        FieldType::Int16 => {
            let ca: Int16Chunked = values
                .into_iter()
                .map(|v| match v {
                    FieldValue::Int16(i) => i,
                    _ => None,
                })
                .collect_ca(PlSmallStr::from(name));
            Ok(ca.into_series())
        }
        FieldType::Int32 | FieldType::Date => {
            let ca: Int32Chunked = values
                .into_iter()
                .map(|v| match v {
                    FieldValue::Int32(i) => i,
                    _ => None,
                })
                .collect_ca(PlSmallStr::from(name));
            Ok(if field.field_type == FieldType::Date {
                ca.into_date().into_series()
            } else {
                ca.into_series()
            })
        }
        FieldType::Int64 | FieldType::DateTime | FieldType::Time => {
            let ca: Int64Chunked = values
                .into_iter()
                .map(|v| match v {
                    FieldValue::Int64(i) => i,
                    _ => None,
                })
                .collect_ca(PlSmallStr::from(name));
            Ok(match field.field_type {
                FieldType::DateTime => ca.into_datetime(TimeUnit::Microseconds, None).into_series(),
                FieldType::Time => ca.into_time().into_series(),
                _ => ca.into_series(),
            })
        }
        FieldType::Float => {
            let ca: Float32Chunked = values
                .into_iter()
                .map(|v| match v {
                    FieldValue::Float(f) => f,
                    _ => None,
                })
                .collect_ca(PlSmallStr::from(name));
            Ok(ca.into_series())
        }
        FieldType::Double => {
            let ca: Float64Chunked = values
                .into_iter()
                .map(|v| match v {
                    FieldValue::Double(f) => f,
                    _ => None,
                })
                .collect_ca(PlSmallStr::from(name));
            Ok(ca.into_series())
        }
        FieldType::VString | FieldType::VWString | FieldType::String | FieldType::WString => {
            let ca: StringChunked = values
                .into_iter()
                .map(|v| match v {
                    FieldValue::String(s) => s,
                    _ => None,
                })
                .collect_ca(PlSmallStr::from(name));
            Ok(ca.into_series())
        }
        // Choose one dtype from the header, even for empty or all-null
        // batches. Oversized or unspecified precision stays exact text.
        FieldType::FixedDecimal if (1..=38).contains(&field.size) && field.scale <= field.size => {
            let mut unscaled = Vec::with_capacity(values.len());
            for value in values {
                let FieldValue::Decimal(value) = value else {
                    return Err(YxdbError::ConversionError(format!(
                        "expected E2 decimal in field '{name}'"
                    )));
                };
                unscaled.push(
                    value
                        .as_deref()
                        .map(|text| unscaled_decimal(field, text))
                        .transpose()?,
                );
            }
            let ca: Int128Chunked = unscaled.into_iter().collect_ca(PlSmallStr::from(name));
            ca.into_decimal(field.size, field.scale)
                .map(|ca| ca.into_series())
                .map_err(|e| {
                    YxdbError::ConversionError(format!("invalid E2 decimal in field '{name}': {e}"))
                })
        }
        FieldType::FixedDecimal => {
            let ca: StringChunked = values
                .into_iter()
                .map(|v| match v {
                    FieldValue::Decimal(s) => s,
                    _ => None,
                })
                .collect_ca(PlSmallStr::from(name));
            Ok(ca.into_series())
        }
        FieldType::Blob | FieldType::SpatialObj => {
            let ca: BinaryChunked = values
                .into_iter()
                .map(|v| match v {
                    FieldValue::Blob(b) => b,
                    _ => None,
                })
                .collect_ca(PlSmallStr::from(name));
            Ok(ca.into_series())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Build a minimal valid E2 file (header + one-field metadata), then
    /// append a type-0x02 block whose declared `block_size` is enormous.
    fn write_e2_with_oversized_block(block_size: u32) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();

        let xml = r#"<RecordInfo><Field name="x" type="Int32" size="4" /></RecordInfo>"#;

        let mut buf = vec![0u8; HEADER_SIZE];
        buf[0..header::MAGIC.len()].copy_from_slice(header::MAGIC);
        for b in &mut buf[header::MAGIC.len()..64] {
            *b = b' ';
        }
        buf[64..68].copy_from_slice(&header::FILE_ID.to_le_bytes());
        buf[68..72].copy_from_slice(&0x40000001u32.to_le_bytes());
        buf[96..100].copy_from_slice(&(xml.len() as u32).to_le_bytes());

        file.write_all(&buf).unwrap();
        file.write_all(xml.as_bytes()).unwrap();

        // Type 0x02 block with a corrupt, oversized size prefix.
        file.write_all(&[0x02]).unwrap();
        file.write_all(&block_size.to_le_bytes()).unwrap();
        file.flush().unwrap();

        file
    }

    #[test]
    fn oversized_block_size_rejected_without_allocating() {
        // Same class of value the fuzzer found: a corrupt block_size field
        // that would otherwise force a multi-gigabyte allocation before the
        // (nonexistent) block data is even read.
        let file = write_e2_with_oversized_block(u32::MAX);
        let reader = E2Reader::open(file.path()).unwrap();
        let err = reader.into_dataframe().unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("exceeds limit"), "unexpected error: {msg}");
    }

    // -- Synthetic E2 files --

    /// Encode an `Int32` field value using E2 compact integer widths
    /// (`0x06` = 0, `0x07` = u8, `0x08` = i16 LE, `0x09` = i32 LE).
    fn enc_i32(v: i32) -> Vec<u8> {
        if v == 0 {
            vec![0x06]
        } else if (1..=255).contains(&v) {
            vec![0x07, v as u8]
        } else if (i16::MIN as i32..=i16::MAX as i32).contains(&v) {
            let le = (v as i16).to_le_bytes();
            vec![0x08, le[0], le[1]]
        } else {
            let le = v.to_le_bytes();
            vec![0x09, le[0], le[1], le[2], le[3]]
        }
    }

    /// Encode a short `V_String` field value (`0x80 | len`, then the bytes).
    fn enc_str(s: &str) -> Vec<u8> {
        assert!(s.len() < 128, "test helper only encodes short strings");
        let mut out = vec![0x80 | s.len() as u8];
        out.extend_from_slice(s.as_bytes());
        out
    }

    /// Frame and Snappy-compress one record block.
    fn record_block(records: &[Vec<u8>]) -> Vec<u8> {
        let mut inner = vec![0u8; 8];
        inner[4..8].copy_from_slice(&(records.len() as u32).to_le_bytes());
        // Every record carries a u32 size prefix. The first record's prefix
        // sits in the block header slot at bytes 8..12; the rest sit
        // immediately before their record.
        for rec in records {
            inner.extend_from_slice(&(rec.len() as u32).to_le_bytes());
            inner.extend_from_slice(rec);
        }
        let inner_size = inner.len() as u32;
        inner[0..4].copy_from_slice(&inner_size.to_le_bytes());

        let compressed = snap::raw::Encoder::new().compress_vec(&inner).unwrap();
        let mut block = vec![0x02];
        block.extend_from_slice(&((compressed.len() + 1) as u32).to_le_bytes());
        block.push(0x0A);
        block.extend_from_slice(&compressed);
        block
    }

    /// Write a complete E2 file: header, metadata, one block per element of
    /// `blocks`, then the end-of-stream sentinel.
    fn write_e2_file(xml: &str, blocks: &[Vec<Vec<u8>>]) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();

        let mut buf = vec![0u8; HEADER_SIZE];
        buf[0..header::MAGIC.len()].copy_from_slice(header::MAGIC);
        for b in &mut buf[header::MAGIC.len()..64] {
            *b = b' ';
        }
        buf[64..68].copy_from_slice(&header::FILE_ID.to_le_bytes());
        buf[68..72].copy_from_slice(&0x40000001u32.to_le_bytes());
        buf[96..100].copy_from_slice(&(xml.len() as u32).to_le_bytes());

        file.write_all(&buf).unwrap();
        file.write_all(xml.as_bytes()).unwrap();
        for records in blocks {
            file.write_all(&record_block(records)).unwrap();
        }
        file.write_all(&[0x00]).unwrap();
        file.flush().unwrap();
        file
    }

    const ONE_INT_XML: &str =
        r#"<RecordInfo><Field name="x" type="Int32" size="4" /></RecordInfo>"#;

    const TWO_COL_XML: &str = r#"<RecordInfo><Field name="x" type="Int32" size="4" /><Field name="s" type="V_String" size="64" /></RecordInfo>"#;

    /// A file of `n` records, split into blocks of `per_block`, holding
    /// `x = 0..n`.
    fn int_file(n: i32, per_block: usize) -> tempfile::NamedTempFile {
        let blocks: Vec<Vec<Vec<u8>>> = (0..n)
            .map(enc_i32)
            .collect::<Vec<_>>()
            .chunks(per_block)
            .map(<[Vec<u8>]>::to_vec)
            .collect();
        write_e2_file(ONE_INT_XML, &blocks)
    }

    fn int_column(df: &DataFrame) -> Vec<i32> {
        df.column("x")
            .unwrap()
            .i32()
            .unwrap()
            .into_no_null_iter()
            .collect()
    }

    #[test]
    fn into_dataframe_reads_every_record_across_blocks() {
        let file = int_file(250, 40);
        let df = E2Reader::open(file.path())
            .unwrap()
            .into_dataframe()
            .unwrap();
        assert_eq!(df.height(), 250);
        assert_eq!(int_column(&df), (0..250).collect::<Vec<_>>());
    }

    #[test]
    fn batches_cover_every_record_in_order() {
        // batch_size deliberately does not divide the block size, so batches
        // start and end part-way through blocks.
        let file = int_file(250, 40);
        let mut reader = E2Reader::open(file.path()).unwrap();

        let mut seen = Vec::new();
        let mut sizes = Vec::new();
        while let Some(batch) = reader.next_batch(30, None).unwrap() {
            sizes.push(batch.height());
            seen.extend(int_column(&batch));
        }

        assert_eq!(seen, (0..250).collect::<Vec<_>>());
        assert!(
            sizes.iter().take(sizes.len() - 1).all(|&n| n == 30),
            "every batch but the last should be full: {sizes:?}"
        );
        assert_eq!(sizes.iter().sum::<usize>(), 250);
    }

    #[test]
    fn batch_size_larger_than_file_yields_one_batch() {
        let file = int_file(12, 5);
        let mut reader = E2Reader::open(file.path()).unwrap();
        let batch = reader.next_batch(1024, None).unwrap().unwrap();
        assert_eq!(batch.height(), 12);
        assert!(reader.next_batch(1024, None).unwrap().is_none());
    }

    #[test]
    fn batched_read_matches_eager_read() {
        let file = int_file(137, 16);
        let eager = E2Reader::open(file.path())
            .unwrap()
            .into_dataframe()
            .unwrap();

        let mut reader = E2Reader::open(file.path()).unwrap();
        let mut batched: Option<DataFrame> = None;
        while let Some(batch) = reader.next_batch(7, None).unwrap() {
            match batched.as_mut() {
                Some(df) => {
                    df.vstack_mut_owned(batch).unwrap();
                }
                None => batched = Some(batch),
            }
        }
        let batched = batched.unwrap();

        assert_eq!(batched.height(), eager.height());
        assert_eq!(int_column(&batched), int_column(&eager));
    }

    #[test]
    fn projection_returns_requested_columns_in_order() {
        let blocks = vec![vec![
            [enc_i32(1), enc_str("a")].concat(),
            [enc_i32(2), enc_str("bb")].concat(),
        ]];
        let file = write_e2_file(TWO_COL_XML, &blocks);

        let df = E2Reader::open(file.path())
            .unwrap()
            .into_dataframe_projected(Some(&["s", "x"]))
            .unwrap();

        assert_eq!(df.get_column_names(), vec!["s", "x"]);
        assert_eq!(df.height(), 2);
        assert_eq!(int_column(&df), vec![1, 2]);
    }

    #[test]
    fn decodes_four_byte_int32_in_mixed_type_records() {
        let records = vec![
            [enc_i32(123_456), enc_str("one")].concat(),
            [enc_i32(654_321), enc_str("two")].concat(),
        ];
        let file = write_e2_file(TWO_COL_XML, &[records]);

        let df = E2Reader::open(file.path())
            .unwrap()
            .into_dataframe()
            .unwrap();

        assert_eq!(int_column(&df), vec![123_456, 654_321]);
        let strings: Vec<_> = df
            .column("s")
            .unwrap()
            .str()
            .unwrap()
            .no_null_iter()
            .collect();
        assert_eq!(strings, vec!["one", "two"]);
    }

    #[test]
    fn decodes_mixed_int32_widths_within_one_record() {
        let xml = r#"<RecordInfo><Field name="annual" type="Int32" size="4" /><Field name="weekly" type="Int32" size="4" /></RecordInfo>"#;
        // 0x09 is 4-byte signed (1,560,000), 0x08 is 2-byte signed (30,000).
        let file = write_e2_file(
            xml,
            &[vec![vec![0x09, 0xC0, 0xCD, 0x17, 0x00, 0x08, 0x30, 0x75]]],
        );

        let df = E2Reader::open(file.path())
            .unwrap()
            .into_dataframe()
            .unwrap();

        assert_eq!(
            df.column("annual")
                .unwrap()
                .i32()
                .unwrap()
                .no_null_iter()
                .collect::<Vec<_>>(),
            vec![1_560_000]
        );
        assert_eq!(
            df.column("weekly")
                .unwrap()
                .i32()
                .unwrap()
                .no_null_iter()
                .collect::<Vec<_>>(),
            vec![30_000]
        );
    }

    #[test]
    fn decodes_negative_two_byte_and_four_byte_integers() {
        let xml = r#"<RecordInfo><Field name="i32_neg2" type="Int32" size="4" /><Field name="i64_neg2" type="Int64" size="8" /><Field name="i64_pos4" type="Int64" size="8" /><Field name="i32_neg4" type="Int32" size="4" /></RecordInfo>"#;
        let neg4 = (-50_000i32).to_le_bytes();
        let rec = vec![
            0x08, 0xCA, 0xFF, // -54 in 2 bytes
            0x08, 0xCA, 0xFF, // -54 in 2 bytes
            0x09, 0x1C, 0xDC, 0x00, 0x00, // 56,348 in 4 bytes (too large for signed i16)
            0x09, neg4[0], neg4[1], neg4[2], neg4[3], // -50,000 in 4 bytes
        ];
        let file = write_e2_file(xml, &[vec![rec]]);

        let df = E2Reader::open(file.path())
            .unwrap()
            .into_dataframe()
            .unwrap();

        assert_eq!(
            df.column("i32_neg2")
                .unwrap()
                .i32()
                .unwrap()
                .no_null_iter()
                .collect::<Vec<_>>(),
            vec![-54]
        );
        assert_eq!(
            df.column("i64_neg2")
                .unwrap()
                .i64()
                .unwrap()
                .no_null_iter()
                .collect::<Vec<_>>(),
            vec![-54]
        );
        assert_eq!(
            df.column("i64_pos4")
                .unwrap()
                .i64()
                .unwrap()
                .no_null_iter()
                .collect::<Vec<_>>(),
            vec![56_348]
        );
        assert_eq!(
            df.column("i32_neg4")
                .unwrap()
                .i32()
                .unwrap()
                .no_null_iter()
                .collect::<Vec<_>>(),
            vec![-50_000]
        );
    }

    #[test]
    fn decodes_unsigned_one_byte_integers_above_127() {
        let xml = r#"<RecordInfo><Field name="b" type="Byte" size="1" /><Field name="i16" type="Int16" size="2" /><Field name="i32" type="Int32" size="4" /><Field name="i64" type="Int64" size="8" /></RecordInfo>"#;
        let file = write_e2_file(
            xml,
            &[vec![vec![0x07, 200, 0x07, 200, 0x07, 255, 0x07, 255]]],
        );

        let df = E2Reader::open(file.path())
            .unwrap()
            .into_dataframe()
            .unwrap();

        assert_eq!(
            df.column("b")
                .unwrap()
                .i16()
                .unwrap()
                .no_null_iter()
                .collect::<Vec<_>>(),
            vec![200]
        );
        assert_eq!(
            df.column("i16")
                .unwrap()
                .i16()
                .unwrap()
                .no_null_iter()
                .collect::<Vec<_>>(),
            vec![200]
        );
        assert_eq!(
            df.column("i32")
                .unwrap()
                .i32()
                .unwrap()
                .no_null_iter()
                .collect::<Vec<_>>(),
            vec![255]
        );
        assert_eq!(
            df.column("i64")
                .unwrap()
                .i64()
                .unwrap()
                .no_null_iter()
                .collect::<Vec<_>>(),
            vec![255]
        );
    }

    #[test]
    fn decodes_int32_before_date_without_date_flag() {
        let xml = r#"<RecordInfo><Field name="id" type="Int32" size="4" /><Field name="d" type="Date" size="10" /></RecordInfo>"#;
        // 4-byte Int32 ending with 0x00 high byte followed directly by Date 2016-09-05.
        let file = write_e2_file(
            xml,
            &[vec![vec![
                0x09, 0x41, 0x9A, 0x01, 0x00, 0x0D, 0x7A, 0xA6, 0x00,
            ]]],
        );

        let df = E2Reader::open(file.path())
            .unwrap()
            .into_dataframe()
            .unwrap();

        assert_eq!(
            df.column("id")
                .unwrap()
                .i32()
                .unwrap()
                .no_null_iter()
                .collect::<Vec<_>>(),
            vec![105_025]
        );
        assert_eq!(
            df.column("d").unwrap().date().unwrap().physical().get(0),
            Some(42_618 - 25_569)
        );
    }

    #[test]
    fn native_temporal_and_decimal_columns_keep_their_schema() {
        let xml = r#"<RecordInfo><Field name="t" type="DateTime"/><Field name="n" type="FixedDecimal" size="18" scale="2"/><Field name="w" type="FixedDecimal" size="255"/></RecordInfo>"#;
        let file = write_e2_file(
            xml,
            &[vec![
                vec![0x08 + 1, 55, 4, 1, 0x82, 0x24, 4, 1, 0x80, 0x24],
                vec![0x4e, 0, 0],
            ]],
        );
        let reader = E2Reader::open(file.path()).unwrap();
        let empty = reader.empty_dataframe(None).unwrap();
        let df = reader.into_dataframe().unwrap();
        assert_eq!(empty.schema(), df.schema());
        assert_eq!(
            df.column("t")
                .unwrap()
                .datetime()
                .unwrap()
                .physical()
                .get(0),
            Some(-25_569i64 * 86_400_000_000 + 550_000)
        );
        assert_eq!(
            df.column("n").unwrap().decimal().unwrap().physical().get(0),
            Some(-24)
        );
        assert_eq!(df.column("w").unwrap().str().unwrap().get(0), Some("-24"));
        assert!(df.columns().iter().all(|c| c.null_count() == 1));
    }

    #[test]
    fn rejects_out_of_day_time_and_inexact_decimal() {
        for (ft, bytes) in [
            ("DateTime", vec![0x0b, 0xff, 0xff, 0xff]),
            ("Date", vec![0x0a + 3, 0x82, 0x24, 0x2d]),
            ("FixedDecimal", vec![4, 2, 3, 0x12, 0x30]),
            ("FixedDecimal", vec![4, 2, 2, 0x99, 0x90]),
        ] {
            let xml = format!(
                r#"<RecordInfo><Field name="x" type="{ft}" size="2" scale="2"/></RecordInfo>"#
            );
            let file = write_e2_file(&xml, &[vec![bytes]]);
            let err = E2Reader::open(file.path())
                .unwrap()
                .into_dataframe()
                .unwrap_err();
            assert!(err.to_string().contains("field 'x'"));
        }
    }

    #[test]
    fn decodes_float_zero_prefix() {
        let xml = r#"<RecordInfo><Field name="zero" type="Float" size="4" /><Field name="val" type="Float" size="4" /></RecordInfo>"#;
        let mut rec = vec![0x06, 0x0B];
        rec.extend_from_slice(&1.5f32.to_le_bytes());
        let file = write_e2_file(xml, &[vec![rec]]);

        let df = E2Reader::open(file.path())
            .unwrap()
            .into_dataframe()
            .unwrap();

        assert_eq!(
            df.column("zero")
                .unwrap()
                .f32()
                .unwrap()
                .no_null_iter()
                .collect::<Vec<_>>(),
            vec![0.0]
        );
        assert_eq!(
            df.column("val")
                .unwrap()
                .f32()
                .unwrap()
                .no_null_iter()
                .collect::<Vec<_>>(),
            vec![1.5]
        );
    }

    #[test]
    fn rejects_trailing_bytes_in_record() {
        let file = write_e2_file(ONE_INT_XML, &[vec![vec![0x07, 42, 0x00]]]);
        let err = E2Reader::open(file.path())
            .unwrap()
            .into_dataframe()
            .unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("trailing byte"), "{msg}");
    }

    #[test]
    fn unresolved_blob_reference_is_an_error() {
        let xml = r#"<RecordInfo><Field name="payload" type="V_String" size="64" /></RecordInfo>"#;
        let mut reference = vec![0x11];
        reference.extend_from_slice(&0u32.to_le_bytes());
        reference.extend_from_slice(&4u32.to_le_bytes());
        let file = write_e2_file(xml, &[vec![reference]]);

        let err = E2Reader::open(file.path())
            .unwrap()
            .into_dataframe()
            .unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("payload"), "{msg}");
        assert!(msg.contains("no preceding blob block"), "{msg}");
    }

    #[test]
    fn blob_reference_uses_most_recent_blob_block() {
        let xml = r#"<RecordInfo><Field name="payload" type="V_String" size="64" /></RecordInfo>"#;
        let file = write_e2_file(xml, &[vec![enc_str("placeholder")]]);
        let mut reader = E2Reader::open(file.path()).unwrap();
        reader.blob_blocks.insert(100, b"older".to_vec());
        reader.blob_blocks.insert(200, b"latest-value".to_vec());
        reader.last_blob_offset = Some(200);

        let mut reference = vec![0x11];
        reference.extend_from_slice(&0u32.to_le_bytes());
        reference.extend_from_slice(&6u32.to_le_bytes());
        assert_eq!(
            reader.decode_record(&reference).unwrap(),
            vec![FieldValue::String(Some("latest".to_owned()))]
        );
    }

    #[test]
    fn decode_failure_is_returned_instead_of_an_all_null_row() {
        let xml = r#"<RecordInfo><Field name="x" type="Bool" size="1" /></RecordInfo>"#;
        let file = write_e2_file(xml, &[vec![vec![0xFF]]]);

        let err = E2Reader::open(file.path())
            .unwrap()
            .into_dataframe()
            .unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("failed to decode record 0"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn e2_corpus_files_decode_to_their_declared_record_count() {
        let Ok(corpus_root) = std::env::var("YXDB_CORPUS_DIR") else {
            return;
        };
        let corpus_dir = std::path::Path::new(&corpus_root).join("e2");

        let mut paths: Vec<_> = std::fs::read_dir(&corpus_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("yxdb"))
            })
            .collect();
        paths.sort();
        assert!(
            !paths.is_empty(),
            "E2 corpus directory contains no YXDB files"
        );

        let mut failures = Vec::new();
        for path in paths {
            let expected = E2Reader::open(&path).unwrap().count_records().unwrap();
            let mut reader = E2Reader::open(&path).unwrap();
            reader.set_allow_unverified(true);
            match reader.into_dataframe() {
                Ok(df) if df.height() as u64 == expected => {}
                Ok(df) => failures.push(format!(
                    "{}: decoded {} records, expected {expected}",
                    path.display(),
                    df.height()
                )),
                Err(err) => failures.push(format!("{}: {err}", path.display())),
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn projection_rejects_unknown_column() {
        let file = int_file(4, 4);
        let err = E2Reader::open(file.path())
            .unwrap()
            .into_dataframe_projected(Some(&["nope"]))
            .unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("not found in file"), "unexpected error: {msg}");
    }

    #[test]
    fn count_records_matches_decoded_height() {
        let file = int_file(250, 40);
        let counted = E2Reader::open(file.path())
            .unwrap()
            .count_records()
            .unwrap();
        let df = E2Reader::open(file.path())
            .unwrap()
            .into_dataframe()
            .unwrap();
        assert_eq!(counted, 250);
        assert_eq!(counted as usize, df.height());
    }

    #[test]
    fn empty_file_yields_zero_rows_with_schema() {
        let file = write_e2_file(TWO_COL_XML, &[]);
        let df = E2Reader::open(file.path())
            .unwrap()
            .into_dataframe()
            .unwrap();
        assert_eq!(df.height(), 0);
        assert_eq!(df.get_column_names(), vec!["x", "s"]);

        let mut reader = E2Reader::open(file.path()).unwrap();
        assert!(reader.next_batch(64, None).unwrap().is_none());
    }
}
