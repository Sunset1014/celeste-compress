//! rANS 熵编码器 —— Celeste 的熵编码核心。
//!
//! rANS（range Asymmetric Numeral Systems）把"当前状态 x"视作对已编码符号流的
//! 精确算术编码：追加符号 s 是对 x 施加单射变换 C，弹出符号是它的逆变换 D。
//! 与逐位进位的算术编码器不同，rANS 的重整化以整字节（此处为整 16 位字）为单位
//! 向**后**写入，解码器从流末尾反向读取——因此编码必须按解码的**逆序**进行。
//!
//! # 数学约定（本实现的参数化推导）
//!
//! * 概率表总频 `M = 2^16 = 65536`，单符号频率 `f ∈ [1, M]`，累计频率 `c`。
//! * IO 基数 `b = 2^16`（每次重整化吞吐一个 16 位字），状态为 u32。
//! * **不变式**：每步编码之后 `L ≤ x < L·b`，其中 `L = M = 2^16`，
//!   即 `x ∈ [2^16, 2^32)`，恰好铺满 u32。
//! * 编码步（先重整化，后施加 C）：
//!   ```text
//!   while x ≥ L·f: 输出低 16 位字，x >>= 16      // 阈值 = L·f·b/M = L·f
//!   x' = (x / f)·M + (x mod f) + c
//!   ```
//!   上界：重整化后 `x < L·f ⇒ x/f ≤ L-1 ⇒ x' < L·M = 2^32`，恰好不溢出；
//!   下界：重整化后 `x ≥ L·f/b = f`（无推动时 x ≥ L ≥ f 亦成立），
//!   故 `x' ≥ (x/f)·M ≥ M = L`，不变式得以维持。
//! * 解码步（先施加 D，后重整化）：
//!   ```text
//!   slot = x mod M；据此查表得 s、f、c
//!   x' = f·(x / M) + (slot - c)                  // D 是 C 的精确逆
//!   while x' < L: x' = x'·b + 吸入一个 16 位字     // 精确逆向编码器的推动
//!   ```
//!   解码器"拉到 x ≥ L 为止"与编码器"推到 x < L·f 为止"作用于不同的状态值，
//!   但由不变式 `x ∈ [L, L·b)` 可证两者吞吐的字数严格一致。
//! * 流布局：编码器按时间顺序追加重整化字，最后追加 4 字节小端终态；
//!   解码器从末尾读出终态后，以相反顺序逐字回拉。
//! * 全程完成后解码器状态必然回到初值 `L` 且恰好耗尽字节——这被用作完整性校验。
//!
//! 概率精度 16 位（ryg_rans 的字节级示例为 8 位），建模粒度翻倍，
//! 对偏斜分布（如自然文本）的重整化损耗更小。

use crate::Error;

/// 概率表总频 M = 2^16。
pub const SCALE_BITS: u32 = 16;
/// 概率表总频。
pub const M: u32 = 1 << SCALE_BITS;
/// 状态下界 L（等于 M，使区间 [L, L·b) 恰好铺满 u32）。
pub const LOWER: u32 = M;

/// 归一化失败（理论上仅路径化的字母表尺寸会触发）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableError(pub &'static str);

/// 把符号计数归一化为总频恰为 M 的频率表与累计频率表。
///
/// 规则：出现过的符号频率至少为 1；余量按"分数部分最大者优先"分配，
/// 超出时从最大频率扣除（保持出现过的符号 ≥ 1）。
/// 全零计数返回 `None`，调用方应改用均匀哑表（该模型在本块中未被使用）。
/// 注意频率用 u32：单符号满概率 f = M = 65536 超出 u16 范围。
pub fn normalize(counts: &[u32]) -> Result<Option<(Vec<u32>, Vec<u32>)>, TableError> {
    let n = counts.len();
    if n > M as usize {
        return Err(TableError("字母表大于总频 M"));
    }
    let total: u64 = counts.iter().map(|&c| c as u64).sum();
    if total == 0 {
        return Ok(None);
    }

    let mut freq: Vec<u32> = counts
        .iter()
        .map(|&c| {
            if c == 0 {
                0u32
            } else {
                // floor(c·M/total)，出现过的符号保底 1
                (((c as u64 * M as u64) / total).min(M as u64) as u32).max(1)
            }
        })
        .collect();

    // 精确调和到 Σf == M
    let diff = M as i64 - freq.iter().map(|&f| f as i64).sum::<i64>();
    if diff > 0 {
        // 分数部分（c·M mod total）大者优先补 1
        let mut order: Vec<usize> = (0..n)
            .filter(|&i| counts[i] > 0)
            .collect();
        order.sort_unstable_by(|&a, &b| {
            let ra = (counts[a] as u64 * M as u64) % total;
            let rb = (counts[b] as u64 * M as u64) % total;
            rb.cmp(&ra).then(b.cmp(&a))
        });
        let mut left = diff;
        let mut k = 0usize;
        while left > 0 {
            let i = order[k % order.len()];
            if freq[i] < M {
                freq[i] += 1;
                left -= 1;
            }
            k += 1;
        }
    } else if diff < 0 {
        // 路径化溢出防护：从最大频率扣除，保持出现过的符号 ≥ 1
        let mut left = -diff;
        while left > 0 {
            let mut best = usize::MAX;
            let mut bf = 1u32;
            for i in 0..n {
                if counts[i] > 0 && freq[i] > bf {
                    bf = freq[i];
                    best = i;
                }
            }
            if best == usize::MAX {
                return Err(TableError("无法归一化：全表频率已到下界"));
            }
            freq[best] -= 1;
            left -= 1;
        }
    }

    let mut cumul = Vec::with_capacity(n);
    let mut acc = 0u32;
    for &f in &freq {
        cumul.push(acc);
        acc += f;
    }
    debug_assert_eq!(acc, M);
    Ok(Some((freq, cumul)))
}

/// 构造均匀哑表（总频恰为 M），用于本块中未被使用的模型。
pub fn uniform(alphabet: usize) -> (Vec<u32>, Vec<u32>) {
    assert!(alphabet >= 1 && alphabet <= M as usize);
    let base = M / alphabet as u32;
    let rem = (M % alphabet as u32) as usize;
    let mut freq = vec![base; alphabet];
    for f in freq.iter_mut().take(rem) {
        *f += 1;
    }
    let mut cumul = Vec::with_capacity(alphabet);
    let mut acc = 0u32;
    for &f in &freq {
        cumul.push(acc);
        acc += f;
    }
    (freq, cumul)
}

/// 解码用查找表：slot → 符号索引（65536 项直接映射，O(1)）。
pub struct DecodeTable {
    pub freq: Vec<u32>,
    pub cumul: Vec<u32>,
    lut: Vec<u8>,
}

impl DecodeTable {
    /// 由频率表构建。要求 alphabet ≤ 256 且 Σf == M。
    pub fn build(freq: &[u32]) -> Result<Self, TableError> {
        if freq.len() > 256 {
            return Err(TableError("字母表超过 256，超出 u8 LUT 容量"));
        }
        let sum: u32 = freq.iter().sum();
        if sum != M {
            return Err(TableError("频率表总和不等于 M"));
        }
        let mut lut = vec![0u8; M as usize];
        let mut cumul = Vec::with_capacity(freq.len());
        let mut acc = 0u32;
        for (i, &f) in freq.iter().enumerate() {
            cumul.push(acc);
            if f > 0 {
                let s = i as u8;
                for e in &mut lut[acc as usize..(acc + f) as usize] {
                    *e = s;
                }
            }
            acc += f;
        }
        Ok(Self {
            freq: freq.to_vec(),
            cumul,
            lut,
        })
    }

    #[inline(always)]
    pub fn lookup(&self, slot: u32) -> u32 {
        self.lut[slot as usize] as u32
    }

    /// 占位表：给"本节中绝不访问"的上下文用（LUT 零填充 ≈ memset，近零成本）。
    pub fn placeholder(alphabet: usize) -> Self {
        Self {
            freq: vec![0; alphabet],
            cumul: vec![0; alphabet],
            lut: vec![0u8; M as usize],
        }
    }
}

/// rANS 编码器。符号必须按解码顺序的**逆序**投入。
pub struct RansEncoder {
    x: u32,
    out: Vec<u8>,
}

/// 预计算符号（ryg_rans 的 Alverson 倒数除法：用乘法 + 移位替代除法）。
/// 恒等式：x' = (x/f)·M + (x mod f) + c = x + bias + q·(M - f)，q = x/f。
pub struct EncSym {
    /// 32 位定点倒数频率。
    pub rcp_freq: u32,
    pub rcp_shift: u32,
    /// f（重整化阈值 L·f 用）。
    pub f: u32,
    /// M - f。
    pub cmpl: u32,
    /// bias：普通符号 = c；f = 1 时 = c + M - 1（倒数近似修正）。
    pub bias: u32,
}

impl EncSym {
    pub fn new(f: u32, c: u32) -> Self {
        debug_assert!(c + f <= M);
        if f == 0 {
            // 未使用的符号：不会被编码；给防御性哑值（阈值设为不可达）
            return Self {
                rcp_freq: 1,
                rcp_shift: 0,
                f: u32::MAX,
                cmpl: 0,
                bias: 0,
            };
        }
        if f < 2 {
            // f = 1：rcp = 2^32 - 1，q = x - 1（x ≥ 1）；
            // 需要 x' = x·M + c = bias + x + (x-1)(M-1) = x·M + (bias + 1 - M)
            // → bias = c + M - 1
            Self {
                rcp_freq: 0xFFFF_FFFF,
                rcp_shift: 0,
                f: 1,
                cmpl: M - 1,
                bias: c + M - 1,
            }
        } else {
            let mut shift = 0u32;
            while f > (1u32 << shift) {
                shift += 1;
            }
            let rcp_freq = (((1u64 << (shift + 31)) + f as u64 - 1) / f as u64) as u32;
            Self {
                rcp_freq,
                rcp_shift: shift - 1,
                f,
                cmpl: M - f,
                bias: c,
            }
        }
    }
}

impl RansEncoder {
    pub fn new() -> Self {
        Self {
            x: LOWER,
            out: Vec::new(),
        }
    }

    /// 预留输出容量（按原始字节数估计）。
    pub fn reserve(&mut self, n: usize) {
        self.out.reserve(n / 2 + 1024);
    }

    /// 追加一个符号（f ≥ 1，c + f ≤ M；f 允许取 M，此时零比特成本）。
    #[inline(always)]
    pub fn put(&mut self, freq: u32, cumul: u32) {
        debug_assert!(freq > 0 && cumul + freq <= M);
        let f = freq;
        // 重整化：while x ≥ L·f（即 x>>16 ≥ f），按 16 位字右移输出
        while (self.x >> SCALE_BITS) >= f {
            self.out
                .extend_from_slice(&(self.x as u16).to_le_bytes());
            self.x >>= SCALE_BITS;
        }
        // C(s, x) = (x/f)·M + (x mod f) + c；f = M 时不推动且 x' == x
        let q = self.x / f;
        self.x = (q << SCALE_BITS) + (self.x - q * f) + cumul;
    }

    /// 用预计算倒数追加符号（热路径，无除法）。
    #[inline(always)]
    pub fn put_sym(&mut self, s: &EncSym) {
        while (self.x >> SCALE_BITS) >= s.f {
            self.out
                .extend_from_slice(&(self.x as u16).to_le_bytes());
            self.x >>= SCALE_BITS;
        }
        let q = ((((self.x as u64) * s.rcp_freq as u64) >> 32) >> s.rcp_shift) as u32;
        self.x = self.x + s.bias + q * s.cmpl;
    }

    /// 结束编码：追加 4 字节小端终态并返回完整流。
    pub fn finish(mut self) -> Vec<u8> {
        debug_assert!(self.x >= LOWER);
        self.out.extend_from_slice(&self.x.to_le_bytes());
        self.out
    }
}

impl Default for RansEncoder {
    fn default() -> Self {
        Self::new()
    }
}

/// rANS 解码器：从流末尾反向回拉。
pub struct RansDecoder<'a> {
    x: u32,
    buf: &'a [u8],
    /// 下一次回拉的起始字节位置（向低地址移动）。
    pos: usize,
}

impl<'a> RansDecoder<'a> {
    /// 用完整 rANS 流构造；终态取自最后 4 字节。
    pub fn new(buf: &'a [u8]) -> Result<Self, Error> {
        if buf.len() < 4 {
            return Err(Error::Truncated("rANS 流不足 4 字节"));
        }
        let pos = buf.len() - 4;
        let x = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
        if x < LOWER {
            return Err(Error::Corrupt("rANS 终态低于下界"));
        }
        Ok(Self { x, buf, pos })
    }

    /// 回拉一个 16 位字（从尾部向头部反向消费）。
    #[inline(always)]
    fn pull(&mut self) -> Result<u32, Error> {
        if self.pos < 2 {
            return Err(Error::Corrupt("rANS 流提前耗尽"));
        }
        self.pos -= 2;
        Ok(u16::from_le_bytes([
            self.buf[self.pos],
            self.buf[self.pos + 1],
        ]) as u32)
    }

    /// 解码一个符号：重整化 → 查表 → 施加 D。
    #[inline(always)]
    pub fn decode(&mut self, tab: &DecodeTable) -> Result<u32, Error> {
        while self.x < LOWER {
            let w = self.pull()?;
            self.x = (self.x << SCALE_BITS) | w;
        }
        let slot = self.x & (M - 1);
        let s = tab.lookup(slot);
        let f = tab.freq[s as usize];
        let c = tab.cumul[s as usize];
        // D(x)：x' = f·(x/M) + (slot - c)；上界 f·(x/M) ≤ M·(x/M) < L·M = 2^32
        self.x = (self.x >> SCALE_BITS) * f + (slot - c);
        Ok(s)
    }

    /// 当前状态（用于终态校验）。
    pub fn state(&self) -> u32 {
        self.x
    }

    /// 剩余未消费的字节数（用于耗尽校验）。
    pub fn unconsumed(&self) -> usize {
        self.pos
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// xorshift64* 确定性伪随机。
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
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }
    }

    fn roundtrip(counts: &[u32], symbols: &[u32], seed: u64) {
        let (freq, cumul) = normalize(counts)
            .expect("归一化失败")
            .expect("计数不应为空");
        let tab = DecodeTable::build(&freq).expect("建表失败");

        let mut enc = RansEncoder::new();
        // 按解码逆序投入
        for &s in symbols.iter().rev() {
            enc.put(freq[s as usize], cumul[s as usize]);
        }
        let stream = enc.finish();

        let mut dec = RansDecoder::new(&stream).expect("流合法");
        let mut out = Vec::with_capacity(symbols.len());
        for _ in 0..symbols.len() {
            out.push(dec.decode(&tab).expect("解码失败"));
        }
        assert_eq!(dec.state(), LOWER, "终态应回到 L");
        assert_eq!(dec.unconsumed(), 0, "流应恰好耗尽");
        assert_eq!(out, symbols, "解码序列应与原序列一致");

        // 抑制未使用告警
        let _ = Rng(seed);
    }

    #[test]
    fn uniform_binary() {
        let mut rng = Rng(0xDEADBEEF);
        let counts = [1000u32, 1000];
        let symbols: Vec<u32> = (0..10_000).map(|_| rng.below(2) as u32).collect();
        roundtrip(&counts, &symbols, 1);
    }

    #[test]
    fn skewed_binary() {
        let mut rng = Rng(12345);
        let counts = [100_000u32, 1_000, 10];
        let symbols: Vec<u32> = (0..50_000)
            .map(|_| {
                let r = rng.below(101_010);
                if r < 100_000 {
                    0
                } else if r < 101_000 {
                    1
                } else {
                    2
                }
            })
            .collect();
        roundtrip(&counts, &symbols, 2);
    }

    #[test]
    fn extreme_skew() {
        // f=1 的极稀有符号 + 主导符号
        let mut rng = Rng(777);
        let counts = [65_535u32, 1];
        let mut symbols = vec![0u32; 30_000];
        for _ in 0..20 {
            symbols[rng.below(30_000) as usize] = 1;
        }
        roundtrip(&counts, &symbols, 3);
    }

    #[test]
    fn single_symbol_zero_cost() {
        let counts = [0u32, 65_536, 0];
        let symbols = vec![1u32; 1000];
        roundtrip(&counts, &symbols, 4);
    }

    #[test]
    fn full_alphabet() {
        let mut rng = Rng(8888);
        let counts: Vec<u32> = (0..256).map(|i| (i * i + 1) as u32).collect();
        let symbols: Vec<u32> = (0..20_000).map(|_| rng.below(256) as u32).collect();
        roundtrip(&counts, &symbols, 5);
    }

    #[test]
    fn empty_stream() {
        // 零符号：流应只有 4 字节终态且能完整解码
        let counts = [5u32, 5];
        let (freq, _cumul) = normalize(&counts).unwrap().unwrap();
        let tab = DecodeTable::build(&freq).unwrap();
        let stream = RansEncoder::new().finish();
        assert_eq!(stream.len(), 4);
        let mut dec = RansDecoder::new(&stream).unwrap();
        assert_eq!(dec.state(), LOWER);
        assert_eq!(dec.unconsumed(), 0);
        let _ = tab;
    }

    #[test]
    fn normalize_edges() {
        // 全零 → None
        assert!(normalize(&[0, 0, 0]).unwrap().is_none());
        // 单符号 → 全部质量
        let (f, c) = normalize(&[7, 0, 0]).unwrap().unwrap();
        assert_eq!(f, vec![65536, 0, 0]);
        assert_eq!(c, vec![0, 65536, 65536]);
        // 均匀除不尽 → 精确调和
        let (f, _) = normalize(&[1, 1, 1]).unwrap().unwrap();
        assert_eq!(f.iter().map(|&x| x as u32).sum::<u32>(), M);
        // 大小悬殊
        let (f, _) = normalize(&[1_000_000, 1, 1, 1]).unwrap().unwrap();
        assert_eq!(f.iter().map(|&x| x as u32).sum::<u32>(), M);
        assert!(f[1] >= 1 && f[2] >= 1 && f[3] >= 1);
    }

    #[test]
    fn corrupt_stream_rejected() {
        let counts = [100u32, 100];
        let (freq, cumul) = normalize(&counts).unwrap().unwrap();
        let tab = DecodeTable::build(&freq).unwrap();
        let mut enc = RansEncoder::new();
        for _ in 0..100 {
            enc.put(freq[0], cumul[0]);
        }
        let stream = enc.finish();
        // 截断
        let bad = &stream[..stream.len() - 2];
        assert!(RansDecoder::new(bad).is_err());
        // 篡改终态低位 → 大概率解码出错或终态校验失败
        let mut bad2 = stream.clone();
        let n = bad2.len();
        bad2[n - 1] ^= 0xFF;
        if let Ok(mut dec) = RansDecoder::new(&bad2) {
            let mut ok = true;
            for _ in 0..100 {
                match dec.decode(&tab) {
                    Ok(s) if s == 0 => {}
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            // 要么解码报错，要么终态/耗尽校验失败——不能静默还原错误数据
            if ok {
                assert!(
                    dec.state() != LOWER || dec.unconsumed() != 0,
                    "篡改后的流不应通过完整性校验"
                );
            }
        }
    }
}
