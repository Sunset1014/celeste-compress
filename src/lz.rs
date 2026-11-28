//! LZ77 匹配查找与解析 —— Celeste 的前级引擎。
//!
//! 结构与 zlib 高级别一致：4 字节乘法散列定位桶、`head/prev` 双数组哈希链回溯、
//! `nice_len` 提前止步、惰性解析（比较 i 与 i+1 的匹配择优）。窗口为块内
//! （匹配距离不超过块长，默认 1 MiB），换取简单的块独立性。
//!
//! 不变式：每个位置恰被插入链表一次（循环体访问的位置在循环顶插入，
//! 被匹配跳过的位置在采纳匹配时补插），保证链严格递减、无环。

/// 最小匹配长度（4 字节散列所要求）。
pub const MIN_MATCH: usize = 4;

/// 一个 LZ token：先输出 `lit_run` 个字面量（起点 `lit_start`），
/// 再复制一个 `mlen` 字节、距离 `dist` 的匹配；`mlen == 0` 表示块尾无匹配。
#[derive(Debug, Clone, Copy)]
pub struct Token {
    pub lit_start: u32,
    pub lit_run: u32,
    pub mlen: u32,
    pub dist: u32,
}

/// 压缩级别参数（zlib 风格的权衡旋钮）。
#[derive(Debug, Clone, Copy)]
pub struct Level {
    /// 哈希链最深回溯的候选数。
    pub max_chain: u32,
    /// 达到此长度立即采纳（不再回溯、也不再惰性等待）。
    pub nice_len: usize,
    /// 是否启用惰性解析（i 与 i+1 择优）。
    pub lazy: bool,
    /// 是否启用最优解析（Viterbi DP，按熵代价决策）。
    pub optimal: bool,
    /// 最优解析迭代轮数（价格自举：第二轮用第一轮的统计重估价格）。
    pub opt_rounds: u8,
}

/// 级别 1..=12 → 参数（10..=12 为最优解析档）。
pub fn level_params(level: u8) -> Level {
    let (max_chain, nice_len, lazy, optimal, opt_rounds) = match level {
        1 => (2u32, 12usize, false, false, 0),
        2 => (8, 16, false, false, 0),
        3 => (16, 24, true, false, 0),
        4 => (32, 32, true, false, 0),
        5 => (64, 48, true, false, 0),
        6 => (128, 64, true, false, 0),
        7 => (256, 96, true, false, 0),
        8 => (512, 128, true, false, 0),
        9 => (1024, 192, true, false, 0),
        10 => (64, 96, false, true, 1),
        11 => (192, 128, false, true, 2),
        _ => (512, 160, false, true, 3),
    };
    Level {
        max_chain,
        nice_len,
        lazy,
        optimal,
        opt_rounds,
    }
}

/// 哈希链匹配查找器。
pub struct Finder {
    /// 散列桶 → 最近位置 + 1（0 = 空）。
    head: Vec<u32>,
    /// 位置 → 同散列的前一位置 + 1（0 = 无）。
    prev: Vec<u32>,
    hash_bits: u32,
}

impl Finder {
    pub fn new(input_len: usize) -> Self {
        let hash_bits = 17; // 128K 桶 / 1 MiB 块，平均链长 ~8
        Self {
            head: vec![0u32; 1usize << hash_bits],
            prev: vec![0u32; input_len],
            hash_bits,
        }
    }

    #[inline(always)]
    fn h4(&self, input: &[u8], pos: usize) -> usize {
        let v = u32::from_le_bytes([input[pos], input[pos + 1], input[pos + 2], input[pos + 3]]);
        ((v.wrapping_mul(0x9E37_79B1) >> (32 - self.hash_bits)) as usize)
            & ((1usize << self.hash_bits) - 1)
    }

    /// 把 pos 挂入链头。要求 pos + 4 ≤ input.len()，且 pos 未被插入过。
    #[inline(always)]
    pub fn insert(&mut self, input: &[u8], pos: usize) {
        debug_assert!(pos + MIN_MATCH <= input.len());
        let h = self.h4(input, pos);
        debug_assert!(
            self.head[h] != pos as u32 + 1,
            "位置 {pos} 被重复插入（链表会成环）"
        );
        self.prev[pos] = self.head[h];
        self.head[h] = pos as u32 + 1;
    }

    /// 在 pos 处搜索最佳匹配（不含 pos 自身）。
    /// 返回 `(len, dist)`，`len ≥ MIN_MATCH`、`1 ≤ dist ≤ pos`。
    /// 途中按已找到长度自适应收缩回溯深度（zlib good_length 思想）。
    pub fn find(&self, input: &[u8], pos: usize, p: &Level) -> Option<(usize, usize)> {
        let n = input.len();
        let max_len = n - pos;
        if max_len < MIN_MATCH {
            return None;
        }
        let mut best_len = MIN_MATCH - 1; // 3：找到更长者才算匹配
        let mut best: Option<(usize, usize)> = None;
        let mut cand = self.head[self.h4(input, pos)];
        let mut depth = p.max_chain;
        while cand != 0 && depth > 0 {
            depth -= 1;
            let c = cand as usize - 1;
            if c >= pos {
                break; // 链污染防护（正常情况下不可达）
            }
            // 预筛：先比"当前最佳长度"处的一个字节，再整体扩展
            if best_len < max_len && input[c + best_len] == input[pos + best_len] {
                let mut l = 0usize;
                while l < max_len && input[c + l] == input[pos + l] {
                    l += 1;
                }
                if l > best_len {
                    best_len = l;
                    best = Some((l, pos - c));
                    if l >= p.nice_len || l >= max_len {
                        break;
                    }
                    // 长匹配已足够好：收缩剩余回溯深度，换速度
                    if l >= 64 {
                        depth = depth.min(32);
                    } else if l >= 16 {
                        depth = depth.min(p.max_chain >> 1).max(32);
                    }
                }
            }
            cand = self.prev[c];
        }
        best
    }

/// 在 pos 处收集链上全部候选（供最优解析 DP 使用）。
pub fn collect_candidates(
    &self,
    input: &[u8],
    pos: usize,
    p: &Level,
    out: &mut Vec<(usize, usize)>,
) {
    let n = input.len();
    let max_len = n - pos;
    if max_len < MIN_MATCH {
        return;
    }
    let mut cand = self.head[self.h4(input, pos)];
    let mut depth = p.max_chain;
    let mut best_len = MIN_MATCH - 1;
    while cand != 0 && depth > 0 {
        depth -= 1;
        let c = cand as usize - 1;
        if c >= pos {
            break;
        }
        if best_len < max_len && input[c + best_len] == input[pos + best_len] {
            let mut l = 0usize;
            // 上限 nice_len：最优解析会访问每个位置，无界扩展在周期数据上退化为 O(n²)
            while l < max_len && l < p.nice_len && input[c + l] == input[pos + l] {
                l += 1;
            }
            if l >= MIN_MATCH {
                out.push((l, pos - c));
                if l > best_len {
                    best_len = l;
                }
                if l >= p.nice_len || l >= max_len {
                    break;
                }
            }
        }
        cand = self.prev[c];
    }
}

}

/// 解析输入为 token 序列（惰性解析）。
///
/// 约定：首个 token 的 `lit_run ≥ 1`（位置 0 不可能有匹配）；
/// 各 token 的 `lit_run + mlen` 之和等于 `input.len()`。
pub fn parse(input: &[u8], p: &Level, f: &mut Finder) -> Vec<Token> {
    let n = input.len();
    let mut tokens: Vec<Token> = Vec::new();
    if n == 0 {
        return tokens;
    }
    let mut lit_start = 0usize;
    let mut i = 0usize;
    // 挂起的候选匹配，位于 i - 1（惰性解析只挂起一步）
    let mut pend: Option<(usize, usize)> = None;
    // rep0 = 上一个显式匹配的距离（rep 匹配不改变它），供 rep0 候选竞争
    let mut rep0: usize = 0;

    while i < n {
        // 循环顶：先查后插（避免自命中）；每个被访问的位置恰好插入一次
        let m0 = if n - i >= MIN_MATCH {
            let r = f.find(input, i, p);
            f.insert(input, i);
            r
        } else {
            None
        };
        // rep0 候选：以 rep0 为距离的扩展匹配参与长度竞争（rep 码更便宜）
        let m = if rep0 > 0 && i >= rep0 && n - i >= MIN_MATCH {
            let mut l = 0usize;
            while i + l < n && input[i - rep0 + l] == input[i + l] {
                l += 1;
            }
            match (m0, l >= MIN_MATCH) {
                // 平局也优先 rep（rep 码显著更便宜）
                (Some((a, _d)), true) if l >= a => Some((l, rep0)),
                (Some((a, d)), _) => Some((a, d)),
                (None, true) => Some((l, rep0)),
                (None, false) => None,
            }
        } else {
            m0
        };

        if let Some((pend_len, pend_dist)) = pend {
            let p0 = i - 1; // 挂起匹配位置
            match m {
                Some((l, d)) if l > pend_len => {
                    // i 处更优：p0 降级为字面量（并入当前字面量串），挂起换到 i
                    pend = Some((l, d));
                    i += 1;
                }
                _ => {
                    // 采纳 p0 处匹配
                    tokens.push(Token {
                        lit_start: lit_start as u32,
                        lit_run: (p0 - lit_start) as u32,
                        mlen: pend_len as u32,
                        dist: pend_dist as u32,
                    });
                    if pend_dist != rep0 {
                        rep0 = pend_dist;
                    }
                    // 补插匹配内部未访问的位置（p0、p0+1=i 已插过）
                    let end = p0 + pend_len;
                    for j in (i + 1)..end {
                        if j + MIN_MATCH <= n {
                            f.insert(input, j);
                        }
                    }
                    i = end;
                    lit_start = i;
                    pend = None;
                }
            }
        } else if let Some((l, d)) = m {
            if !p.lazy || l >= p.nice_len || i + l >= n {
                // 贪婪采纳
                tokens.push(Token {
                    lit_start: lit_start as u32,
                    lit_run: (i - lit_start) as u32,
                    mlen: l as u32,
                    dist: d as u32,
                });
                if d != rep0 {
                    rep0 = d;
                }
                let end = i + l;
                for j in (i + 1)..end {
                    if j + MIN_MATCH <= n {
                        f.insert(input, j);
                    }
                }
                i = end;
                lit_start = i;
            } else {
                pend = Some((l, d));
                i += 1;
            }
        } else {
            i += 1; // 纯字面量
        }
    }

    if let Some((pend_len, pend_dist)) = pend {
        let p0 = i - 1;
        tokens.push(Token {
            lit_start: lit_start as u32,
            lit_run: (p0 - lit_start) as u32,
            mlen: pend_len as u32,
            dist: pend_dist as u32,
        });
        lit_start = p0 + pend_len;
    }
    if lit_start < n {
        tokens.push(Token {
            lit_start: lit_start as u32,
            lit_run: (n - lit_start) as u32,
            mlen: 0,
            dist: 0,
        });
    }

    debug_assert_eq!(
        tokens
            .iter()
            .map(|t| t.lit_run as usize + t.mlen as usize)
            .sum::<usize>(),
        n,
        "token 覆盖长度应等于输入长度"
    );
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// 校验 token 序列确实重构出输入（解析层自检）。
    fn tokens_reconstruct(input: &[u8], tokens: &[Token]) {
        let mut out = Vec::with_capacity(input.len());
        for t in tokens {
            let s = t.lit_start as usize;
            let r = t.lit_run as usize;
            assert_eq!(&out.len(), &s, "lit_start 应与当前输出长度一致");
            out.extend_from_slice(&input[s..s + r]);
            if t.mlen > 0 {
                let d = t.dist as usize;
                let l = t.mlen as usize;
                assert!(d <= out.len(), "距离不得超出已有输出");
                for _ in 0..l {
                    let b = out[out.len() - d];
                    out.push(b);
                }
            }
        }
        assert_eq!(out, input);
    }

    #[test]
    fn parse_repetitive() {
        let input = vec![b'a'; 10_000];
        let mut f = Finder::new(input.len());
        let tokens = parse(&input, &level_params(9), &mut f);
        tokens_reconstruct(&input, &tokens);
        // 高重复数据 token 数应很少
        assert!(tokens.len() < 20, "tokens = {}", tokens.len());
    }

    #[test]
    fn parse_periodic() {
        let mut input = Vec::new();
        for i in 0..5000u32 {
            input.push((i % 251) as u8);
        }
        let mut f = Finder::new(input.len());
        let tokens = parse(&input, &level_params(7), &mut f);
        tokens_reconstruct(&input, &tokens);
    }

    #[test]
    fn parse_random() {
        let mut rng = Rng(42);
        let input: Vec<u8> = (0..50_000).map(|_| rng.next() as u8).collect();
        let mut f = Finder::new(input.len());
        let tokens = parse(&input, &level_params(9), &mut f);
        tokens_reconstruct(&input, &tokens);
        // 随机数据几乎全字面量
        assert!(tokens.iter().all(|t| t.mlen == 0 || t.dist as usize > t.mlen as usize));
    }

    #[test]
    fn parse_mixed() {
        // 随机块 + 重复块交错，覆盖惰性分支
        let mut rng = Rng(7);
        let mut input = Vec::new();
        for _ in 0..200 {
            for _ in 0..64 {
                input.push(rng.next() as u8);
            }
            let pat: Vec<u8> = (0..32).map(|_| rng.next() as u8).collect();
            for _ in 0..8 {
                input.extend_from_slice(&pat);
            }
        }
        for lvl in 1..=9u8 {
            let mut f = Finder::new(input.len());
            let tokens = parse(&input, &level_params(lvl), &mut f);
            tokens_reconstruct(&input, &tokens);
        }
    }

    #[test]
    fn parse_tiny() {
        for size in 0..12usize {
            let input: Vec<u8> = (0..size).map(|k| (k * 7 + 3) as u8).collect();
            let mut f = Finder::new(input.len());
            let tokens = parse(&input, &level_params(9), &mut f);
            tokens_reconstruct(&input, &tokens);
        }
    }

    #[test]
    fn parse_all_same_match_at_zero_distance_bounds() {
        let input = vec![5u8; 100];
        let mut f = Finder::new(input.len());
        let tokens = parse(&input, &level_params(1), &mut f);
        tokens_reconstruct(&input, &tokens);
    }
}

// ---------------------------------------------------------------------------
// 最优解析（Viterbi DP）：以贪婪解析得到的模型价格为代价，
// 对每个位置在 {字面量步进, rep0 匹配, 链候选匹配} 之间做全局最优决策。
// 近似：litrun 代价忽略（其价格小且变化平缓）；仅跟踪 rep0。
// ---------------------------------------------------------------------------

/// DP 用的熵价格表（单位：bit）。
pub struct Prices {
    /// [ctx][byte] 字面量价格（f=0 视作 16 bit 上限）。
    pub lit: Vec<Vec<f32>>,
    /// [mlen 码] 匹配长度码价格。
    pub ml_code: Vec<f32>,
    /// [dist 码] 距离码价格（含 rep0..2）。
    pub ds_code: Vec<f32>,
    /// [litrun 码] litrun 码价格。
    pub lr_code: Vec<f32>,
    /// litrun 码的平均价格（DP 中作为每个匹配的 token 固定开销近似）。
    pub lr_mean: f32,
}

impl Prices {
    pub fn from_models(lit_f: &[Vec<u32>], ml_f: &[u32], ds_f: &[u32], lr_f: &[u32]) -> Self {
        fn price(f: &u32) -> f32 {
            if *f == 0 {
                16.0
            } else {
                -(((*f as f64) / (crate::rans::M as f64)).log2()) as f32
            }
        }
        // litrun 均价：均值 = Σ f_c × (-log2(f_c/M)) / Σ f_c
        let mut total = 0u64;
        let mut acc = 0f64;
        for &f in lr_f.iter() {
            if f > 0 {
                total += f as u64;
                acc += f as f64 * (-( (f as f64 / crate::rans::M as f64).log2() ));
            }
        }
        let lr_mean = if total > 0 { (acc / total as f64) as f32 } else { 0.0 };
        Prices {
            lit: lit_f.iter().map(|row| row.iter().map(price).collect()).collect(),
            ml_code: ml_f.iter().map(price).collect(),
            ds_code: ds_f.iter().map(price).collect(),
            lr_code: lr_f.iter().map(price).collect(),
            lr_mean,
        }
    }
}

#[inline]
fn price_len(ll: usize, pr: &Prices) -> f32 {
    let (c, _, nb) = crate::block::code_value((ll - MIN_MATCH) as u32, 20);
    pr.ml_code[c as usize] + nb as f32
}

#[inline]
fn price_dist(d: usize, reps: [u32; 3], pr: &Prices) -> f32 {
    for k in 0..3 {
        if reps[k] > 0 && d == reps[k] as usize {
            return pr.ds_code[k];
        }
    }
    let v = (d - 1) as u32;
    let (c, _, nb) = crate::block::code_value(v, 24);
    pr.ds_code[(c + 3) as usize] + nb as f32
}

/// 最优解析。返回 (token 序列, 总代价 bits)——供多轮迭代择优。
pub fn opt_parse(input: &[u8], p: &Level, pr: &Prices) -> (Vec<Token>, f32) {
    let n = input.len();
    if n == 0 {
        return (Vec::new(), 0.0);
    }
    const INF: f32 = 1e30;
    let mut cost = vec![INF; n + 1];
    let mut prev = vec![0u32; n + 1];
    let mut mlen = vec![0u32; n + 1]; // 0 = 字面量步进；≥ MIN_MATCH = 匹配
    let mut mdist = vec![0u32; n + 1];
    let mut rep0 = vec![0u32; n + 1];
    let mut rep1 = vec![0u32; n + 1];
    let mut rep2 = vec![0u32; n + 1];
    let mut tokens = Vec::new();
    cost[0] = 0.0;
    let mut finder = Finder::new(n);
    let mut cand: Vec<(usize, usize)> = Vec::with_capacity(64);

    for i in 0..n {
        let ci = cost[i];
        if ci >= INF {
            continue; // 不可达（理论上不会发生：字面量路径恒可达）
        }
        let r0 = rep0[i] as usize;
        let reps_i = [rep0[i], rep1[i], rep2[i]];
        // 先收集候选（链只含 < i 的位置），再插入 i
        cand.clear();
        if i + MIN_MATCH <= n {
            // rep 候选：r0 最便宜、r1/r2 次之（与编码端 rep 码规则一致）
            for k in 0..3 {
                let rk = reps_i[k] as usize;
                if rk > 0 && rk <= i && (k == 0 || rk != r0) {
                    let mut l = 0usize;
                    while i + l < n && l < p.nice_len && input[i - rk + l] == input[i + l] {
                        l += 1;
                    }
                    if l >= MIN_MATCH {
                        cand.push((l, rk));
                    }
                }
            }
            finder.collect_candidates(input, i, p, &mut cand);
            finder.insert(input, i);
        }
        // 字面量步进
        let ctx = if i == 0 { 0 } else { (input[i - 1] >> 4) as usize };
        let lp = ci + pr.lit[ctx][input[i] as usize];
        if lp < cost[i + 1] {
            cost[i + 1] = lp;
            prev[i + 1] = i as u32;
            mlen[i + 1] = 0;
            rep0[i + 1] = rep0[i];
            rep1[i + 1] = rep1[i];
            rep2[i + 1] = rep2[i];
        }
        // 匹配松弛：每个候选的长度 4..=min(l,48) 与全长
        for &(l, d) in &cand {
            let base = pr.lr_mean + price_dist(d, reps_i, pr);
            let top = if l <= 48 { l } else { 48 };
            // rep 匹配不改变 rep 队列；显式距离前移（与编码端规则一致）
            let (nr0, nr1, nr2) = if reps_i.iter().any(|&r| r as usize == d) {
                (rep0[i], rep1[i], rep2[i])
            } else {
                (d as u32, rep0[i], rep1[i])
            };
            for ll in MIN_MATCH..=top {
                let price = ci + base + price_len(ll, pr);
                if price < cost[i + ll] {
                    cost[i + ll] = price;
                    prev[i + ll] = i as u32;
                    mlen[i + ll] = ll as u32;
                    mdist[i + ll] = d as u32;
                    rep0[i + ll] = nr0;
                    rep1[i + ll] = nr1;
                    rep2[i + ll] = nr2;
                }
            }
            if l > 48 {
                let price = ci + base + price_len(l, pr);
                if price < cost[i + l] {
                    cost[i + l] = price;
                    prev[i + l] = i as u32;
                    mlen[i + l] = l as u32;
                    mdist[i + l] = d as u32;
                    rep0[i + l] = nr0;
                    rep1[i + l] = nr1;
                    rep2[i + l] = nr2;
                }
            }
        }
    }

    // 回溯构建 token
    if cost[n] >= INF {
        // 理论不可达；保底全字面量
        return (
            vec![Token {
                lit_start: 0,
                lit_run: n as u32,
                mlen: 0,
                dist: 0,
            }],
            INF,
        );
    }
    let mut steps: Vec<(u32, u32)> = Vec::new();
    let mut pos = n;
    while pos > 0 {
        steps.push((mlen[pos], mdist[pos]));
        pos = prev[pos] as usize;
    }
    steps.reverse();
    let mut lit_start = 0usize;
    let mut i = 0usize;
    for &(l, d) in &steps {
        if l == 0 {
            i += 1;
        } else {
            tokens.push(Token {
                lit_start: lit_start as u32,
                lit_run: (i - lit_start) as u32,
                mlen: l,
                dist: d,
            });
            i += l as usize;
            lit_start = i;
        }
    }
    if lit_start < n {
        tokens.push(Token {
            lit_start: lit_start as u32,
            lit_run: (n - lit_start) as u32,
            mlen: 0,
            dist: 0,
        });
    }
    (tokens, cost[n])
}
