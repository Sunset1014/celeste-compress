//! 块级编解码 —— LZ token 流与 rANS 熵编码的编排（v2 格式）。
//!
//! # Token 的熵编码布局
//!
//! 解码器按时间顺序消费（extra 位流独立前向，rANS 流反向回拉）：
//!
//! ```text
//! 每个 token：
//!   [litrun 码] [litrun extra] [字面量 lit_0…lit_{L-1}（正序、order-1 前缀上下文）]
//!   若复制后仍未到块尾（此 token 带匹配）：
//!     [mlen 码] [mlen extra] [dist 码] [dist extra]
//! ```
//!
//! rANS 编码器按严格逆序投入：token 倒序；token 内
//! `dist → mlen → 字面量 lit_{L-1}…lit_0（反序）→ litrun`。
//! 字面量以正序解码是有意为之：解码 pop 顺序 = 编码 push 顺序的逆，
//! 于是 lit_0 先于 lit_1 就位，前缀上下文（前一字节）始终可用，无空洞。
//!
//! # 重复距离（repcode）
//!
//! dist 码 0..2 = rep0..2（最近三次显式匹配距离，新者在前）；
//! 码 ≥ 3 = 显式距离 `3 + geo(v)`，v = dist-1。仅显式匹配更新 rep 队列。
//! 块首 rep = (0,0,0)，rep 码只在对应 rep ≠ 0 时合法。
//!
//! # 字面量模型（order-1 前缀，16 上下文）
//!
//! 上下文 = 前一字节的高 4 位。每个上下文一张 256 符号频率表；
//! 量化为 u16（f = M 退化为 65535，解码端再归一化），16 张表拼成
//! 8KB 字节流后用 order-0 rANS 自压缩存储（自举）。
//!
//! # 可变长数值编码（zstd 风格）
//!
//! 值 `v` 与直编上限 `direct`：`v < direct` 时码 = v、无附加位；
//! 否则 `r = v - direct`、`nb = floor(log2(r+1))`、码 = `direct + nb`、
//! 基值 = `direct + 2^nb - 1`、附加位为 `r - (2^nb - 1)` 的低 `nb` 位。

use crate::lz::{self, Level, Token};
use crate::rans::{self, DecodeTable, EncSym, RansDecoder, RansEncoder};
use crate::{crc32, Error};

/// litrun 直编上限与字母表。
pub const N_LITRUN: usize = 45;
/// mlen：n = mlen - 4，直编上限 20。
pub const N_MLEN: usize = 41;
/// dist：0..2 rep 码 + 3 + geo(v, 24)。
pub const N_DIST: usize = 48;
/// 字面量上下文数（前一字节高 4 位）。
pub const N_CTX: usize = 16;
/// 字面量字母表。
pub const N_LIT: usize = 256;

/// 计算 (code, base, nb)。
#[inline]
pub(crate) fn code_value(v: u32, direct: u32) -> (u32, u32, u32) {
    if v < direct {
        return (v, v, 0);
    }
    let r = v - direct;
    let nb = (r + 1).ilog2();
    let base = direct + (1u32 << nb) - 1;
    (direct + nb, base, nb)
}

/// 由码反解 (base, nb)。
#[inline]
pub(crate) fn code_geom(code: u32, direct: u32) -> (u32, u32) {
    if code < direct {
        (code, 0)
    } else {
        let nb = code - direct;
        (direct + (1u32 << nb) - 1, nb)
    }
}

/// 连续位打包的附加值写入器（LSB 在前，与 deflate 的 extra bits 同思路，
/// 消除按字节取整造成的每字段最多 7 bit 浪费）。
struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    nbits: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            acc: 0,
            nbits: 0,
        }
    }

    #[inline]
    fn push(&mut self, v: u32, nb: u32) {
        if nb == 0 {
            return;
        }
        debug_assert!(nb < 32 && (v >> nb) == 0);
        self.acc |= (v as u64) << self.nbits;
        self.nbits += nb;
        while self.nbits >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.nbits -= 8;
        }
    }

    /// 冲刷尾部不足一字节的残位（补零）。
    fn finish(mut self) -> Vec<u8> {
        if self.nbits > 0 {
            self.out.push(self.acc as u8);
        }
        self.out
    }
}

/// 连续位打包读取器（与 [`BitWriter`] 对应）。
struct BitReader<'a> {
    buf: &'a [u8],
    pos: usize,
    acc: u64,
    nbits: u32,
}

impl<'a> BitReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self {
            buf,
            pos: 0,
            acc: 0,
            nbits: 0,
        }
    }

    #[inline]
    fn read(&mut self, nb: u32) -> Result<u32, Error> {
        if nb == 0 {
            return Ok(0);
        }
        while self.nbits < nb {
            if self.pos >= self.buf.len() {
                return Err(Error::Corrupt("extra 位流提前耗尽"));
            }
            self.acc |= (self.buf[self.pos] as u64) << self.nbits;
            self.pos += 1;
            self.nbits += 8;
        }
        let v = (self.acc & ((1u64 << nb) - 1)) as u32;
        self.acc >>= nb;
        self.nbits -= nb;
        Ok(v)
    }

    /// 已消费的字节数（用于耗尽校验）。
    fn consumed(&self) -> usize {
        self.pos
    }
}

// ---------------------------------------------------------------------------
// 频率表的量化 + 自压缩（所有表统一走此通道，压缩表头本身）
// ---------------------------------------------------------------------------

/// 编码端使用的"量化后"表：先归一化，再夹到 M-1（退化满概率 → 65535），
/// 解码端由量化值再归一化还原——两侧严格一致，除退化情形外零精度损失。
fn quantized_tables(counts: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let n = counts.len();
    let (f0, _) = rans::normalize(counts)
        .expect("归一化失败")
        .unwrap_or_else(|| rans::uniform(n));
    let q: Vec<u32> = f0.iter().map(|&x| x.min(rans::M - 1)).collect();
    rans::normalize(&q)
        .expect("量化表归一化失败")
        .unwrap_or_else(|| rans::uniform(n))
}

/// 把若干行频率表量化（u16）后以**稀疏**形式拼成字节流，用 order-0 rANS 自压缩。
///
/// 每行的行内编码（前置 1 字节模式）：
/// * `0`：密集——n × u16 LE（非零符号多时更省）
/// * `1`：稀疏——count u16 + count × (符号 u8, 值 u16 LE)（小文件表头开销的主收益点）
///
/// 量化规则与 [`quantized_tables`] 一致（f 夹到 M-1，解码端再归一化还原）。
fn pack_freq_rows(rows: &[&[u32]]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(rows.iter().map(|r| r.len() * 2).sum::<usize>().min(4096));
    for r in rows {
        let n = r.len();
        let nonzero: Vec<(usize, u16)> = r
            .iter()
            .enumerate()
            .filter(|&(_, &f)| f > 0)
            .map(|(i, &f)| (i, (f.min(rans::M - 1)) as u16))
            .collect();
        if nonzero.len() * 3 < n * 2 {
            // 稀疏：模式 1
            raw.push(1u8);
            raw.extend_from_slice(&(nonzero.len() as u16).to_le_bytes());
            for (i, f) in nonzero {
                raw.push(i as u8);
                raw.extend_from_slice(&f.to_le_bytes());
            }
        } else {
            // 密集：模式 0
            raw.push(0u8);
            for &f in r.iter() {
                raw.extend_from_slice(&((f.min(rans::M - 1)) as u16).to_le_bytes());
            }
        }
    }
    // 字节频表：u8 量化（q8）+ 稀疏对——表头本身的表头也压到最小
    let mut counts = [0u32; 256];
    for &b in &raw {
        counts[b as usize] += 1;
    }
    let total: u64 = counts.iter().map(|&c| c as u64).sum();
    let mut q8 = [0u32; 256];
    for (i, &c) in counts.iter().enumerate() {
        if c > 0 {
            q8[i] = (((c as u64 * 255) / total).max(1)) as u32;
        }
    }
    // 编码端使用与解码端完全一致的还原表：normalize(q8)
    let (bf_freq, bf_cumul) = rans::normalize(&q8)
        .expect("字节频归一化")
        .unwrap_or_else(|| rans::uniform(256));
    // 稀疏写出 q8（解码端由 q8 归一化重建，两侧一致）
    let mut bf_out = Vec::with_capacity(3 + 2 * 256);
    bf_out.push(2u8); // 模式 2：稀疏 u8 量化对
    let nz: Vec<(u8, u8)> = (0..256)
        .filter(|&i| q8[i] > 0)
        .map(|i| (i as u8, q8[i] as u8))
        .collect();
    bf_out.extend_from_slice(&(nz.len() as u16).to_le_bytes());
    for (s, v) in nz {
        bf_out.push(s);
        bf_out.push(v);
    }

    let mut enc = RansEncoder::new();
    enc.reserve(raw.len());
    // 解码端正序消费表字节 → 编码按逆序投入
    for &b in raw.iter().rev() {
        enc.put(bf_freq[b as usize], bf_cumul[b as usize]);
    }
    let stream = enc.finish();

    let mut out = Vec::with_capacity(4 + bf_out.len() + stream.len());
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(&bf_out);
    out.extend_from_slice(&stream);
    out
}

/// 解包若干行量化频率表并逐行归一化；`end` 为打包区域结束位置。
fn unpack_freq_rows(
    payload: &[u8],
    pos: &mut usize,
    end: usize,
    lens: &[usize],
) -> Result<Vec<Vec<u32>>, Error> {
    if *pos + 4 > payload.len() {
        return Err(Error::Truncated("表包长度被截断"));
    }
    let raw_len = u32::from_le_bytes(payload[*pos..*pos + 4].try_into().unwrap()) as usize;
    *pos += 4;
    // 粗校验：行可为密集（1+2n）或稀疏（3+2n 上界）；精确性由末尾"恰好耗尽"校验兜底
    let max_expect: usize = lens.iter().map(|&l| 3 + l * 2).sum();
    if raw_len > max_expect {
        return Err(Error::Corrupt("表包长度异常"));
    }
    if end > payload.len() || *pos > end {
        return Err(Error::Corrupt("表包区域越界"));
    }
    // 字节频表：模式 2（稀疏 u8 量化对）→ 归一化重建
    if *pos >= payload.len() || payload[*pos] != 2 {
        return Err(Error::Corrupt("字节频表模式异常"));
    }
    *pos += 1;
    if *pos + 2 > payload.len() {
        return Err(Error::Truncated("字节频表被截断"));
    }
    let nz = u16::from_le_bytes(payload[*pos..*pos + 2].try_into().unwrap()) as usize;
    *pos += 2;
    if *pos + 2 * nz > payload.len() || nz == 0 || nz > 256 {
        return Err(Error::Corrupt("字节频表条目异常"));
    }
    let mut q8 = [0u32; 256];
    for _ in 0..nz {
        let sym = payload[*pos] as usize;
        let val = payload[*pos + 1] as u32;
        *pos += 2;
        if sym >= 256 || val == 0 || val > 255 {
            return Err(Error::Corrupt("字节频表条目越界"));
        }
        q8[sym] = val;
    }
    let (bf_f, _) = rans::normalize(&q8)
        .map_err(|e| Error::Corrupt(e.0))?
        .unwrap_or_else(|| rans::uniform(256));
    let tab = DecodeTable::build(&bf_f).map_err(|e| Error::Corrupt(e.0))?;
    if *pos > end.saturating_sub(4) {
        return Err(Error::Truncated("表包流被截断"));
    }
    let stream = &payload[*pos..end];
    let mut dec = RansDecoder::new(stream)?;
    let mut raw = vec![0u8; raw_len];
    for slot in raw.iter_mut() {
        *slot = dec.decode(&tab)? as u8;
    }
    if dec.state() != rans::LOWER || dec.unconsumed() != 0 {
        return Err(Error::Corrupt("表包 rANS 终态校验失败"));
    }
    *pos = end;

    // 按行解析（模式 0 密集 / 1 稀疏）
    let mut rp = 0usize;
    let mut out = Vec::with_capacity(lens.len());
    for &l in lens {
        if rp >= raw.len() {
            return Err(Error::Truncated("表包行被截断"));
        }
        let mode = raw[rp];
        rp += 1;
        let mut counts = Vec::with_capacity(l);
        match mode {
            0 => {
                if rp + l * 2 > raw.len() {
                    return Err(Error::Truncated("密集行被截断"));
                }
                for s in 0..l {
                    counts.push(u16::from_le_bytes([
                        raw[rp + 2 * s],
                        raw[rp + 2 * s + 1],
                    ]) as u32);
                }
                rp += l * 2;
            }
            1 => {
                if rp + 2 > raw.len() {
                    return Err(Error::Truncated("稀疏行被截断"));
                }
                let cnt = u16::from_le_bytes([raw[rp], raw[rp + 1]]) as usize;
                rp += 2;
                if rp + 3 * cnt > raw.len() {
                    return Err(Error::Truncated("稀疏行条目被截断"));
                }
                counts.resize(l, 0);
                for _ in 0..cnt {
                    let sym = raw[rp] as usize;
                    let val = u16::from_le_bytes([raw[rp + 1], raw[rp + 2]]) as u32;
                    rp += 3;
                    if sym >= l || val == 0 {
                        return Err(Error::Corrupt("稀疏行条目越界"));
                    }
                    counts[sym] = val;
                }
            }
            _ => return Err(Error::Corrupt("未知行模式")),
        }
        let (f, _) = rans::normalize(&counts)
            .map_err(|e| Error::Corrupt(e.0))?
            .unwrap_or_else(|| rans::uniform(l));
        out.push(f);
    }
    if rp != raw.len() {
        return Err(Error::Corrupt("表包行未恰好耗尽"));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// dist 码映射（repcode）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum DPiece {
    Rep(u8),
    Exp { code: u32, base: u32, nb: u32 },
}

/// 前向遍历 token，把显式距离映射为 rep/显式码（与解码端规则严格一致）。
/// `init_reps` 为入口 rep 状态；同时返回每个 token 起始时的 rep 状态
/// （供分节编码沿用连续 rep 队列）。
fn map_dists(tokens: &[Token], init_reps: [usize; 3]) -> (Vec<Option<DPiece>>, Vec<[usize; 3]>) {
    let mut reps = init_reps;
    let mut history = Vec::with_capacity(tokens.len());
    let pieces = tokens
        .iter()
        .map(|t| {
            history.push(reps);
            if t.mlen == 0 {
                return None;
            }
            let d = t.dist as usize;
            if d == reps[0] && reps[0] != 0 {
                Some(DPiece::Rep(0))
            } else if d == reps[1] && reps[1] != 0 {
                Some(DPiece::Rep(1))
            } else if d == reps[2] && reps[2] != 0 {
                Some(DPiece::Rep(2))
            } else {
                reps[2] = reps[1];
                reps[1] = reps[0];
                reps[0] = d;
                let v = d as u32 - 1;
                let (code, base, nb) = code_value(v, 24);
                Some(DPiece::Exp {
                    code: code + 3,
                    base,
                    nb,
                })
            }
        })
        .collect();
    (pieces, history)
}

/// 一个 token 的全部熵码（一次计算、三处消费，杜绝口径不一致）。
struct TokenCodes {
    lr: (u32, u32, u32),
    ml: Option<(u32, u32, u32)>,
    ds: Option<DPiece>,
}

fn compute_codes(tokens: &[Token], init_reps: [usize; 3]) -> (Vec<TokenCodes>, Vec<[usize; 3]>) {
    let (ds, history) = map_dists(tokens, init_reps);
    let codes = tokens
        .iter()
        .zip(ds)
        .map(|(t, dp)| TokenCodes {
            lr: code_value(t.lit_run, 24),
            ml: if t.mlen > 0 {
                Some(code_value(t.mlen - 4, 20))
            } else {
                None
            },
            ds: dp,
        })
        .collect();
    (codes, history)
}

// ---------------------------------------------------------------------------
// 块编码 / 解码
// ---------------------------------------------------------------------------

/// 一块的熵模型（量化后、编解码两侧一致）。
struct Models {
    lit_counts: Vec<Vec<u32>>,
    lit_f: [Vec<u32>; N_CTX],
    lit_c: [Vec<u32>; N_CTX],
    o0_f: Vec<u32>,
    o0_c: Vec<u32>,
    lr_f: Vec<u32>,
    lr_c: Vec<u32>,
    ml_f: Vec<u32>,
    ml_c: Vec<u32>,
    ds_f: Vec<u32>,
    ds_c: Vec<u32>,
}

/// 由 token 流统计并构建模型。
fn build_models(input: &[u8], tokens: &[Token]) -> Models {
    let (codes, _) = compute_codes(tokens, [0usize; 3]);

    // ---- 计数 ----
    let mut lit_counts: Vec<Vec<u32>> = vec![vec![0u32; N_LIT]; N_CTX];
    let mut lr_counts = [0u32; N_LITRUN];
    let mut ml_counts = [0u32; N_MLEN];
    let mut ds_counts = [0u32; N_DIST];
    for (t, tc) in tokens.iter().zip(&codes) {
        let s = t.lit_start as usize;
        for k in 0..t.lit_run as usize {
            let pos = s + k;
            let ctx = if pos == 0 { 0 } else { (input[pos - 1] >> 4) as usize };
            lit_counts[ctx][input[pos] as usize] += 1;
        }
        lr_counts[tc.lr.0 as usize] += 1;
        if let Some((c, _, _)) = tc.ml {
            ml_counts[c as usize] += 1;
        }
        match tc.ds {
            Some(DPiece::Rep(k)) => ds_counts[k as usize] += 1,
            Some(DPiece::Exp { code, .. }) => ds_counts[code as usize] += 1,
            None => {}
        }
    }

    // ---- 归一化（量化保证编解码两侧表严格一致）----
    let mut lit_f: [Vec<u32>; N_CTX] = Default::default();
    let mut lit_c: [Vec<u32>; N_CTX] = Default::default();
    for ctx in 0..N_CTX {
        let (f, c) = quantized_tables(&lit_counts[ctx]);
        lit_f[ctx] = f;
        lit_c[ctx] = c;
    }
    let mut o0_counts = [0u32; N_LIT];
    for ctx in &lit_counts {
        for (b, &n) in ctx.iter().enumerate() {
            o0_counts[b] += n;
        }
    }
    let (o0_f, o0_c) = quantized_tables(&o0_counts);
    let (lr_f, lr_c) = quantized_tables(&lr_counts);
    let (ml_f, ml_c) = quantized_tables(&ml_counts);
    let (ds_f, ds_c) = quantized_tables(&ds_counts);
    Models {
        lit_counts,
        lit_f,
        lit_c,
        o0_f,
        o0_c,
        lr_f,
        lr_c,
        ml_f,
        ml_c,
        ds_f,
        ds_c,
    }
}

// ---------------------------------------------------------------------------
// 熵分段：块内按 token 边界切 ~256KB 节，每节独立重估模型（LZ 窗口不变），
// 这是与 deflate 动态重估（每 16~64KB）对齐的最后一块拼图。
// ---------------------------------------------------------------------------

/// 节的目标覆盖长度。
/// 实测结论：256KB / 64KB 分裂均劣于块级统计（-1~2%）——order-1×16 rANS 的
/// 估计噪声大于自适应收益，deflate 式动态重估的优势不迁移到本引擎。
/// 取 8 MiB（对 1 MiB 块等效单节）；机制保留供未来更大块使用。
const SECTION_TARGET: usize = 1 << 23;
/// 切节时要求剩余覆盖不小于此值（避免极小尾节）。
const SECTION_MIN_TAIL: usize = 1 << 17; // 128 KiB

/// 在 token 边界上切节；保证每节非空、覆盖之和等于 total。
fn split_sections<'a>(tokens: &'a [Token], total: usize) -> Vec<&'a [Token]> {
    debug_assert_eq!(
        tokens
            .iter()
            .map(|t| t.lit_run as usize + t.mlen as usize)
            .sum::<usize>(),
        total
    );
    if total <= SECTION_TARGET + SECTION_MIN_TAIL || tokens.is_empty() {
        return vec![tokens];
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut acc = 0usize;
    for (i, t) in tokens.iter().enumerate() {
        acc += t.lit_run as usize + t.mlen as usize;
        let consumed = t.lit_start as usize + t.lit_run as usize + t.mlen as usize;
        let remaining = total - consumed;
        if acc >= SECTION_TARGET && remaining >= SECTION_MIN_TAIL && i + 1 < tokens.len() {
            out.push(&tokens[start..=i]);
            start = i + 1;
            acc = 0;
        }
    }
    if start < tokens.len() {
        out.push(&tokens[start..]);
    }
    out
}

/// 编码一个节：独立建模 + 稀疏表包 + extra 位流 + rANS 流。
/// 帧布局：[covered u32][lit_model u8][tbl_len u32][tbl][extra_len u32][extra][rans_len u32][rans]
fn encode_section(
    input: &[u8],
    tokens: &[Token],
    codes: &[TokenCodes],
    init_reps: [usize; 3],
) -> Vec<u8> {
    let covered: u32 = tokens.iter().map(|t| t.lit_run + t.mlen).sum();
    let mut m = build_models(input, tokens);

    // ---- order-0/1 字面量模型逐节择优（估计）----
    let mut bits_o0 = 0f64;
    let mut bits_o1 = 0f64;
    for (ctx, row) in m.lit_counts.iter().enumerate() {
        for (b, &n) in row.iter().enumerate() {
            if n == 0 {
                continue;
            }
            bits_o0 += n as f64 * (rans::M as f64 / m.o0_f[b] as f64).log2();
            bits_o1 += n as f64 * (rans::M as f64 / m.lit_f[ctx][b] as f64).log2();
        }
    }
    let mut rows_o1: Vec<&[u32]> = m.lit_f.iter().map(|v| v.as_slice()).collect();
    rows_o1.extend([&m.lr_f as &[u32], &m.ml_f, &m.ds_f]);
    let rows_o0 = [&m.o0_f as &[u32], &m.lr_f, &m.ml_f, &m.ds_f];
    let pack_o1 = pack_freq_rows(&rows_o1);
    let pack_o0 = pack_freq_rows(&rows_o0);
    let use_o1 = bits_o1 + 8.0 * pack_o1.len() as f64
        <= bits_o0 + 8.0 * pack_o0.len() as f64;
    let lit_model = if use_o1 { 1u8 } else { 0u8 };
    let lit_tbl = if use_o1 { pack_o1 } else { pack_o0 };
    if !use_o1 {
        for ctx in 0..N_CTX {
            m.lit_f[ctx] = m.o0_f.clone();
            m.lit_c[ctx] = m.o0_c.clone();
        }
    }

    // ---- extra 位流（前向、连续位打包）----
    let mut bw = BitWriter::new();
    for (t, tc) in tokens.iter().zip(codes.iter()) {
        bw.push(t.lit_run - tc.lr.1, tc.lr.2);
        if let Some(mc) = tc.ml {
            bw.push((t.mlen - 4) - mc.1, mc.2);
        }
        if let Some(DPiece::Exp { base, nb, .. }) = tc.ds {
            bw.push((t.dist - 1) - base, nb);
        }
    }
    let extra = bw.finish();

    // ---- rANS 逆向编码（预计算倒数符号）----
    let mut lit_syms: Vec<Vec<EncSym>> = Vec::with_capacity(N_CTX);
    for ctx in 0..N_CTX {
        lit_syms.push(
            m.lit_f[ctx]
                .iter()
                .zip(&m.lit_c[ctx])
                .map(|(&f, &c)| EncSym::new(f, c))
                .collect(),
        );
    }
    let lr_syms: Vec<EncSym> = m
        .lr_f
        .iter()
        .zip(&m.lr_c)
        .map(|(&f, &c)| EncSym::new(f, c))
        .collect();
    let ml_syms: Vec<EncSym> = m
        .ml_f
        .iter()
        .zip(&m.ml_c)
        .map(|(&f, &c)| EncSym::new(f, c))
        .collect();
    let ds_syms: Vec<EncSym> = m
        .ds_f
        .iter()
        .zip(&m.ds_c)
        .map(|(&f, &c)| EncSym::new(f, c))
        .collect();

    let mut enc = RansEncoder::new();
    enc.reserve(input.len());
    for (t, tc) in tokens.iter().rev().zip(codes.iter().rev()) {
        if let (Some(mc), Some(dp)) = (tc.ml, tc.ds) {
            match dp {
                DPiece::Rep(k) => enc.put_sym(&ds_syms[k as usize]),
                DPiece::Exp { code, .. } => enc.put_sym(&ds_syms[code as usize]),
            }
            enc.put_sym(&ml_syms[mc.0 as usize]);
        }
        let s = t.lit_start as usize;
        let l = t.lit_run as usize;
        for k in (0..l).rev() {
            let pos = s + k;
            let ctx = if pos == 0 { 0 } else { (input[pos - 1] >> 4) as usize };
            enc.put_sym(&lit_syms[ctx][input[pos] as usize]);
        }
        enc.put_sym(&lr_syms[tc.lr.0 as usize]);
    }
    let stream = enc.finish();

    let mut out = Vec::with_capacity(17 + lit_tbl.len() + extra.len() + stream.len());
    out.extend_from_slice(&covered.to_le_bytes());
    out.push(lit_model);
    out.extend_from_slice(&(lit_tbl.len() as u32).to_le_bytes());
    out.extend_from_slice(&lit_tbl);
    out.extend_from_slice(&(extra.len() as u32).to_le_bytes());
    out.extend_from_slice(&extra);
    out.extend_from_slice(&(stream.len() as u32).to_le_bytes());
    out.extend_from_slice(&stream);
    out
}

/// 由一套 token 生成完整块 payload（分段 + 节帧；不含块头）。
/// `inner_parallel`：块内节并行（仅当容器层块数不足时启用，避免超订）。
fn build_payload(input: &[u8], tokens: &[Token], inner_parallel: bool) -> Vec<u8> {
    if tokens.is_empty() {
        // 空块：零节
        let mut empty = Vec::with_capacity(2);
        empty.extend_from_slice(&0u16.to_le_bytes());
        return empty;
    }
    let sections = split_sections(tokens, input.len());
    // rep 状态跨节连续：全块一次映射，按节切片并携带各节入口 rep 队列
    let (codes_all, reps_history) = compute_codes(tokens, [0usize; 3]);
    let mut out = Vec::with_capacity(input.len() / 3 + 4096);
    out.extend_from_slice(&(sections.len() as u16).to_le_bytes());
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    // 各节的 (token, code) 切片与入口 reps
    let mut sec_tokens: Vec<&[Token]> = Vec::with_capacity(sections.len());
    let mut sec_codes: Vec<&[TokenCodes]> = Vec::with_capacity(sections.len());
    let mut sec_reps: Vec<[usize; 3]> = Vec::with_capacity(sections.len());
    let mut idx = 0usize;
    for sec in &sections {
        sec_tokens.push(sec);
        sec_codes.push(&codes_all[idx..idx + sec.len()]);
        sec_reps.push(reps_history[idx]);
        idx += sec.len();
    }

    if inner_parallel && sections.len() > 1 && cores > 1 {
        let workers = cores.min(sections.len());
        let per = sections.len().div_ceil(workers);
        std::thread::scope(|s| {
            let mut handles = Vec::new();
            for (w, group) in sec_tokens.chunks(per).enumerate() {
                let idx0 = w * per;
                let codes_g = &sec_codes[idx0..idx0 + group.len()];
                let reps_g = &sec_reps[idx0..idx0 + group.len()];
                let base = idx0;
                handles.push(s.spawn(move || -> Vec<(usize, Vec<u8>)> {
                    group
                        .iter()
                        .enumerate()
                        .map(|(k, sec)| {
                            (
                                base + k,
                                encode_section(input, sec, &codes_g[k], reps_g[k]),
                            )
                        })
                        .collect()
                }));
            }
            let mut results: Vec<Vec<(usize, Vec<u8>)>> = Vec::with_capacity(handles.len());
            for h in handles {
                results.push(h.join().unwrap());
            }
            let mut slots: Vec<Vec<u8>> = (0..sections.len()).map(|_| Vec::new()).collect();
            for r in results {
                for (idx, f) in r {
                    slots[idx] = f;
                }
            }
            for f in slots {
                out.extend_from_slice(&f);
            }
        });
    } else {
        for k in 0..sections.len() {
            out.extend_from_slice(&encode_section(
                input,
                sec_tokens[k],
                sec_codes[k],
                sec_reps[k],
            ));
        }
    }
    out
}

/// 块编码：贪婪解析 + 最优解析多轮，全部候选**真实编码取最小**——
/// 保证启用候选比较的档位永不劣于贪婪解析。
pub fn encode_block(input: &[u8], p: &Level, inner_parallel: bool) -> Vec<u8> {
    fn consider(
        input: &[u8],
        tokens: &[Token],
        inner_parallel: bool,
        best: &mut Option<Vec<u8>>,
    ) {
        let payload = build_payload(input, tokens, inner_parallel);
        if best.as_ref().map_or(true, |b| payload.len() < b.len()) {
            *best = Some(payload);
        }
    }

    let mut finder = lz::Finder::new(input.len());
    let greedy = lz::parse(input, p, &mut finder);

    let mut best: Option<Vec<u8>> = None;
    if !p.optimal {
        consider(input, &greedy, inner_parallel, &mut best);
    } else {
        let m0 = build_models(input, &greedy);
        let pr = lz::Prices::from_models(&m0.lit_f, &m0.ml_f, &m0.ds_f, &m0.lr_f);
        let (t1, _) = lz::opt_parse(input, p, &pr);
        if p.opt_rounds >= 2 {
            consider(input, &greedy, inner_parallel, &mut best);
        }
        consider(input, &t1, inner_parallel, &mut best);
        if p.opt_rounds >= 3 {
            let m1 = build_models(input, &t1);
            let pr1 = lz::Prices::from_models(&m1.lit_f, &m1.ml_f, &m1.ds_f, &m1.lr_f);
            let (t2, _) = lz::opt_parse(input, p, &pr1);
            consider(input, &t2, inner_parallel, &mut best);
        }
    }
    let payload = best.unwrap();

    let mut out = Vec::with_capacity(payload.len() + 8);
    out.extend_from_slice(&(input.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc32(input).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

/// 解码一个节：直接写入块级全局输出 `out`（匹配距离按块全局引用，
/// 跨节回看天然正确）；`section_end` 为本节在全局输出中的结束位置。
fn decode_section(
    frame: &[u8],
    out: &mut Vec<u8>,
    section_end: usize,
    reps: &mut [usize; 3],
) -> Result<(), Error> {
    if frame.len() < 4 + 1 + 4 + 4 + 4 {
        return Err(Error::Truncated("节头不完整"));
    }
    let lit_model = frame[4];
    let tbl_len = u32::from_le_bytes(frame[5..9].try_into().unwrap()) as usize;
    let mut rd = 9usize;
    if rd + tbl_len + 8 > frame.len() {
        return Err(Error::Truncated("节帧被截断"));
    }
    let lens: Vec<usize> = match lit_model {
        0 => vec![N_LIT, N_LITRUN, N_MLEN, N_DIST],
        1 => {
            let mut v = vec![N_LIT; N_CTX];
            v.extend_from_slice(&[N_LITRUN, N_MLEN, N_DIST]);
            v
        }
        _ => return Err(Error::Corrupt("未知字面量模型")),
    };
    let tbl_end = rd + tbl_len;
    let rows = unpack_freq_rows(frame, &mut rd, tbl_end, &lens)?;
    let n_lit_rows = if lit_model == 1 { N_CTX } else { 1 };
    let (lit_rows, rest) = rows.split_at(n_lit_rows);
    let lit_f: [Vec<u32>; N_CTX] = {
        let mut a: [Vec<u32>; N_CTX] = Default::default();
        if lit_model == 0 {
            for slot in &mut a {
                *slot = lit_rows[0].clone();
            }
        } else {
            for (ctx, row) in lit_rows.iter().enumerate() {
                a[ctx] = row.clone();
            }
        }
        a
    };
    let lr_f = &rest[0];
    let ml_f = &rest[1];
    let ds_f = &rest[2];
    // 仅对实际会被访问的上下文全量建 LUT；未用上下文用占位（近 memset）
    let lit_tabs: [DecodeTable; N_CTX] = {
        let mut arr: Vec<DecodeTable> = Vec::with_capacity(N_CTX);
        for ctx in 0..N_CTX {
            let used = lit_f[ctx].iter().any(|&f| f > 0);
            arr.push(if used {
                DecodeTable::build(&lit_f[ctx]).map_err(|e| Error::Corrupt(e.0))?
            } else {
                DecodeTable::placeholder(N_LIT)
            });
        }
        arr.try_into().ok().expect("16 张表")
    };
    let lr_tab = DecodeTable::build(lr_f).map_err(|e| Error::Corrupt(e.0))?;
    let ml_tab = DecodeTable::build(ml_f).map_err(|e| Error::Corrupt(e.0))?;
    let ds_tab = DecodeTable::build(ds_f).map_err(|e| Error::Corrupt(e.0))?;

    let extra_len = u32::from_le_bytes(frame[rd..rd + 4].try_into().unwrap()) as usize;
    rd += 4;
    if rd + extra_len + 4 > frame.len() {
        return Err(Error::Truncated("节 extra 被截断"));
    }
    let extra = &frame[rd..rd + extra_len];
    rd += extra_len;
    let rans_len = u32::from_le_bytes(frame[rd..rd + 4].try_into().unwrap()) as usize;
    rd += 4;
    if rd + rans_len != frame.len() {
        return Err(Error::Corrupt("节长度字段与实际不符"));
    }
    let mut dec = RansDecoder::new(&frame[rd..])?;
    let mut exr = BitReader::new(extra);

    while out.len() < section_end {
        let c = dec.decode(&lr_tab)?;
        let (base, nb) = code_geom(c, 24);
        let litrun = base + exr.read(nb)?;
        let start = out.len();
        if start + litrun as usize > section_end {
            return Err(Error::Corrupt("字面量超出节长"));
        }
        out.resize(start + litrun as usize, 0);
        let mut ctx = if start == 0 { 0usize } else { (out[start - 1] >> 4) as usize };
        for j in 0..litrun as usize {
            let s = dec.decode(&lit_tabs[ctx])?;
            out[start + j] = s as u8;
            ctx = (s as usize) >> 4;
        }
        if out.len() < section_end {
            let c = dec.decode(&ml_tab)?;
            let (base, nb) = code_geom(c, 20);
            let n = base + exr.read(nb)?;
            let mlen = n as usize + 4;
            let c = dec.decode(&ds_tab)?;
            let dist = if c < 3 {
                let k = c as usize;
                if reps[k] == 0 {
                    return Err(Error::Corrupt("rep 码引用了空距离"));
                }
                reps[k]
            } else {
                let (base, nb) = code_geom(c - 3, 24);
                let v = (base + exr.read(nb)?) as usize;
                let d = v + 1;
                reps[2] = reps[1];
                reps[1] = reps[0];
                reps[0] = d;
                d
            };
            if dist > out.len() {
                return Err(Error::Corrupt("匹配距离超出已解出内容"));
            }
            if out.len() + mlen > section_end {
                return Err(Error::Corrupt("匹配长度超出节尾"));
            }
            copy_match(out, dist, mlen);
        }
    }
    if dec.state() != rans::LOWER || dec.unconsumed() != 0 {
        return Err(Error::Corrupt("rANS 终态校验失败"));
    }
    if exr.consumed() != extra.len() {
        return Err(Error::Corrupt("extra 位流未恰好耗尽"));
    }
    if out.len() != section_end {
        return Err(Error::Corrupt("节长不一致"));
    }
    Ok(())
}

/// 块解码：扫节帧边界 → 逐节解码（ctx 链跨节依赖，顺序执行）→ CRC。
pub fn decode_block(payload: &[u8]) -> Result<Vec<u8>, Error> {
    const HDR: usize = 10;
    if payload.len() < HDR {
        return Err(Error::Truncated("块 payload 过短"));
    }
    let orig_len = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
    let crc = u32::from_le_bytes(payload[4..8].try_into().unwrap());
    let nsec = u16::from_le_bytes(payload[8..10].try_into().unwrap()) as usize;

    // 扫描节帧边界（各长度字段显式，纯算术、零解码）
    let mut pos = HDR;
    let mut frames: Vec<&[u8]> = Vec::with_capacity(nsec.max(1));
    let mut covered_sum = 0usize;
    for _ in 0..nsec {
        if pos + 17 > payload.len() {
            return Err(Error::Truncated("节头不完整"));
        }
        let covered = u32::from_le_bytes(payload[pos..pos + 4].try_into().unwrap()) as usize;
        let tbl_len = u32::from_le_bytes(payload[pos + 5..pos + 9].try_into().unwrap()) as usize;
        if pos + 9 + tbl_len + 8 > payload.len() {
            return Err(Error::Truncated("节帧被截断"));
        }
        let extra_len =
            u32::from_le_bytes(payload[pos + 9 + tbl_len..pos + 13 + tbl_len].try_into().unwrap())
                as usize;
        let rpos = pos + 13 + tbl_len + extra_len;
        if rpos + 4 > payload.len() {
            return Err(Error::Truncated("节帧被截断"));
        }
        let rans_len = u32::from_le_bytes(payload[rpos..rpos + 4].try_into().unwrap()) as usize;
        let flen = 13 + tbl_len + extra_len + 4 + rans_len;
        if pos + flen > payload.len() {
            return Err(Error::Truncated("节帧被截断"));
        }
        frames.push(&payload[pos..pos + flen]);
        covered_sum += covered;
        pos += flen;
    }
    if pos != payload.len() {
        return Err(Error::Corrupt("块长度字段与实际不符"));
    }
    if covered_sum != orig_len {
        return Err(Error::Corrupt("节覆盖总长与块长不符"));
    }

    let mut out = Vec::with_capacity(orig_len.min(1 << 24));
    let mut done = 0usize;
    let mut reps = [0usize; 3];
    for f in &frames {
        let covered =
            u32::from_le_bytes(f[0..4].try_into().unwrap()) as usize;
        done += covered;
        decode_section(f, &mut out, done, &mut reps)?;
    }
    if out.len() != orig_len {
        return Err(Error::Corrupt("块长不一致"));
    }
    if crc32(&out) != crc {
        return Err(Error::Corrupt("块 CRC 校验失败"));
    }
    Ok(out)
}

/// LZ 匹配拷贝（重叠语义：dist < len 时按字节展开）。
#[inline]
fn copy_match(out: &mut Vec<u8>, dist: usize, len: usize) {
    if dist >= len {
        let s = out.len() - dist;
        out.extend_from_within(s..s + len);
    } else {
        for _ in 0..len {
            let b = out[out.len() - dist];
            out.push(b);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lz::level_params;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545F4914F6CDD1D)
        }
    }

    fn roundtrip(input: &[u8], level: u8) {
        let p = level_params(level);
        let packed = encode_block(input, &p, false);
        let out = decode_block(&packed).expect("解码失败");
        assert_eq!(out, input, "级别 {level} 往返不一致");
    }

    #[test]
    fn roundtrip_various() {
        let mut rng = Rng(1);
        roundtrip(b"", 9);
        roundtrip(b"a", 9);
        roundtrip(b"ab", 9);
        roundtrip(b"aaaaaaaaaaaaaaaaaaaa", 9);
        roundtrip(b"abcabcabcabcabcabcabc", 5);
        let rnd: Vec<u8> = (0..1000).map(|_| rng.next() as u8).collect();
        roundtrip(&rnd, 9);
        let zeros = vec![0u8; 100_000];
        roundtrip(&zeros, 9);
        let mut mixed = Vec::new();
        for _ in 0..50 {
            for _ in 0..100 {
                mixed.push(rng.next() as u8);
            }
            let pat: Vec<u8> = (0..64).map(|_| rng.next() as u8).collect();
            for _ in 0..4 {
                mixed.extend_from_slice(&pat);
            }
        }
        for lvl in 1..=9u8 {
            roundtrip(&mixed, lvl);
        }
    }

    #[test]
    fn repcodes_exercised() {
        // 周期性距离结构应大量触发 rep 码
        let mut input = Vec::new();
        let pat: Vec<u8> = (0..40).map(|i| (i * 7 + 1) as u8).collect();
        for _ in 0..200 {
            input.extend_from_slice(&pat);
            input.extend_from_slice(b"&&");
        }
        let p = level_params(9);
        let packed = encode_block(&input, &p, false);
        assert!(decode_block(&packed).unwrap() == input);
        // rep 码命中应可观测：用小距离结构重复
        let mut rep_input = Vec::new();
        for i in 0..300u32 {
            rep_input.extend_from_slice(&i.to_le_bytes());
            rep_input.extend_from_slice(&42u32.to_le_bytes());
        }
        roundtrip(&rep_input, 9);
    }

    #[test]
    fn large_block_multi_chunk_tokens() {
        let mut rng = Rng(99);
        let mut input = Vec::new();
        let mut pat = Vec::new();
        for _ in 0..4096 {
            pat.push(rng.next() as u8);
        }
        for _ in 0..100 {
            input.extend_from_slice(&pat);
            for _ in 0..3000 {
                input.push(rng.next() as u8);
            }
        }
        assert!(input.len() > 500_000);
        roundtrip(&input, 9);
    }

    #[test]
    fn corrupt_payload_rejected() {
        let mut rng = Rng(5);
        let mut input = Vec::new();
        let pat: Vec<u8> = (0..256).map(|_| rng.next() as u8).collect();
        for _ in 0..2000 {
            input.extend_from_slice(&pat);
            for _ in 0..100 {
                input.push(rng.next() as u8);
            }
        }
        let packed = encode_block(&input, &level_params(9), false);
        assert!(packed.len() > 2000);
        for k in (16..packed.len()).step_by(37) {
            let mut bad = packed.clone();
            bad[k] ^= 0xA5;
            let _ = decode_block(&bad);
        }
        for k in [0, 8, 20, 400, packed.len() / 2, packed.len() - 1] {
            let bad = &packed[..k];
            assert!(decode_block(bad).is_err(), "截断到 {k} 应报错");
        }
    }
}

