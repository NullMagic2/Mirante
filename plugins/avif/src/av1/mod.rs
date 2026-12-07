//! Module: mirante_format_avif::av1
//! Purpose: Decodes AV1 key frames (as AVIF stores them) into sample planes.
//! Created: 2026-12-06
//! Architecture: types.rs is shared; transform.rs, predict.rs, deblock.rs,
//! cdef.rs and restoration.rs are the numeric kernels; the bitstream, entropy
//! decoding and block parsing drive them. Ported from dav1d (BSD-2-Clause).

pub mod bits;
pub mod block;
pub mod cdef;
pub mod cdf_tables;
pub mod deblock;
pub mod frame;
pub mod intrabc;
pub mod msac;
pub mod obu;
pub mod palette;
pub mod predict;
pub mod quant;
pub mod quant_tables;
pub mod residual;
pub mod restoration;
pub mod scan;
pub mod transform;
pub mod types;
