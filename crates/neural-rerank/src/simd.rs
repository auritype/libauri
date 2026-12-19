//! Runtime-dispatched SIMD kernels for [`crate`] (`auri-neural-rerank`).
//!
//! Only this module may contain `unsafe`. Scalar fallbacks stay easy to audit.
//! Every public-to-crate entry point validates all slice bounds with runtime `assert!` (and
//! overflow-checked arithmetic) before entering any `unsafe` kernel, so release builds can never
//! perform out-of-bounds raw-pointer reads or writes.
//!
//! Kernels replace the hottest inner loops:
//!
//! - [`dot_f32`], [`dot_f32_rows`], [`dot_f32_heads`], [`dot_f32_heads_split`] — attention QK^T;
//! - [`axpy_f32`] — attention V weighted accumulation;
//! - [`dot_i8`], [`dot_i8_many`], [`dot_i8_mat`] — W8A32 (f32 activation × int8 weight) GEMV/GEMM.
//!
//! Every accelerated path has a scalar fallback. Dispatch is per call through
//! `is_x86_feature_detected!` / `is_aarch64_feature_detected!`; no build-time
//! `target-cpu=native` is required, so packaged binaries stay portable.

#![allow(clippy::missing_safety_doc)]

/// Scalar f32 dot product; also the fallback and the golden reference.
#[inline]
pub(crate) fn dot_f32_scalar(a: &[f32], b: &[f32]) -> f32 {
    const LANES: usize = 8;
    let mut partial = [0.0f32; LANES];
    let left = a.chunks_exact(LANES);
    let right = b.chunks_exact(LANES);
    let (tail_left, tail_right) = (left.remainder(), right.remainder());
    for (x, y) in left.zip(right) {
        for lane in 0..LANES {
            partial[lane] += x[lane] * y[lane];
        }
    }
    let mut total = partial.iter().sum::<f32>();
    for (x, y) in tail_left.iter().zip(tail_right) {
        total += x * y;
    }
    total
}

/// Scalar W8A32 dot product: `sum(a[i] * b[i])` with `b` as `i8`.
#[inline]
pub(crate) fn dot_i8_scalar(a: &[f32], b: &[i8]) -> f32 {
    const LANES: usize = 8;
    let mut partial = [0.0f32; LANES];
    let left = a.chunks_exact(LANES);
    let right = b.chunks_exact(LANES);
    let (tail_left, tail_right) = (left.remainder(), right.remainder());
    for (x, y) in left.zip(right) {
        for lane in 0..LANES {
            partial[lane] += x[lane] * f32::from(y[lane]);
        }
    }
    let mut total = partial.iter().sum::<f32>();
    for (x, y) in tail_left.iter().zip(tail_right) {
        total += x * f32::from(*y);
    }
    total
}

/// W8A32 dot product for many contiguous rows, dispatching once.
///
/// The vocabulary projection has thousands of rows; calling [`dot_i8`] per row
/// would repeat feature detection and the dispatch branch thousands of times.
#[inline]
pub(crate) fn dot_i8_many(x: &[f32], rows: &[i8], width: usize, scales: &[f32], out: &mut [f32]) {
    let count = out.len().min(scales.len());
    if count == 0 {
        return;
    }
    assert!(x.len() >= width, "dot_i8_many: x too short");
    let needed = count
        .checked_mul(width)
        .expect("dot_i8_many: count * width overflow");
    assert!(rows.len() >= needed, "dot_i8_many: rows buffer too short");
    let x = &x[..width];
    #[cfg(not(feature = "force-scalar"))]
    {
        #[cfg(target_arch = "x86_64")]
        {
            if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
                // SAFETY: feature check and runtime bounds asserts above guarantee valid accesses.
                unsafe {
                    x86::dot_i8_many_avx2(x, rows, width, scales, &mut out[..count]);
                }
                return;
            }
            if std::is_x86_feature_detected!("avx") && std::is_x86_feature_detected!("sse4.1") {
                // SAFETY: AVX+SSE4.1 and bounds verified above.
                unsafe {
                    x86::dot_i8_many_avx(x, rows, width, scales, &mut out[..count]);
                }
                return;
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            if std::arch::is_aarch64_feature_detected!("neon") {
                // SAFETY: NEON and bounds verified above.
                unsafe {
                    neon::dot_i8_many_neon(x, rows, width, scales, &mut out[..count]);
                }
                return;
            }
        }
    }
    for (index, slot) in out.iter_mut().take(count).enumerate() {
        let row = &rows[index * width..(index + 1) * width];
        *slot = dot_i8_scalar(x, row) * scales[index];
    }
}

/// W8A32 matrix-matrix multiply: `out[m * outputs + o] = dot(x[m], w[o]) * scales[o]`.
///
/// Shares weight loads and `i8 -> f32` widening across up to 3 input rows per inner pass while
/// keeping every output bit-identical to calling [`dot_i8_many`] per input row.
#[inline]
pub(crate) fn dot_i8_mat(
    x: &[f32],
    m_rows: usize,
    width: usize,
    weights: &[i8],
    outputs: usize,
    scales: &[f32],
    out: &mut [f32],
) {
    if m_rows == 0 || outputs == 0 {
        return;
    }
    if m_rows == 1 {
        dot_i8_many(&x[..width], weights, width, scales, &mut out[..outputs]);
        return;
    }
    let x_need = m_rows
        .checked_mul(width)
        .expect("dot_i8_mat: m_rows * width overflow");
    let w_need = outputs
        .checked_mul(width)
        .expect("dot_i8_mat: outputs * width overflow");
    let out_need = m_rows
        .checked_mul(outputs)
        .expect("dot_i8_mat: m_rows * outputs overflow");
    assert!(x.len() >= x_need, "dot_i8_mat: x too short");
    assert!(weights.len() >= w_need, "dot_i8_mat: weights too short");
    assert!(scales.len() >= outputs, "dot_i8_mat: scales too short");
    assert!(out.len() >= out_need, "dot_i8_mat: out too short");

    #[cfg(not(feature = "force-scalar"))]
    {
        #[cfg(target_arch = "x86_64")]
        {
            if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
                // SAFETY: AVX2+FMA and all matrix bounds verified above.
                unsafe {
                    x86::dot_i8_mat_avx2(x, m_rows, width, weights, outputs, scales, out);
                }
                return;
            }
            if std::is_x86_feature_detected!("avx") && std::is_x86_feature_detected!("sse4.1") {
                // SAFETY: AVX+SSE4.1 and all matrix bounds verified above.
                unsafe {
                    for row in 0..m_rows {
                        x86::dot_i8_many_avx(
                            &x[row * width..(row + 1) * width],
                            weights,
                            width,
                            scales,
                            &mut out[row * outputs..(row + 1) * outputs],
                        );
                    }
                }
                return;
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            if std::arch::is_aarch64_feature_detected!("neon") {
                // SAFETY: NEON and all matrix bounds verified above.
                unsafe {
                    neon::dot_i8_mat_neon(x, m_rows, width, weights, outputs, scales, out);
                }
                return;
            }
        }
    }
    for row in 0..m_rows {
        let source = &x[row * width..(row + 1) * width];
        let target = &mut out[row * outputs..(row + 1) * outputs];
        for (index, slot) in target.iter_mut().enumerate() {
            let w_row = &weights[index * width..(index + 1) * width];
            *slot = dot_i8_scalar(source, w_row) * scales[index];
        }
    }
}

/// Vectorized `dst[i] += weight * src[i]` preserving IEEE-754 mul+add rounding order.
#[inline]
pub(crate) fn axpy_f32(dst: &mut [f32], src: &[f32], weight: f32) {
    let n = dst.len().min(src.len());
    #[cfg(not(feature = "force-scalar"))]
    {
        #[cfg(target_arch = "x86_64")]
        {
            if std::is_x86_feature_detected!("avx") {
                // SAFETY: AVX verified above and `n <= min(dst.len(), src.len())`.
                unsafe {
                    x86::axpy_f32_avx(dst, src, weight, n);
                }
                return;
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            if std::arch::is_aarch64_feature_detected!("neon") {
                // SAFETY: NEON verified above and `n <= min(dst.len(), src.len())`.
                unsafe {
                    neon::axpy_f32_neon(dst, src, weight, n);
                }
                return;
            }
        }
    }
    for (slot, &item) in dst[..n].iter_mut().zip(&src[..n]) {
        *slot += weight * item;
    }
}

/// f32 dot product with runtime SIMD dispatch.
#[inline]
pub(crate) fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    #[cfg(feature = "force-scalar")]
    {
        dot_f32_scalar(a, b)
    }
    #[cfg(not(feature = "force-scalar"))]
    {
        #[cfg(target_arch = "x86_64")]
        {
            if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
                // SAFETY: the feature check above guarantees AVX2/FMA.
                return unsafe { x86::dot_f32_avx2(a, b) };
            }
            if std::is_x86_feature_detected!("avx") && std::is_x86_feature_detected!("ssse3") {
                // SAFETY: AVX+SSSE3 checked above.
                return unsafe { x86::dot_f32_avx(a, b) };
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            if std::arch::is_aarch64_feature_detected!("neon") {
                // SAFETY: NEON is guaranteed by the feature check.
                return unsafe { neon::dot_f32_neon(a, b) };
            }
        }
        dot_f32_scalar(a, b)
    }
}

/// f32 dot products of one query against many strided rows, dispatching once.
pub(crate) fn dot_f32_rows(
    query: &[f32],
    keys: &[f32],
    stride: usize,
    count: usize,
    out: &mut [f32],
) {
    let count = count.min(out.len());
    if count == 0 || query.is_empty() {
        for slot in out.iter_mut().take(count) {
            *slot = 0.0;
        }
        return;
    }
    let keys_need = (count - 1)
        .checked_mul(stride)
        .and_then(|off| off.checked_add(query.len()))
        .expect("dot_f32_rows: index overflow");
    assert!(
        keys.len() >= keys_need,
        "dot_f32_rows: keys buffer too short"
    );
    #[cfg(not(feature = "force-scalar"))]
    {
        #[cfg(target_arch = "x86_64")]
        {
            if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
                // SAFETY: AVX2+FMA and slice bounds verified above.
                unsafe {
                    x86::dot_f32_rows_avx2(query, keys, stride, count, &mut out[..count]);
                }
                return;
            }
            if std::is_x86_feature_detected!("avx") && std::is_x86_feature_detected!("ssse3") {
                // SAFETY: AVX+SSSE3 and slice bounds verified above.
                unsafe {
                    x86::dot_f32_rows_avx(query, keys, stride, count, &mut out[..count]);
                }
                return;
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            if std::arch::is_aarch64_feature_detected!("neon") {
                // SAFETY: NEON and slice bounds verified above.
                unsafe {
                    neon::dot_f32_rows_neon(query, keys, stride, count, &mut out[..count]);
                }
                return;
            }
        }
    }
    for (index, slot) in out.iter_mut().take(count).enumerate() {
        *slot = dot_f32_scalar(query, &keys[index * stride..index * stride + query.len()]);
    }
}

/// Attention scores of one query row against every visible key, for all heads.
///
/// Writes `out[head * out_stride + out_offset + step]` (where `out_stride == count` and
/// `out_offset == 0` for the contiguous call).
pub(crate) fn dot_f32_heads(
    query: &[f32],
    keys: &[f32],
    stride: usize,
    width: usize,
    count: usize,
    heads: usize,
    out: &mut [f32],
) {
    dot_f32_heads_strided(query, keys, stride, width, count, heads, out, count, 0);
}

/// Strided variant of [`dot_f32_heads`] writing into `out[head * out_stride + out_offset + step]`.
/// Enables zero-copy attention over split `(prefix_keys, tail_keys)` segments without cloning KV.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dot_f32_heads_strided(
    query: &[f32],
    keys: &[f32],
    stride: usize,
    width: usize,
    count: usize,
    heads: usize,
    out: &mut [f32],
    out_stride: usize,
    out_offset: usize,
) {
    if heads == 0 || count == 0 {
        return;
    }
    let q_need = heads
        .checked_mul(width)
        .expect("dot_f32_heads: heads * width overflow");
    let step_end = out_offset
        .checked_add(count)
        .expect("dot_f32_heads: out_offset + count overflow");
    assert!(
        step_end <= out_stride,
        "dot_f32_heads: out_offset + count > out_stride"
    );
    let out_need = (heads - 1)
        .checked_mul(out_stride)
        .and_then(|base| base.checked_add(step_end))
        .expect("dot_f32_heads: out index overflow");
    if width == 0 {
        for head in 0..heads {
            let start = head.saturating_mul(out_stride).saturating_add(out_offset);
            if start >= out.len() {
                break;
            }
            let end = start.saturating_add(count).min(out.len());
            out[start..end].fill(0.0);
        }
        return;
    }
    let keys_need = (count - 1)
        .checked_mul(stride)
        .and_then(|off| off.checked_add(q_need))
        .expect("dot_f32_heads: keys index overflow");
    assert!(out.len() >= out_need, "dot_f32_heads: out buffer too short");
    assert!(
        query.len() >= q_need,
        "dot_f32_heads: query buffer too short"
    );
    assert!(
        keys.len() >= keys_need,
        "dot_f32_heads: keys buffer too short"
    );
    #[cfg(not(feature = "force-scalar"))]
    {
        #[cfg(target_arch = "x86_64")]
        {
            if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
                // SAFETY: AVX2+FMA and all query/keys/out bounds verified above.
                unsafe {
                    x86::dot_f32_heads_avx2(
                        query, keys, stride, width, count, heads, out, out_stride, out_offset,
                    );
                }
                return;
            }
            if std::is_x86_feature_detected!("avx") && std::is_x86_feature_detected!("ssse3") {
                // SAFETY: AVX+SSSE3 and all query/keys/out bounds verified above.
                unsafe {
                    x86::dot_f32_heads_avx(
                        query, keys, stride, width, count, heads, out, out_stride, out_offset,
                    );
                }
                return;
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            if std::arch::is_aarch64_feature_detected!("neon") {
                // SAFETY: NEON and all query/keys/out bounds verified above.
                unsafe {
                    neon::dot_f32_heads_neon(
                        query, keys, stride, width, count, heads, out, out_stride, out_offset,
                    );
                }
                return;
            }
        }
    }
    for step in 0..count {
        for head in 0..heads {
            let q = &query[head * width..head * width + width];
            let key = &keys[step * stride + head * width..step * stride + head * width + width];
            out[head * out_stride + out_offset + step] = dot_f32_scalar(q, key);
        }
    }
}

/// W8A32 dot product with runtime SIMD dispatch.
#[inline]
pub(crate) fn dot_i8(a: &[f32], b: &[i8]) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    #[cfg(feature = "force-scalar")]
    {
        dot_i8_scalar(a, b)
    }
    #[cfg(not(feature = "force-scalar"))]
    {
        #[cfg(target_arch = "x86_64")]
        {
            if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
                // SAFETY: the feature check above guarantees AVX2/FMA.
                return unsafe { x86::dot_i8_avx2(a, b) };
            }
            if std::is_x86_feature_detected!("avx") && std::is_x86_feature_detected!("sse4.1") {
                // SAFETY: AVX+SSE4.1 checked above.
                return unsafe { x86::dot_i8_avx(a, b) };
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            if std::arch::is_aarch64_feature_detected!("neon") {
                // SAFETY: NEON is guaranteed by the feature check.
                return unsafe { neon::dot_i8_neon(a, b) };
            }
        }
        dot_i8_scalar(a, b)
    }
}

/// Which kernel tier the dot products will take. Diagnostics only.
#[cfg(test)]
pub(crate) fn active_backend() -> &'static str {
    #[cfg(feature = "force-scalar")]
    {
        "scalar"
    }
    #[cfg(not(feature = "force-scalar"))]
    {
        #[cfg(target_arch = "x86_64")]
        {
            if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
                return "avx2+fma";
            }
            if std::is_x86_feature_detected!("avx")
                && std::is_x86_feature_detected!("sse4.1")
                && std::is_x86_feature_detected!("ssse3")
            {
                return "avx";
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            if std::arch::is_aarch64_feature_detected!("neon") {
                return "neon";
            }
        }
        "scalar"
    }
}

#[cfg(all(target_arch = "x86_64", not(feature = "force-scalar")))]
mod x86 {
    use std::arch::x86_64::*;

    /// Horizontal sum of 8 floats: computes `((s0+s1)+(s2+s3))` after folding hi+lo 128-bit lanes,
    /// avoiding slow multi-uop `_mm_hadd_ps` while keeping identical IEEE-754 summation order.
    #[inline]
    unsafe fn hsum256(v: __m256) -> f32 {
        let hi = _mm256_extractf128_ps(v, 1);
        let lo = _mm256_castps256_ps128(v);
        let sum = _mm_add_ps(hi, lo); // [s0, s1, s2, s3]
        let swapped = _mm_shuffle_ps(sum, sum, 0b10_11_00_01); // [s1, s0, s3, s2]
        let pairs = _mm_add_ps(sum, swapped); // [s0+s1, s1+s0, s2+s3, s3+s2]
        let high_pair = _mm_movehl_ps(pairs, pairs); // [s2+s3, s3+s2, ...]
        _mm_cvtss_f32(_mm_add_ss(pairs, high_pair))
    }

    #[target_feature(enable = "avx")]
    pub unsafe fn axpy_f32_avx(dst: &mut [f32], src: &[f32], weight: f32, n: usize) {
        let w = _mm256_set1_ps(weight);
        let mut i = 0usize;
        let dp = dst.as_mut_ptr();
        let sp = src.as_ptr();
        while i + 32 <= n {
            let d0 = _mm256_loadu_ps(dp.add(i));
            let d1 = _mm256_loadu_ps(dp.add(i + 8));
            let d2 = _mm256_loadu_ps(dp.add(i + 16));
            let d3 = _mm256_loadu_ps(dp.add(i + 24));
            let s0 = _mm256_loadu_ps(sp.add(i));
            let s1 = _mm256_loadu_ps(sp.add(i + 8));
            let s2 = _mm256_loadu_ps(sp.add(i + 16));
            let s3 = _mm256_loadu_ps(sp.add(i + 24));
            _mm256_storeu_ps(dp.add(i), _mm256_add_ps(d0, _mm256_mul_ps(w, s0)));
            _mm256_storeu_ps(dp.add(i + 8), _mm256_add_ps(d1, _mm256_mul_ps(w, s1)));
            _mm256_storeu_ps(dp.add(i + 16), _mm256_add_ps(d2, _mm256_mul_ps(w, s2)));
            _mm256_storeu_ps(dp.add(i + 24), _mm256_add_ps(d3, _mm256_mul_ps(w, s3)));
            i += 32;
        }
        while i + 8 <= n {
            let d = _mm256_loadu_ps(dp.add(i));
            let s = _mm256_loadu_ps(sp.add(i));
            _mm256_storeu_ps(dp.add(i), _mm256_add_ps(d, _mm256_mul_ps(w, s)));
            i += 8;
        }
        while i < n {
            *dp.add(i) += weight * *sp.add(i);
            i += 1;
        }
    }

    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn dot_f32_avx2(a: &[f32], b: &[f32]) -> f32 {
        let n = a.len().min(b.len());
        let mut i = 0usize;
        let mut acc0 = _mm256_setzero_ps();
        let mut acc1 = _mm256_setzero_ps();
        let mut acc2 = _mm256_setzero_ps();
        let mut acc3 = _mm256_setzero_ps();
        while i + 32 <= n {
            let a0 = _mm256_loadu_ps(a.as_ptr().add(i));
            let a1 = _mm256_loadu_ps(a.as_ptr().add(i + 8));
            let a2 = _mm256_loadu_ps(a.as_ptr().add(i + 16));
            let a3 = _mm256_loadu_ps(a.as_ptr().add(i + 24));
            let b0 = _mm256_loadu_ps(b.as_ptr().add(i));
            let b1 = _mm256_loadu_ps(b.as_ptr().add(i + 8));
            let b2 = _mm256_loadu_ps(b.as_ptr().add(i + 16));
            let b3 = _mm256_loadu_ps(b.as_ptr().add(i + 24));
            acc0 = _mm256_fmadd_ps(a0, b0, acc0);
            acc1 = _mm256_fmadd_ps(a1, b1, acc1);
            acc2 = _mm256_fmadd_ps(a2, b2, acc2);
            acc3 = _mm256_fmadd_ps(a3, b3, acc3);
            i += 32;
        }
        while i + 8 <= n {
            let av = _mm256_loadu_ps(a.as_ptr().add(i));
            let bv = _mm256_loadu_ps(b.as_ptr().add(i));
            acc0 = _mm256_fmadd_ps(av, bv, acc0);
            i += 8;
        }
        let mut total = hsum256(_mm256_add_ps(
            _mm256_add_ps(acc0, acc1),
            _mm256_add_ps(acc2, acc3),
        ));
        while i < n {
            total += *a.get_unchecked(i) * *b.get_unchecked(i);
            i += 1;
        }
        total
    }

    /// 3-row blocked W8A32 GEMV: loads each 8-float chunk of `x` once and FMA-accumulates into
    /// three output rows simultaneously (12 YMM accumulators + 1 YMM `x` + 3 YMM `b` = 16 YMMs).
    /// Produces bit-identical results to calling `dot_i8_avx2` per row.
    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn dot_i8_many_avx2(
        x: &[f32],
        rows: &[i8],
        width: usize,
        scales: &[f32],
        out: &mut [f32],
    ) {
        let count = out.len();
        let xp = x.as_ptr();
        let rp = rows.as_ptr();
        let mut index = 0usize;
        while index + 3 <= count {
            let r0 = rp.add(index * width);
            let r1 = rp.add((index + 1) * width);
            let r2 = rp.add((index + 2) * width);
            let mut a00 = _mm256_setzero_ps();
            let mut a01 = _mm256_setzero_ps();
            let mut a02 = _mm256_setzero_ps();
            let mut a03 = _mm256_setzero_ps();
            let mut a10 = _mm256_setzero_ps();
            let mut a11 = _mm256_setzero_ps();
            let mut a12 = _mm256_setzero_ps();
            let mut a13 = _mm256_setzero_ps();
            let mut a20 = _mm256_setzero_ps();
            let mut a21 = _mm256_setzero_ps();
            let mut a22 = _mm256_setzero_ps();
            let mut a23 = _mm256_setzero_ps();
            let mut i = 0usize;
            while i + 32 <= width {
                let x0 = _mm256_loadu_ps(xp.add(i));
                let b0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                    r0.add(i) as *const __m128i
                )));
                let b1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                    r1.add(i) as *const __m128i
                )));
                let b2 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                    r2.add(i) as *const __m128i
                )));
                a00 = _mm256_fmadd_ps(x0, b0, a00);
                a10 = _mm256_fmadd_ps(x0, b1, a10);
                a20 = _mm256_fmadd_ps(x0, b2, a20);

                let x1 = _mm256_loadu_ps(xp.add(i + 8));
                let b0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                    r0.add(i + 8) as *const __m128i
                )));
                let b1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                    r1.add(i + 8) as *const __m128i
                )));
                let b2 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                    r2.add(i + 8) as *const __m128i
                )));
                a01 = _mm256_fmadd_ps(x1, b0, a01);
                a11 = _mm256_fmadd_ps(x1, b1, a11);
                a21 = _mm256_fmadd_ps(x1, b2, a21);

                let x2 = _mm256_loadu_ps(xp.add(i + 16));
                let b0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                    r0.add(i + 16) as *const __m128i
                )));
                let b1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                    r1.add(i + 16) as *const __m128i
                )));
                let b2 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                    r2.add(i + 16) as *const __m128i
                )));
                a02 = _mm256_fmadd_ps(x2, b0, a02);
                a12 = _mm256_fmadd_ps(x2, b1, a12);
                a22 = _mm256_fmadd_ps(x2, b2, a22);

                let x3 = _mm256_loadu_ps(xp.add(i + 24));
                let b0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                    r0.add(i + 24) as *const __m128i
                )));
                let b1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                    r1.add(i + 24) as *const __m128i
                )));
                let b2 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                    r2.add(i + 24) as *const __m128i
                )));
                a03 = _mm256_fmadd_ps(x3, b0, a03);
                a13 = _mm256_fmadd_ps(x3, b1, a13);
                a23 = _mm256_fmadd_ps(x3, b2, a23);
                i += 32;
            }
            while i + 8 <= width {
                let xv = _mm256_loadu_ps(xp.add(i));
                let b0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                    r0.add(i) as *const __m128i
                )));
                let b1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                    r1.add(i) as *const __m128i
                )));
                let b2 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                    r2.add(i) as *const __m128i
                )));
                a00 = _mm256_fmadd_ps(xv, b0, a00);
                a10 = _mm256_fmadd_ps(xv, b1, a10);
                a20 = _mm256_fmadd_ps(xv, b2, a20);
                i += 8;
            }
            let mut t0 = hsum256(_mm256_add_ps(
                _mm256_add_ps(a00, a01),
                _mm256_add_ps(a02, a03),
            ));
            let mut t1 = hsum256(_mm256_add_ps(
                _mm256_add_ps(a10, a11),
                _mm256_add_ps(a12, a13),
            ));
            let mut t2 = hsum256(_mm256_add_ps(
                _mm256_add_ps(a20, a21),
                _mm256_add_ps(a22, a23),
            ));
            while i < width {
                let xv = *xp.add(i);
                t0 += xv * f32::from(*r0.add(i));
                t1 += xv * f32::from(*r1.add(i));
                t2 += xv * f32::from(*r2.add(i));
                i += 1;
            }
            *out.get_unchecked_mut(index) = t0 * *scales.get_unchecked(index);
            *out.get_unchecked_mut(index + 1) = t1 * *scales.get_unchecked(index + 1);
            *out.get_unchecked_mut(index + 2) = t2 * *scales.get_unchecked(index + 2);
            index += 3;
        }
        while index < count {
            let row = &rows[index * width..(index + 1) * width];
            *out.get_unchecked_mut(index) = dot_i8_avx2(x, row) * *scales.get_unchecked(index);
            index += 1;
        }
    }

    /// 3-token tiled W8A32 GEMM: shares each widened `i8 -> f32` weight chunk across 3 input tokens
    /// (cutting weight bandwidth and `vpmovsxbd`+`vcvtdq2ps` work by 3×), bit-exact with `dot_i8_avx2`.
    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn dot_i8_mat_avx2(
        x: &[f32],
        m_rows: usize,
        width: usize,
        weights: &[i8],
        outputs: usize,
        scales: &[f32],
        out: &mut [f32],
    ) {
        let xp = x.as_ptr();
        let wp = weights.as_ptr();
        let sp = scales.as_ptr();
        let op = out.as_mut_ptr();
        let mut m = 0usize;
        while m + 3 <= m_rows {
            let x0p = xp.add(m * width);
            let x1p = xp.add((m + 1) * width);
            let x2p = xp.add((m + 2) * width);
            let o0p = op.add(m * outputs);
            let o1p = op.add((m + 1) * outputs);
            let o2p = op.add((m + 2) * outputs);
            for o in 0..outputs {
                let r = wp.add(o * width);
                let mut a00 = _mm256_setzero_ps();
                let mut a01 = _mm256_setzero_ps();
                let mut a02 = _mm256_setzero_ps();
                let mut a03 = _mm256_setzero_ps();
                let mut a10 = _mm256_setzero_ps();
                let mut a11 = _mm256_setzero_ps();
                let mut a12 = _mm256_setzero_ps();
                let mut a13 = _mm256_setzero_ps();
                let mut a20 = _mm256_setzero_ps();
                let mut a21 = _mm256_setzero_ps();
                let mut a22 = _mm256_setzero_ps();
                let mut a23 = _mm256_setzero_ps();
                let mut i = 0usize;
                while i + 32 <= width {
                    let b0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                        r.add(i) as *const __m128i
                    )));
                    a00 = _mm256_fmadd_ps(_mm256_loadu_ps(x0p.add(i)), b0, a00);
                    a10 = _mm256_fmadd_ps(_mm256_loadu_ps(x1p.add(i)), b0, a10);
                    a20 = _mm256_fmadd_ps(_mm256_loadu_ps(x2p.add(i)), b0, a20);

                    let b1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                        r.add(i + 8) as *const __m128i,
                    )));
                    a01 = _mm256_fmadd_ps(_mm256_loadu_ps(x0p.add(i + 8)), b1, a01);
                    a11 = _mm256_fmadd_ps(_mm256_loadu_ps(x1p.add(i + 8)), b1, a11);
                    a21 = _mm256_fmadd_ps(_mm256_loadu_ps(x2p.add(i + 8)), b1, a21);

                    let b2 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                        r.add(i + 16) as *const __m128i,
                    )));
                    a02 = _mm256_fmadd_ps(_mm256_loadu_ps(x0p.add(i + 16)), b2, a02);
                    a12 = _mm256_fmadd_ps(_mm256_loadu_ps(x1p.add(i + 16)), b2, a12);
                    a22 = _mm256_fmadd_ps(_mm256_loadu_ps(x2p.add(i + 16)), b2, a22);

                    let b3 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                        r.add(i + 24) as *const __m128i,
                    )));
                    a03 = _mm256_fmadd_ps(_mm256_loadu_ps(x0p.add(i + 24)), b3, a03);
                    a13 = _mm256_fmadd_ps(_mm256_loadu_ps(x1p.add(i + 24)), b3, a13);
                    a23 = _mm256_fmadd_ps(_mm256_loadu_ps(x2p.add(i + 24)), b3, a23);
                    i += 32;
                }
                while i + 8 <= width {
                    let bv = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                        r.add(i) as *const __m128i
                    )));
                    a00 = _mm256_fmadd_ps(_mm256_loadu_ps(x0p.add(i)), bv, a00);
                    a10 = _mm256_fmadd_ps(_mm256_loadu_ps(x1p.add(i)), bv, a10);
                    a20 = _mm256_fmadd_ps(_mm256_loadu_ps(x2p.add(i)), bv, a20);
                    i += 8;
                }
                let mut t0 = hsum256(_mm256_add_ps(
                    _mm256_add_ps(a00, a01),
                    _mm256_add_ps(a02, a03),
                ));
                let mut t1 = hsum256(_mm256_add_ps(
                    _mm256_add_ps(a10, a11),
                    _mm256_add_ps(a12, a13),
                ));
                let mut t2 = hsum256(_mm256_add_ps(
                    _mm256_add_ps(a20, a21),
                    _mm256_add_ps(a22, a23),
                ));
                while i < width {
                    let wv = f32::from(*r.add(i));
                    t0 += *x0p.add(i) * wv;
                    t1 += *x1p.add(i) * wv;
                    t2 += *x2p.add(i) * wv;
                    i += 1;
                }
                let sc = *sp.add(o);
                *o0p.add(o) = t0 * sc;
                *o1p.add(o) = t1 * sc;
                *o2p.add(o) = t2 * sc;
            }
            m += 3;
        }
        if m + 2 <= m_rows {
            let x0p = xp.add(m * width);
            let x1p = xp.add((m + 1) * width);
            let o0p = op.add(m * outputs);
            let o1p = op.add((m + 1) * outputs);
            for o in 0..outputs {
                let r = wp.add(o * width);
                let mut a00 = _mm256_setzero_ps();
                let mut a01 = _mm256_setzero_ps();
                let mut a02 = _mm256_setzero_ps();
                let mut a03 = _mm256_setzero_ps();
                let mut a10 = _mm256_setzero_ps();
                let mut a11 = _mm256_setzero_ps();
                let mut a12 = _mm256_setzero_ps();
                let mut a13 = _mm256_setzero_ps();
                let mut i = 0usize;
                while i + 32 <= width {
                    let b0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                        r.add(i) as *const __m128i
                    )));
                    let b1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                        r.add(i + 8) as *const __m128i,
                    )));
                    let b2 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                        r.add(i + 16) as *const __m128i,
                    )));
                    let b3 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                        r.add(i + 24) as *const __m128i,
                    )));
                    a00 = _mm256_fmadd_ps(_mm256_loadu_ps(x0p.add(i)), b0, a00);
                    a01 = _mm256_fmadd_ps(_mm256_loadu_ps(x0p.add(i + 8)), b1, a01);
                    a02 = _mm256_fmadd_ps(_mm256_loadu_ps(x0p.add(i + 16)), b2, a02);
                    a03 = _mm256_fmadd_ps(_mm256_loadu_ps(x0p.add(i + 24)), b3, a03);
                    a10 = _mm256_fmadd_ps(_mm256_loadu_ps(x1p.add(i)), b0, a10);
                    a11 = _mm256_fmadd_ps(_mm256_loadu_ps(x1p.add(i + 8)), b1, a11);
                    a12 = _mm256_fmadd_ps(_mm256_loadu_ps(x1p.add(i + 16)), b2, a12);
                    a13 = _mm256_fmadd_ps(_mm256_loadu_ps(x1p.add(i + 24)), b3, a13);
                    i += 32;
                }
                while i + 8 <= width {
                    let bv = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_loadl_epi64(
                        r.add(i) as *const __m128i
                    )));
                    a00 = _mm256_fmadd_ps(_mm256_loadu_ps(x0p.add(i)), bv, a00);
                    a10 = _mm256_fmadd_ps(_mm256_loadu_ps(x1p.add(i)), bv, a10);
                    i += 8;
                }
                let mut t0 = hsum256(_mm256_add_ps(
                    _mm256_add_ps(a00, a01),
                    _mm256_add_ps(a02, a03),
                ));
                let mut t1 = hsum256(_mm256_add_ps(
                    _mm256_add_ps(a10, a11),
                    _mm256_add_ps(a12, a13),
                ));
                while i < width {
                    let wv = f32::from(*r.add(i));
                    t0 += *x0p.add(i) * wv;
                    t1 += *x1p.add(i) * wv;
                    i += 1;
                }
                let sc = *sp.add(o);
                *o0p.add(o) = t0 * sc;
                *o1p.add(o) = t1 * sc;
            }
            m += 2;
        }
        if m < m_rows {
            dot_i8_many_avx2(
                &x[m * width..(m + 1) * width],
                weights,
                width,
                scales,
                &mut out[m * outputs..(m + 1) * outputs],
            );
        }
    }

    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn dot_i8_avx2(a: &[f32], b: &[i8]) -> f32 {
        let n = a.len().min(b.len());
        let mut i = 0usize;
        let mut acc0 = _mm256_setzero_ps();
        let mut acc1 = _mm256_setzero_ps();
        let mut acc2 = _mm256_setzero_ps();
        let mut acc3 = _mm256_setzero_ps();
        while i + 32 <= n {
            let a0 = _mm256_loadu_ps(a.as_ptr().add(i));
            let a1 = _mm256_loadu_ps(a.as_ptr().add(i + 8));
            let a2 = _mm256_loadu_ps(a.as_ptr().add(i + 16));
            let a3 = _mm256_loadu_ps(a.as_ptr().add(i + 24));
            let b0 = _mm_loadl_epi64(b.as_ptr().add(i) as *const __m128i);
            let b1 = _mm_loadl_epi64(b.as_ptr().add(i + 8) as *const __m128i);
            let b2 = _mm_loadl_epi64(b.as_ptr().add(i + 16) as *const __m128i);
            let b3 = _mm_loadl_epi64(b.as_ptr().add(i + 24) as *const __m128i);
            let b0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(b0));
            let b1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(b1));
            let b2 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(b2));
            let b3 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(b3));
            acc0 = _mm256_fmadd_ps(a0, b0, acc0);
            acc1 = _mm256_fmadd_ps(a1, b1, acc1);
            acc2 = _mm256_fmadd_ps(a2, b2, acc2);
            acc3 = _mm256_fmadd_ps(a3, b3, acc3);
            i += 32;
        }
        while i + 8 <= n {
            let av = _mm256_loadu_ps(a.as_ptr().add(i));
            let bv = _mm_loadl_epi64(b.as_ptr().add(i) as *const __m128i);
            let bv = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(bv));
            acc0 = _mm256_fmadd_ps(av, bv, acc0);
            i += 8;
        }
        let mut total = hsum256(_mm256_add_ps(
            _mm256_add_ps(acc0, acc1),
            _mm256_add_ps(acc2, acc3),
        ));
        while i < n {
            total += *a.get_unchecked(i) * f32::from(*b.get_unchecked(i));
            i += 1;
        }
        total
    }

    /// Widen 8 `i8` to 8 `f32`. AVX1 has no 256-bit `vpmovsxbd`, so widen two
    /// four-lane halves with SSE4.1 and join them.
    #[target_feature(enable = "avx,sse4.1")]
    unsafe fn load_i8_8_as_f32(ptr: *const i8) -> __m256 {
        let bytes = _mm_loadl_epi64(ptr as *const __m128i);
        let low = _mm_cvtepi8_epi32(bytes);
        let high = _mm_cvtepi8_epi32(_mm_srli_si128(bytes, 4));
        _mm256_cvtepi32_ps(_mm256_set_m128i(high, low))
    }

    #[target_feature(enable = "avx,ssse3")]
    pub unsafe fn dot_f32_avx(a: &[f32], b: &[f32]) -> f32 {
        let n = a.len().min(b.len());
        let mut i = 0usize;
        let mut acc0 = _mm256_setzero_ps();
        let mut acc1 = _mm256_setzero_ps();
        let mut acc2 = _mm256_setzero_ps();
        let mut acc3 = _mm256_setzero_ps();
        while i + 32 <= n {
            let a0 = _mm256_loadu_ps(a.as_ptr().add(i));
            let b0 = _mm256_loadu_ps(b.as_ptr().add(i));
            let a1 = _mm256_loadu_ps(a.as_ptr().add(i + 8));
            let b1 = _mm256_loadu_ps(b.as_ptr().add(i + 8));
            let a2 = _mm256_loadu_ps(a.as_ptr().add(i + 16));
            let b2 = _mm256_loadu_ps(b.as_ptr().add(i + 16));
            let a3 = _mm256_loadu_ps(a.as_ptr().add(i + 24));
            let b3 = _mm256_loadu_ps(b.as_ptr().add(i + 24));
            acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(a0, b0));
            acc1 = _mm256_add_ps(acc1, _mm256_mul_ps(a1, b1));
            acc2 = _mm256_add_ps(acc2, _mm256_mul_ps(a2, b2));
            acc3 = _mm256_add_ps(acc3, _mm256_mul_ps(a3, b3));
            i += 32;
        }
        while i + 8 <= n {
            let av = _mm256_loadu_ps(a.as_ptr().add(i));
            let bv = _mm256_loadu_ps(b.as_ptr().add(i));
            acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(av, bv));
            i += 8;
        }
        let mut total = hsum256(_mm256_add_ps(
            _mm256_add_ps(acc0, acc1),
            _mm256_add_ps(acc2, acc3),
        ));
        while i < n {
            total += *a.get_unchecked(i) * *b.get_unchecked(i);
            i += 1;
        }
        total
    }

    #[target_feature(enable = "avx,sse4.1")]
    pub unsafe fn dot_i8_avx(a: &[f32], b: &[i8]) -> f32 {
        let n = a.len().min(b.len());
        let mut i = 0usize;
        let mut acc0 = _mm256_setzero_ps();
        let mut acc1 = _mm256_setzero_ps();
        let mut acc2 = _mm256_setzero_ps();
        let mut acc3 = _mm256_setzero_ps();
        while i + 32 <= n {
            let a0 = _mm256_loadu_ps(a.as_ptr().add(i));
            let a1 = _mm256_loadu_ps(a.as_ptr().add(i + 8));
            let a2 = _mm256_loadu_ps(a.as_ptr().add(i + 16));
            let a3 = _mm256_loadu_ps(a.as_ptr().add(i + 24));
            let b0 = load_i8_8_as_f32(b.as_ptr().add(i));
            let b1 = load_i8_8_as_f32(b.as_ptr().add(i + 8));
            let b2 = load_i8_8_as_f32(b.as_ptr().add(i + 16));
            let b3 = load_i8_8_as_f32(b.as_ptr().add(i + 24));
            acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(a0, b0));
            acc1 = _mm256_add_ps(acc1, _mm256_mul_ps(a1, b1));
            acc2 = _mm256_add_ps(acc2, _mm256_mul_ps(a2, b2));
            acc3 = _mm256_add_ps(acc3, _mm256_mul_ps(a3, b3));
            i += 32;
        }
        while i + 8 <= n {
            let av = _mm256_loadu_ps(a.as_ptr().add(i));
            let bv = load_i8_8_as_f32(b.as_ptr().add(i));
            acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(av, bv));
            i += 8;
        }
        let mut total = hsum256(_mm256_add_ps(
            _mm256_add_ps(acc0, acc1),
            _mm256_add_ps(acc2, acc3),
        ));
        while i < n {
            total += *a.get_unchecked(i) * f32::from(*b.get_unchecked(i));
            i += 1;
        }
        total
    }

    #[target_feature(enable = "avx,sse4.1")]
    pub unsafe fn dot_i8_many_avx(
        x: &[f32],
        rows: &[i8],
        width: usize,
        scales: &[f32],
        out: &mut [f32],
    ) {
        for (index, slot) in out.iter_mut().enumerate() {
            let row = &rows[index * width..(index + 1) * width];
            *slot = dot_i8_avx(x, row) * *scales.get_unchecked(index);
        }
    }

    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn dot_f32_rows_avx2(
        query: &[f32],
        keys: &[f32],
        stride: usize,
        count: usize,
        out: &mut [f32],
    ) {
        let n = query.len();
        for (index, slot) in out.iter_mut().take(count).enumerate() {
            let key = &keys[index * stride..index * stride + n];
            let mut i = 0usize;
            let mut acc0 = _mm256_setzero_ps();
            let mut acc1 = _mm256_setzero_ps();
            let mut acc2 = _mm256_setzero_ps();
            let mut acc3 = _mm256_setzero_ps();
            while i + 32 <= n {
                let q0 = _mm256_loadu_ps(query.as_ptr().add(i));
                let k0 = _mm256_loadu_ps(key.as_ptr().add(i));
                let q1 = _mm256_loadu_ps(query.as_ptr().add(i + 8));
                let k1 = _mm256_loadu_ps(key.as_ptr().add(i + 8));
                let q2 = _mm256_loadu_ps(query.as_ptr().add(i + 16));
                let k2 = _mm256_loadu_ps(key.as_ptr().add(i + 16));
                let q3 = _mm256_loadu_ps(query.as_ptr().add(i + 24));
                let k3 = _mm256_loadu_ps(key.as_ptr().add(i + 24));
                acc0 = _mm256_fmadd_ps(q0, k0, acc0);
                acc1 = _mm256_fmadd_ps(q1, k1, acc1);
                acc2 = _mm256_fmadd_ps(q2, k2, acc2);
                acc3 = _mm256_fmadd_ps(q3, k3, acc3);
                i += 32;
            }
            while i + 8 <= n {
                let qv = _mm256_loadu_ps(query.as_ptr().add(i));
                let kv = _mm256_loadu_ps(key.as_ptr().add(i));
                acc0 = _mm256_fmadd_ps(qv, kv, acc0);
                i += 8;
            }
            let mut total = hsum256(_mm256_add_ps(
                _mm256_add_ps(acc0, acc1),
                _mm256_add_ps(acc2, acc3),
            ));
            while i < n {
                total += *query.get_unchecked(i) * *key.get_unchecked(i);
                i += 1;
            }
            *slot = total;
        }
    }

    #[target_feature(enable = "avx,ssse3")]
    pub unsafe fn dot_f32_rows_avx(
        query: &[f32],
        keys: &[f32],
        stride: usize,
        count: usize,
        out: &mut [f32],
    ) {
        let n = query.len();
        for (index, slot) in out.iter_mut().take(count).enumerate() {
            let key = &keys[index * stride..index * stride + n];
            let mut i = 0usize;
            let mut acc0 = _mm256_setzero_ps();
            let mut acc1 = _mm256_setzero_ps();
            let mut acc2 = _mm256_setzero_ps();
            let mut acc3 = _mm256_setzero_ps();
            while i + 32 <= n {
                let q0 = _mm256_loadu_ps(query.as_ptr().add(i));
                let k0 = _mm256_loadu_ps(key.as_ptr().add(i));
                let q1 = _mm256_loadu_ps(query.as_ptr().add(i + 8));
                let k1 = _mm256_loadu_ps(key.as_ptr().add(i + 8));
                let q2 = _mm256_loadu_ps(query.as_ptr().add(i + 16));
                let k2 = _mm256_loadu_ps(key.as_ptr().add(i + 16));
                let q3 = _mm256_loadu_ps(query.as_ptr().add(i + 24));
                let k3 = _mm256_loadu_ps(key.as_ptr().add(i + 24));
                acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(q0, k0));
                acc1 = _mm256_add_ps(acc1, _mm256_mul_ps(q1, k1));
                acc2 = _mm256_add_ps(acc2, _mm256_mul_ps(q2, k2));
                acc3 = _mm256_add_ps(acc3, _mm256_mul_ps(q3, k3));
                i += 32;
            }
            while i + 8 <= n {
                let qv = _mm256_loadu_ps(query.as_ptr().add(i));
                let kv = _mm256_loadu_ps(key.as_ptr().add(i));
                acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(qv, kv));
                i += 8;
            }
            let mut total = hsum256(_mm256_add_ps(
                _mm256_add_ps(acc0, acc1),
                _mm256_add_ps(acc2, acc3),
            ));
            while i < n {
                total += *query.get_unchecked(i) * *key.get_unchecked(i);
                i += 1;
            }
            *slot = total;
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "avx2,fma")]
    pub unsafe fn dot_f32_heads_avx2(
        query: &[f32],
        keys: &[f32],
        stride: usize,
        width: usize,
        count: usize,
        heads: usize,
        out: &mut [f32],
        out_stride: usize,
        out_offset: usize,
    ) {
        if width == 32 {
            let zero = _mm256_setzero_ps();
            for step in 0..count {
                let row = keys.as_ptr().add(step * stride);
                for head in 0..heads {
                    let q = query.as_ptr().add(head * 32);
                    let k = row.add(head * 32);
                    let a0 = _mm256_fmadd_ps(_mm256_loadu_ps(q), _mm256_loadu_ps(k), zero);
                    let a1 =
                        _mm256_fmadd_ps(_mm256_loadu_ps(q.add(8)), _mm256_loadu_ps(k.add(8)), zero);
                    let a2 = _mm256_fmadd_ps(
                        _mm256_loadu_ps(q.add(16)),
                        _mm256_loadu_ps(k.add(16)),
                        zero,
                    );
                    let a3 = _mm256_fmadd_ps(
                        _mm256_loadu_ps(q.add(24)),
                        _mm256_loadu_ps(k.add(24)),
                        zero,
                    );
                    let total =
                        hsum256(_mm256_add_ps(_mm256_add_ps(a0, a1), _mm256_add_ps(a2, a3)));
                    *out.get_unchecked_mut(head * out_stride + out_offset + step) = total;
                }
            }
            return;
        }
        for step in 0..count {
            let row = keys.as_ptr().add(step * stride);
            for head in 0..heads {
                let q = query.as_ptr().add(head * width);
                let k = row.add(head * width);
                let mut i = 0usize;
                let mut acc0 = _mm256_setzero_ps();
                let mut acc1 = _mm256_setzero_ps();
                let mut acc2 = _mm256_setzero_ps();
                let mut acc3 = _mm256_setzero_ps();
                while i + 32 <= width {
                    let q0 = _mm256_loadu_ps(q.add(i));
                    let k0 = _mm256_loadu_ps(k.add(i));
                    let q1 = _mm256_loadu_ps(q.add(i + 8));
                    let k1 = _mm256_loadu_ps(k.add(i + 8));
                    let q2 = _mm256_loadu_ps(q.add(i + 16));
                    let k2 = _mm256_loadu_ps(k.add(i + 16));
                    let q3 = _mm256_loadu_ps(q.add(i + 24));
                    let k3 = _mm256_loadu_ps(k.add(i + 24));
                    acc0 = _mm256_fmadd_ps(q0, k0, acc0);
                    acc1 = _mm256_fmadd_ps(q1, k1, acc1);
                    acc2 = _mm256_fmadd_ps(q2, k2, acc2);
                    acc3 = _mm256_fmadd_ps(q3, k3, acc3);
                    i += 32;
                }
                while i + 8 <= width {
                    let qv = _mm256_loadu_ps(q.add(i));
                    let kv = _mm256_loadu_ps(k.add(i));
                    acc0 = _mm256_fmadd_ps(qv, kv, acc0);
                    i += 8;
                }
                let mut total = hsum256(_mm256_add_ps(
                    _mm256_add_ps(acc0, acc1),
                    _mm256_add_ps(acc2, acc3),
                ));
                while i < width {
                    total += *q.add(i) * *k.add(i);
                    i += 1;
                }
                *out.get_unchecked_mut(head * out_stride + out_offset + step) = total;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "avx,ssse3")]
    pub unsafe fn dot_f32_heads_avx(
        query: &[f32],
        keys: &[f32],
        stride: usize,
        width: usize,
        count: usize,
        heads: usize,
        out: &mut [f32],
        out_stride: usize,
        out_offset: usize,
    ) {
        if width == 32 {
            let zero = _mm256_setzero_ps();
            for step in 0..count {
                let row = keys.as_ptr().add(step * stride);
                for head in 0..heads {
                    let q = query.as_ptr().add(head * 32);
                    let k = row.add(head * 32);
                    let a0 =
                        _mm256_add_ps(zero, _mm256_mul_ps(_mm256_loadu_ps(q), _mm256_loadu_ps(k)));
                    let a1 = _mm256_add_ps(
                        zero,
                        _mm256_mul_ps(_mm256_loadu_ps(q.add(8)), _mm256_loadu_ps(k.add(8))),
                    );
                    let a2 = _mm256_add_ps(
                        zero,
                        _mm256_mul_ps(_mm256_loadu_ps(q.add(16)), _mm256_loadu_ps(k.add(16))),
                    );
                    let a3 = _mm256_add_ps(
                        zero,
                        _mm256_mul_ps(_mm256_loadu_ps(q.add(24)), _mm256_loadu_ps(k.add(24))),
                    );
                    let total =
                        hsum256(_mm256_add_ps(_mm256_add_ps(a0, a1), _mm256_add_ps(a2, a3)));
                    *out.get_unchecked_mut(head * out_stride + out_offset + step) = total;
                }
            }
            return;
        }
        for step in 0..count {
            let row = keys.as_ptr().add(step * stride);
            for head in 0..heads {
                let q = query.as_ptr().add(head * width);
                let k = row.add(head * width);
                let mut i = 0usize;
                let mut acc0 = _mm256_setzero_ps();
                let mut acc1 = _mm256_setzero_ps();
                let mut acc2 = _mm256_setzero_ps();
                let mut acc3 = _mm256_setzero_ps();
                while i + 32 <= width {
                    let q0 = _mm256_loadu_ps(q.add(i));
                    let k0 = _mm256_loadu_ps(k.add(i));
                    let q1 = _mm256_loadu_ps(q.add(i + 8));
                    let k1 = _mm256_loadu_ps(k.add(i + 8));
                    let q2 = _mm256_loadu_ps(q.add(i + 16));
                    let k2 = _mm256_loadu_ps(k.add(i + 16));
                    let q3 = _mm256_loadu_ps(q.add(i + 24));
                    let k3 = _mm256_loadu_ps(k.add(i + 24));
                    acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(q0, k0));
                    acc1 = _mm256_add_ps(acc1, _mm256_mul_ps(q1, k1));
                    acc2 = _mm256_add_ps(acc2, _mm256_mul_ps(q2, k2));
                    acc3 = _mm256_add_ps(acc3, _mm256_mul_ps(q3, k3));
                    i += 32;
                }
                while i + 8 <= width {
                    let qv = _mm256_loadu_ps(q.add(i));
                    let kv = _mm256_loadu_ps(k.add(i));
                    acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(qv, kv));
                    i += 8;
                }
                let mut total = hsum256(_mm256_add_ps(
                    _mm256_add_ps(acc0, acc1),
                    _mm256_add_ps(acc2, acc3),
                ));
                while i < width {
                    total += *q.add(i) * *k.add(i);
                    i += 1;
                }
                *out.get_unchecked_mut(head * out_stride + out_offset + step) = total;
            }
        }
    }
}

#[cfg(all(target_arch = "aarch64", not(feature = "force-scalar")))]
mod neon {
    use std::arch::aarch64::*;

    #[target_feature(enable = "neon")]
    pub unsafe fn axpy_f32_neon(dst: &mut [f32], src: &[f32], weight: f32, n: usize) {
        let w = vdupq_n_f32(weight);
        let mut i = 0usize;
        let dp = dst.as_mut_ptr();
        let sp = src.as_ptr();
        while i + 8 <= n {
            let d0 = vld1q_f32(dp.add(i));
            let d1 = vld1q_f32(dp.add(i + 4));
            let s0 = vld1q_f32(sp.add(i));
            let s1 = vld1q_f32(sp.add(i + 4));
            vst1q_f32(dp.add(i), vaddq_f32(d0, vmulq_f32(w, s0)));
            vst1q_f32(dp.add(i + 4), vaddq_f32(d1, vmulq_f32(w, s1)));
            i += 8;
        }
        while i + 4 <= n {
            let d0 = vld1q_f32(dp.add(i));
            let s0 = vld1q_f32(sp.add(i));
            vst1q_f32(dp.add(i), vaddq_f32(d0, vmulq_f32(w, s0)));
            i += 4;
        }
        while i < n {
            *dp.add(i) += weight * *sp.add(i);
            i += 1;
        }
    }

    #[target_feature(enable = "neon")]
    pub unsafe fn dot_f32_rows_neon(
        query: &[f32],
        keys: &[f32],
        stride: usize,
        count: usize,
        out: &mut [f32],
    ) {
        for (index, slot) in out.iter_mut().take(count).enumerate() {
            *slot = dot_f32_neon(query, &keys[index * stride..index * stride + query.len()]);
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "neon")]
    pub unsafe fn dot_f32_heads_neon(
        query: &[f32],
        keys: &[f32],
        stride: usize,
        width: usize,
        count: usize,
        heads: usize,
        out: &mut [f32],
        out_stride: usize,
        out_offset: usize,
    ) {
        for step in 0..count {
            for head in 0..heads {
                let q = &query[head * width..head * width + width];
                let base = step * stride + head * width;
                *out.get_unchecked_mut(head * out_stride + out_offset + step) =
                    dot_f32_neon(q, &keys[base..base + width]);
            }
        }
    }

    #[target_feature(enable = "neon")]
    pub unsafe fn dot_f32_neon(a: &[f32], b: &[f32]) -> f32 {
        let n = a.len().min(b.len());
        let mut i = 0usize;
        let mut acc0 = vdupq_n_f32(0.0);
        let mut acc1 = vdupq_n_f32(0.0);
        while i + 8 <= n {
            let a0 = vld1q_f32(a.as_ptr().add(i));
            let b0 = vld1q_f32(b.as_ptr().add(i));
            let a1 = vld1q_f32(a.as_ptr().add(i + 4));
            let b1 = vld1q_f32(b.as_ptr().add(i + 4));
            acc0 = vfmaq_f32(acc0, a0, b0);
            acc1 = vfmaq_f32(acc1, a1, b1);
            i += 8;
        }
        let mut total = vaddvq_f32(vaddq_f32(acc0, acc1));
        while i < n {
            total += *a.get_unchecked(i) * *b.get_unchecked(i);
            i += 1;
        }
        total
    }

    #[target_feature(enable = "neon")]
    pub unsafe fn dot_i8_many_neon(
        x: &[f32],
        rows: &[i8],
        width: usize,
        scales: &[f32],
        out: &mut [f32],
    ) {
        for (index, slot) in out.iter_mut().enumerate() {
            let row = &rows[index * width..(index + 1) * width];
            *slot = dot_i8_neon(x, row) * *scales.get_unchecked(index);
        }
    }

    #[target_feature(enable = "neon")]
    pub unsafe fn dot_i8_mat_neon(
        x: &[f32],
        m_rows: usize,
        width: usize,
        weights: &[i8],
        outputs: usize,
        scales: &[f32],
        out: &mut [f32],
    ) {
        let xp = x.as_ptr();
        let wp = weights.as_ptr();
        let sp = scales.as_ptr();
        let op = out.as_mut_ptr();
        let mut m = 0usize;
        while m + 2 <= m_rows {
            let x0p = xp.add(m * width);
            let x1p = xp.add((m + 1) * width);
            let o0p = op.add(m * outputs);
            let o1p = op.add((m + 1) * outputs);
            for o in 0..outputs {
                let r = wp.add(o * width);
                let mut a00 = vdupq_n_f32(0.0);
                let mut a01 = vdupq_n_f32(0.0);
                let mut a10 = vdupq_n_f32(0.0);
                let mut a11 = vdupq_n_f32(0.0);
                let mut i = 0usize;
                while i + 8 <= width {
                    let bytes = vld1_s8(r.add(i));
                    let wide = vmovl_s8(bytes);
                    let lo = vcvtq_f32_s32(vmovl_s16(vget_low_s16(wide)));
                    let hi = vcvtq_f32_s32(vmovl_s16(vget_high_s16(wide)));
                    a00 = vfmaq_f32(a00, vld1q_f32(x0p.add(i)), lo);
                    a01 = vfmaq_f32(a01, vld1q_f32(x0p.add(i + 4)), hi);
                    a10 = vfmaq_f32(a10, vld1q_f32(x1p.add(i)), lo);
                    a11 = vfmaq_f32(a11, vld1q_f32(x1p.add(i + 4)), hi);
                    i += 8;
                }
                let mut t0 = vaddvq_f32(vaddq_f32(a00, a01));
                let mut t1 = vaddvq_f32(vaddq_f32(a10, a11));
                while i < width {
                    let wv = f32::from(*r.add(i));
                    t0 += *x0p.add(i) * wv;
                    t1 += *x1p.add(i) * wv;
                    i += 1;
                }
                let sc = *sp.add(o);
                *o0p.add(o) = t0 * sc;
                *o1p.add(o) = t1 * sc;
            }
            m += 2;
        }
        if m < m_rows {
            dot_i8_many_neon(
                &x[m * width..(m + 1) * width],
                weights,
                width,
                scales,
                &mut out[m * outputs..(m + 1) * outputs],
            );
        }
    }

    #[target_feature(enable = "neon")]
    pub unsafe fn dot_i8_neon(a: &[f32], b: &[i8]) -> f32 {
        let n = a.len().min(b.len());
        let mut i = 0usize;
        let mut acc0 = vdupq_n_f32(0.0);
        let mut acc1 = vdupq_n_f32(0.0);
        while i + 8 <= n {
            let av0 = vld1q_f32(a.as_ptr().add(i));
            let av1 = vld1q_f32(a.as_ptr().add(i + 4));
            let bytes = vld1_s8(b.as_ptr().add(i));
            let wide = vmovl_s8(bytes);
            let lo = vcvtq_f32_s32(vmovl_s16(vget_low_s16(wide)));
            let hi = vcvtq_f32_s32(vmovl_s16(vget_high_s16(wide)));
            acc0 = vfmaq_f32(acc0, av0, lo);
            acc1 = vfmaq_f32(acc1, av1, hi);
            i += 8;
        }
        let mut total = vaddvq_f32(vaddq_f32(acc0, acc1));
        while i < n {
            total += *a.get_unchecked(i) * f32::from(*b.get_unchecked(i));
            i += 1;
        }
        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(n: usize) -> (Vec<f32>, Vec<f32>, Vec<i8>) {
        let a: Vec<f32> = (0..n)
            .map(|i| ((i * 37 % 101) as f32 - 50.0) / 13.0)
            .collect();
        let b: Vec<f32> = (0..n)
            .map(|i| ((i * 53 % 97) as f32 - 48.0) / 11.0)
            .collect();
        let c: Vec<i8> = (0..n)
            .map(|i| ((i * 29 % 255) as i32 - 127) as i8)
            .collect();
        (a, b, c)
    }

    #[test]
    fn simd_matches_scalar_within_tolerance() {
        for n in [0, 1, 3, 7, 8, 9, 15, 16, 31, 32, 33, 56, 64, 127, 128, 448] {
            let (a, b, c) = fill(n);
            let f32_error = (dot_f32(&a, &b) - dot_f32_scalar(&a, &b)).abs();
            let i8_error = (dot_i8(&a, &c) - dot_i8_scalar(&a, &c)).abs();
            assert!(f32_error < 1e-3, "f32 n={n} error={f32_error}");
            assert!(i8_error < 1e-2, "i8 n={n} error={i8_error}");
        }
    }

    #[test]
    fn many_rows_match_individual_dots_bit_for_bit() {
        for width in [1, 7, 32, 64, 192] {
            for count in [1, 2, 3, 4, 7, 8] {
                let (a, _, _) = fill(width);
                let (_, _, rows) = fill(width * count);
                let scales: Vec<f32> = (0..count).map(|i| 0.5 + i as f32 * 0.1).collect();
                let mut out = vec![0.0; count];
                dot_i8_many(&a, &rows, width, &scales, &mut out);
                for (index, got) in out.iter().enumerate() {
                    let row = &rows[index * width..(index + 1) * width];
                    let want = dot_i8(&a, row) * scales[index];
                    assert_eq!(
                        got.to_bits(),
                        want.to_bits(),
                        "width={width} count={count} row={index}"
                    );
                }
            }
        }
    }

    #[test]
    fn mat_i8_matches_many_bit_for_bit() {
        for width in [1, 7, 32, 64, 192] {
            for m_rows in [0, 1, 2, 3, 4, 5, 7] {
                let outputs = 7;
                let (x, _, _) = fill(m_rows * width);
                let (_, _, weights) = fill(outputs * width);
                let scales: Vec<f32> = (0..outputs).map(|i| 0.25 + i as f32 * 0.05).collect();
                let mut got = vec![0.0f32; m_rows * outputs];
                dot_i8_mat(&x, m_rows, width, &weights, outputs, &scales, &mut got);
                for m in 0..m_rows {
                    let mut want = vec![0.0f32; outputs];
                    dot_i8_many(
                        &x[m * width..(m + 1) * width],
                        &weights,
                        width,
                        &scales,
                        &mut want,
                    );
                    for o in 0..outputs {
                        assert_eq!(
                            got[m * outputs + o].to_bits(),
                            want[o].to_bits(),
                            "width={width} m={m}/{m_rows} o={o}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn axpy_matches_scalar_bit_for_bit() {
        for n in [0, 1, 7, 8, 16, 31, 32, 33, 64, 192] {
            let (mut got, src, _) = fill(n);
            let mut want = got.clone();
            let weight = 0.3125f32;
            axpy_f32(&mut got, &src, weight);
            for (slot, &item) in want.iter_mut().zip(&src) {
                *slot += weight * item;
            }
            for i in 0..n {
                assert_eq!(got[i].to_bits(), want[i].to_bits(), "n={n} i={i}");
            }
        }
    }

    #[test]
    fn empty_is_zero() {
        assert_eq!(dot_f32(&[], &[]), 0.0);
        assert_eq!(dot_i8(&[], &[]), 0.0);
    }

    fn fill_rows(n: usize, count: usize, stride: usize) -> (Vec<f32>, Vec<f32>) {
        let query = (0..n)
            .map(|i| ((i * 37 % 101) as f32 - 50.0) / 13.0)
            .collect();
        let keys = (0..count * stride + n)
            .map(|i| ((i * 53 % 97) as f32 - 48.0) / 11.0)
            .collect();
        (query, keys)
    }

    #[test]
    fn rows_match_per_dot_calls_bit_for_bit() {
        for n in [1usize, 7, 8, 31, 32, 33, 48, 56, 160] {
            for count in [1usize, 3, 17] {
                for stride in [n, n + 5] {
                    let (query, keys) = fill_rows(n, count, stride);
                    let mut out = vec![0.0f32; count];
                    dot_f32_rows(&query, &keys, stride, count, &mut out);
                    for (index, got) in out.iter().enumerate() {
                        let want = dot_f32(&query, &keys[index * stride..index * stride + n]);
                        assert_eq!(
                            got.to_bits(),
                            want.to_bits(),
                            "n={n} count={count} stride={stride} row={index}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn rows_match_scalar_within_tolerance() {
        for n in [1usize, 7, 8, 48, 56, 160] {
            let (query, keys) = fill_rows(n, 5, n + 3);
            let mut out = vec![0.0f32; 5];
            dot_f32_rows(&query, &keys, n + 3, 5, &mut out);
            for (index, got) in out.iter().enumerate() {
                let want = dot_f32_scalar(&query, &keys[index * (n + 3)..index * (n + 3) + n]);
                assert!(
                    (got - want).abs() <= want.abs().max(1.0) * 1e-5,
                    "n={n} row={index}: {got} vs {want}"
                );
            }
        }
    }

    #[test]
    fn heads_match_per_head_rows_bit_for_bit() {
        for width in [1usize, 7, 32, 48, 56] {
            for heads in [1usize, 2, 5] {
                for count in [1usize, 4, 17] {
                    let stride = heads * width + 3;
                    let query: Vec<f32> = (0..heads * width)
                        .map(|i| ((i * 37 % 101) as f32 - 50.0) / 13.0)
                        .collect();
                    let keys: Vec<f32> = (0..count * stride + heads * width)
                        .map(|i| ((i * 53 % 97) as f32 - 48.0) / 11.0)
                        .collect();
                    let mut got = vec![0.0f32; heads * count];
                    dot_f32_heads(&query, &keys, stride, width, count, heads, &mut got);
                    for head in 0..heads {
                        let q = &query[head * width..(head + 1) * width];
                        let mut per_head = vec![0.0f32; count];
                        dot_f32_rows(q, &keys[head * width..], stride, count, &mut per_head);
                        for (step, want_rows) in per_head.iter().enumerate() {
                            let want = dot_f32(q, &keys[step * stride + head * width..][..width]);
                            let got = got[head * count + step];
                            assert_eq!(
                                got.to_bits(),
                                want_rows.to_bits(),
                                "width={width} heads={heads} count={count} head={head} step={step}"
                            );
                            assert_eq!(
                                got.to_bits(),
                                want.to_bits(),
                                "width={width} heads={heads} count={count} head={head} step={step}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn empty_heads_are_zero() {
        let mut out = [1.0f32; 4];
        dot_f32_heads(&[], &[], 0, 4, 2, 0, &mut out);
        assert!(out.iter().all(|slot| slot.to_bits() == 1.0f32.to_bits()));
        let mut zeros = [1.0f32; 4];
        dot_f32_heads(&[3.0; 8], &[5.0; 16], 8, 0, 2, 4, &mut zeros);
        assert_eq!(zeros, [0.0; 4]);
    }

    #[test]
    fn empty_rows_are_zero() {
        let mut out = [1.0f32; 2];
        dot_f32_rows(&[], &[], 0, 2, &mut out);
        assert_eq!(out, [0.0; 2]);
        let query = [1.0f32; 4];
        let mut none: [f32; 0] = [];
        dot_f32_rows(&query, &[5.0; 8], 4, 0, &mut none);
    }

    #[test]
    #[should_panic(expected = "out buffer too short")]
    fn dot_f32_heads_rejects_short_out_buffer() {
        let query = [1.0f32; 64];
        let keys = [1.0f32; 128];
        let mut short_out = [0.0f32; 2];
        dot_f32_heads(&query, &keys, 64, 32, 2, 2, &mut short_out);
    }

    #[test]
    #[should_panic(expected = "keys buffer too short")]
    fn dot_f32_rows_rejects_short_keys_buffer() {
        let query = [1.0f32; 32];
        let short_keys = [1.0f32; 32];
        let mut out = [0.0f32; 2];
        dot_f32_rows(&query, &short_keys, 32, 2, &mut out);
    }

    #[test]
    #[should_panic(expected = "rows buffer too short")]
    fn dot_i8_many_rejects_short_rows_buffer() {
        let x = [1.0f32; 32];
        let short_rows = [1i8; 32];
        let scales = [1.0f32; 2];
        let mut out = [0.0f32; 2];
        dot_i8_many(&x, &short_rows, 32, &scales, &mut out);
    }

    #[test]
    fn backend_reports_a_known_tier() {
        let backend = active_backend();
        eprintln!("simd backend: {backend}");
        assert!(matches!(backend, "avx2+fma" | "avx" | "neon" | "scalar"));
    }

    #[test]
    fn avx_tier_matches_scalar() {
        #[cfg(all(target_arch = "x86_64", not(feature = "force-scalar")))]
        {
            if !(std::is_x86_feature_detected!("avx")
                && std::is_x86_feature_detected!("sse4.1")
                && std::is_x86_feature_detected!("ssse3"))
            {
                return;
            }
            for n in [0, 1, 7, 8, 15, 16, 31, 32, 33, 48, 56, 160, 192, 448, 640] {
                let (a, b, c) = fill(n);
                let want_f32 = dot_f32_scalar(&a, &b);
                let want_i8 = dot_i8_scalar(&a, &c);
                // SAFETY: the feature check above guarantees AVX+SSE4.1.
                unsafe {
                    let got_f32 = x86::dot_f32_avx(&a, &b);
                    let got_i8 = x86::dot_i8_avx(&a, &c);
                    assert!(
                        (got_f32 - want_f32).abs() <= want_f32.abs().max(1.0) * 1e-5,
                        "f32 n={n}: {got_f32} vs {want_f32}"
                    );
                    assert!(
                        (got_i8 - want_i8).abs() <= want_i8.abs().max(1.0) * 1e-5,
                        "i8 n={n}: {got_i8} vs {want_i8}"
                    );
                }
                if n == 0 {
                    continue;
                }
                let (query, keys) = fill_rows(n, 3, n + 2);
                let mut rows = vec![0.0f32; 3];
                // SAFETY: same feature check as above.
                unsafe { x86::dot_f32_rows_avx(&query, &keys, n + 2, 3, &mut rows) };
                for (index, got) in rows.iter().enumerate() {
                    let want = dot_f32_scalar(&query, &keys[index * (n + 2)..index * (n + 2) + n]);
                    assert!(
                        (got - want).abs() <= want.abs().max(1.0) * 1e-5,
                        "rows n={n} row={index}: {got} vs {want}"
                    );
                }
            }
        }
    }
}
