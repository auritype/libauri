//! Reads the safetensors file `neural/export.py` writes. The format is specified in
//! `docs/format.md`.
//!
//! The layout is a little-endian `u64` header length, that many bytes of JSON describing every
//! tensor, then the tensor data. Offsets in the header are relative to the start of the data
//! section. Parsing it here rather than through a library keeps the crate free of dependencies
//! outside the ones the workspace already carries.
//!
//! Security: model files are untrusted binaries loaded inside the IME process. Tensors are decoded
//! lazily on demand by explicit whitelist (`take` / `take_tensor`), header size is bounded,
//! non-finite floats (`NaN`/`Inf`) are rejected, and cumulative decoded bytes are capped against
//! overlapping `data_offsets` zip-bomb amplification.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::ModelError;

/// Upper bound on JSON header size (16 MiB) to block header OOM DoS on hostile files.
const MAX_HEADER_BYTES: usize = 16 * 1024 * 1024;

/// Maximum amplification ratio allowed between total decoded float/i8 bytes and raw file data
/// section size (F16 -> F32 legitimately expands 2×; allow 4× slack + 1 MiB for tiny models).
const MAX_EXPANSION_FACTOR: usize = 4;
const MIN_DECODE_BUDGET: usize = 1024 * 1024;

#[derive(Deserialize)]
struct Entry {
    dtype: String,
    shape: Vec<usize>,
    data_offsets: [usize; 2],
}

/// One tensor as it will be held for the life of the model.
///
/// Quantized matrices keep their `i8` values and their per-row scales instead of being expanded to
/// `f32` on load. The scale is a constant factor for a whole output row, so it comes out of the dot
/// product and is applied once to the result — the arithmetic is the same, and the weights occupy a
/// quarter of the memory. That matters because the model is loaded inside an iOS keyboard
/// extension, where expanding a 4.5 MB file to 24.5 MB resident is most of the process budget.
pub enum Tensor {
    Float(Vec<f32>),
    Quantized { values: Vec<i8>, scales: Vec<f32> },
}

impl Tensor {
    pub fn len(&self) -> usize {
        match self {
            Tensor::Float(values) => values.len(),
            Tensor::Quantized { values, .. } => values.len(),
        }
    }
}

/// Parsed safetensors directory over borrowed input bytes. Tensors are validated and materialized
/// only when explicitly requested by the model loader.
pub struct Weights<'a> {
    data: &'a [u8],
    entries: BTreeMap<String, Entry>,
    metadata: BTreeMap<String, String>,
    decoded_bytes: usize,
    decode_budget: usize,
}

impl<'a> Weights<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, ModelError> {
        let length_bytes: [u8; 8] = bytes
            .get(..8)
            .ok_or(ModelError::Truncated)?
            .try_into()
            .map_err(|_| ModelError::Truncated)?;
        // The length comes from the file, so it can be anything. Adding it to the eight byte prefix
        // without checking overflows on a hostile value, and an overflow here is a panic in a debug
        // build and a wrapped index in a release one.
        let header_len =
            usize::try_from(u64::from_le_bytes(length_bytes)).map_err(|_| ModelError::Truncated)?;
        if header_len > MAX_HEADER_BYTES {
            return Err(ModelError::Header(format!(
                "header length {header_len} exceeds limit {MAX_HEADER_BYTES}"
            )));
        }
        let header_end = header_len.checked_add(8).ok_or(ModelError::Truncated)?;
        let header = bytes.get(8..header_end).ok_or(ModelError::Truncated)?;
        let data = bytes.get(header_end..).ok_or(ModelError::Truncated)?;

        let mut raw: BTreeMap<String, serde_json::Value> = serde_json::from_slice(header)
            .map_err(|error| ModelError::Header(error.to_string()))?;
        let metadata = match raw.remove("__metadata__") {
            Some(value) => serde_json::from_value(value)
                .map_err(|error| ModelError::Header(error.to_string()))?,
            None => BTreeMap::new(),
        };

        let mut entries: BTreeMap<String, Entry> = BTreeMap::new();
        for (name, value) in raw {
            let entry: Entry = serde_json::from_value(value)
                .map_err(|error| ModelError::Header(format!("{name}: {error}")))?;
            entries.insert(name, entry);
        }

        let decode_budget = data
            .len()
            .saturating_mul(MAX_EXPANSION_FACTOR)
            .max(MIN_DECODE_BUDGET);

        Ok(Self {
            data,
            entries,
            metadata,
            decoded_bytes: 0,
            decode_budget,
        })
    }

    fn charge_budget(&mut self, bytes: usize, name: &str) -> Result<(), ModelError> {
        let next = self
            .decoded_bytes
            .checked_add(bytes)
            .ok_or_else(|| ModelError::Header(format!("{name}: decoded size overflow")))?;
        if next > self.decode_budget {
            return Err(ModelError::Header(format!(
                "{name}: cumulative decoded size {next} exceeds budget {}",
                self.decode_budget
            )));
        }
        self.decoded_bytes = next;
        Ok(())
    }

    /// Takes a tensor that must be plain `f32` (RMSNorm weights, RoPE tables, `input_mix`):
    /// export never quantizes these small / sensitive tensors.
    pub fn take(&mut self, name: &str) -> Result<Vec<f32>, ModelError> {
        match self.take_tensor(name)? {
            Tensor::Float(values) => Ok(values),
            Tensor::Quantized { .. } => Err(ModelError::Header(format!(
                "{name} is quantized, but this tensor is never quantized by export.py"
            ))),
        }
    }

    pub fn take_tensor(&mut self, name: &str) -> Result<Tensor, ModelError> {
        let entry = self
            .entries
            .remove(name)
            .ok_or_else(|| ModelError::MissingTensor(name.to_owned()))?;
        let expected = checked_shape_elements(&entry.shape, name)?;

        let values = match entry.dtype.as_str() {
            "F32" => {
                let raw = slice(self.data, &entry)?;
                if raw.len() != expected.checked_mul(4).ok_or(ModelError::Truncated)? {
                    return Err(ModelError::Header(format!(
                        "{name}: shape does not match data"
                    )));
                }
                self.charge_budget(raw.len(), name)?;
                Tensor::Float(read_f32_bytes(raw, name)?)
            }
            "F16" => {
                let raw = slice(self.data, &entry)?;
                if raw.len() != expected.checked_mul(2).ok_or(ModelError::Truncated)? {
                    return Err(ModelError::Header(format!(
                        "{name}: shape does not match data"
                    )));
                }
                let out_bytes = expected.checked_mul(4).ok_or(ModelError::Truncated)?;
                self.charge_budget(out_bytes, name)?;
                Tensor::Float(read_f16_bytes(raw, name)?)
            }
            "I8" => {
                let scale_name = format!("{name}.scale");
                let scale_entry = self
                    .entries
                    .remove(&scale_name)
                    .ok_or_else(|| ModelError::Header(format!("{name}: missing scale")))?;
                if scale_entry.dtype != "F32" {
                    return Err(ModelError::Header(format!(
                        "{scale_name}: expected F32 scale, got {}",
                        scale_entry.dtype
                    )));
                }
                let scale_expected = checked_shape_elements(&scale_entry.shape, &scale_name)?;
                let scale_raw = slice(self.data, &scale_entry)?;
                if scale_raw.len() != scale_expected.checked_mul(4).ok_or(ModelError::Truncated)? {
                    return Err(ModelError::Header(format!(
                        "{scale_name}: shape does not match data"
                    )));
                }
                let raw = slice(self.data, &entry)?;
                if raw.len() != expected {
                    return Err(ModelError::Header(format!(
                        "{name}: shape does not match data"
                    )));
                }
                let out_bytes = raw
                    .len()
                    .checked_add(scale_raw.len())
                    .ok_or(ModelError::Truncated)?;
                self.charge_budget(out_bytes, name)?;
                let scales = read_f32_bytes(scale_raw, &scale_name)?;
                read_i8_bytes(raw, &entry, scales)?
            }
            other => return Err(ModelError::Header(format!("{name}: dtype {other}"))),
        };
        Ok(values)
    }

    pub fn metadata(&self, key: &str) -> Result<&str, ModelError> {
        self.metadata
            .get(key)
            .map(String::as_str)
            .ok_or_else(|| ModelError::MissingMetadata(key.to_owned()))
    }
}

fn checked_shape_elements(shape: &[usize], name: &str) -> Result<usize, ModelError> {
    shape
        .iter()
        .try_fold(1usize, |total, dimension| total.checked_mul(*dimension))
        .ok_or_else(|| ModelError::Header(format!("{name}: shape overflows")))
}

fn slice<'a>(data: &'a [u8], entry: &Entry) -> Result<&'a [u8], ModelError> {
    let [start, end] = entry.data_offsets;
    if start > end {
        return Err(ModelError::Truncated);
    }
    data.get(start..end).ok_or(ModelError::Truncated)
}

fn read_f32_bytes(raw: &[u8], name: &str) -> Result<Vec<f32>, ModelError> {
    let mut out = Vec::with_capacity(raw.len() / 4);
    for b in raw.chunks_exact(4) {
        let value = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        if !value.is_finite() {
            return Err(ModelError::Header(format!(
                "{name}: non-finite float weight"
            )));
        }
        out.push(value);
    }
    Ok(out)
}

fn read_f16_bytes(raw: &[u8], name: &str) -> Result<Vec<f32>, ModelError> {
    let mut out = Vec::with_capacity(raw.len() / 2);
    for b in raw.chunks_exact(2) {
        let value = half_to_f32(u16::from_le_bytes([b[0], b[1]]));
        if !value.is_finite() {
            return Err(ModelError::Header(format!("{name}: non-finite f16 weight")));
        }
        out.push(value);
    }
    Ok(out)
}

/// Quantization is symmetric and per output row, so the scale index is the row index.
fn read_i8_bytes(bytes: &[u8], entry: &Entry, scales: Vec<f32>) -> Result<Tensor, ModelError> {
    let rows = *entry.shape.first().unwrap_or(&0);
    if rows == 0 || scales.len() != rows {
        return Err(ModelError::Header(
            "scale length does not match rows".into(),
        ));
    }
    Ok(Tensor::Quantized {
        values: bytes.iter().map(|&byte| byte as i8).collect(),
        scales,
    })
}

/// IEEE 754 binary16 to binary32. Subnormals are rare in trained weights but are handled rather
/// than flushed, because silently mapping them to zero would be a difference the caller cannot see.
fn half_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let exponent = u32::from((bits >> 10) & 0x1f);
    let mantissa = u32::from(bits & 0x03ff);
    if exponent == 0 {
        if mantissa == 0 {
            return f32::from_bits(sign);
        }
        // Renormalize. A subnormal half is `mantissa * 2^-24`, so its leading set bit sits at
        // `31 - leading_zeros` and the unbiased exponent is that index minus 24.
        let leading = mantissa.leading_zeros();
        let exponent = 134 - leading;
        let mantissa = (mantissa << (leading - 8)) & 0x007f_ffff;
        return f32::from_bits(sign | (exponent << 23) | mantissa);
    }
    if exponent == 0x1f {
        return f32::from_bits(sign | 0x7f80_0000 | (mantissa << 13));
    }
    f32::from_bits(sign | ((exponent + 127 - 15) << 23) | (mantissa << 13))
}

#[cfg(test)]
mod tests {
    use super::{half_to_f32, Weights};

    fn make_safetensors(header: &str, data: &[u8]) -> Vec<u8> {
        let hbytes = header.as_bytes();
        let mut buf = Vec::with_capacity(8 + hbytes.len() + data.len());
        buf.extend_from_slice(&(hbytes.len() as u64).to_le_bytes());
        buf.extend_from_slice(hbytes);
        buf.extend_from_slice(data);
        buf
    }

    #[test]
    fn converts_representative_halves() {
        assert_eq!(half_to_f32(0x0000), 0.0);
        assert_eq!(half_to_f32(0x8000), -0.0);
        assert_eq!(half_to_f32(0x3c00), 1.0);
        assert_eq!(half_to_f32(0xc000), -2.0);
        assert_eq!(half_to_f32(0x3555), 0.333_251_95);
        // Subnormals, which the renormalizing branch has to reach. A subnormal half is exactly
        // `mantissa * 2^-24`, and every such value is representable in f32, so these are exact.
        assert_eq!(half_to_f32(0x03ff), 1023.0 / 16_777_216.0);
        assert_eq!(half_to_f32(0x0001), 1.0 / 16_777_216.0);
        assert_eq!(half_to_f32(0x0200), 512.0 / 16_777_216.0);
        assert_eq!(half_to_f32(0x8001), -1.0 / 16_777_216.0);
        assert!(half_to_f32(0x7c00).is_infinite());
        assert!(half_to_f32(0x7e00).is_nan());
    }

    #[test]
    fn rejects_non_finite_weights_and_oversized_header() {
        let nan_bytes = f32::NAN.to_le_bytes();
        let bytes = make_safetensors(
            r#"{"w":{"dtype":"F32","shape":[1],"data_offsets":[0,4]}}"#,
            &nan_bytes,
        );
        let mut w = Weights::parse(&bytes).expect("parse header");
        assert!(w.take("w").is_err(), "NaN weight must be rejected");

        let inf_half = 0x7c00u16.to_le_bytes();
        let bytes_f16 = make_safetensors(
            r#"{"w":{"dtype":"F16","shape":[1],"data_offsets":[0,2]}}"#,
            &inf_half,
        );
        let mut w16 = Weights::parse(&bytes_f16).expect("parse header");
        assert!(w16.take("w").is_err(), "Inf F16 weight must be rejected");

        let mut huge_header = Vec::new();
        huge_header.extend_from_slice(&((super::MAX_HEADER_BYTES as u64) + 1).to_le_bytes());
        assert!(Weights::parse(&huge_header).is_err());
    }

    #[test]
    fn unused_aliased_tensors_are_not_materialized_and_budget_caps_overlap() {
        // 512 KiB of zeroes, referenced by 10 overlapping F16 aliases (~10 MiB decoded if all taken).
        let data = vec![0u8; 512 * 1024];
        let mut entries = Vec::new();
        for i in 0..10 {
            entries.push(format!(
                r#""t{i}":{{"dtype":"F16","shape":[262144],"data_offsets":[0,524288]}}"#
            ));
        }
        let header = format!("{{{}}}", entries.join(","));
        let bytes = make_safetensors(&header, &data);
        let mut w = Weights::parse(&bytes).expect("lazy parse succeeds without decoding aliases");
        // Taking two (2 MiB total <= 2 MiB budget) succeeds; taking a third exceeds the 4× budget.
        assert!(w.take("t0").is_ok());
        assert!(w.take("t1").is_ok());
        assert!(
            w.take("t2").is_err(),
            "overlapping zip-bomb amplification must be capped"
        );
    }
}
