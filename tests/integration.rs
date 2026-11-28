//! 集成测试：全量往返、边界尺寸、多级别、确定性模糊。

use celeste::{compress, decompress};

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
}

/// 在原始数据上叠加结构（重复、周期、游程），覆盖解析器各分支。
fn structured(rng: &mut Rng, len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    while v.len() < len {
        match rng.next() % 5 {
            0 => {
                let run = (rng.next() % 4096) as usize + 1;
                let b = rng.next() as u8;
                v.extend(std::iter::repeat(b).take(run));
            }
            1 => {
                let pat_len = (rng.next() % 512) as usize + 2;
                let pat: Vec<u8> = (0..pat_len).map(|_| rng.next() as u8).collect();
                for _ in 0..(rng.next() % 64) + 1 {
                    v.extend_from_slice(&pat);
                }
            }
            2 => {
                let n = (rng.next() % 8192) as usize + 1;
                for k in 0..n {
                    v.push((k % 253) as u8);
                }
            }
            3 => {
                let n = (rng.next() % 16384) as usize + 1;
                for _ in 0..n {
                    v.push(rng.next() as u8);
                }
            }
            _ => {
                // 两段远距离重复
                let seg: Vec<u8> = (0..(rng.next() % 4096) + 16)
                    .map(|_| rng.next() as u8)
                    .collect();
                v.extend_from_slice(&seg);
                let gap = (rng.next() % 200_000) as usize;
                for _ in 0..gap {
                    v.push(rng.next() as u8);
                }
                v.extend_from_slice(&seg);
            }
        }
    }
    v.truncate(len);
    v
}

#[test]
fn all_sizes_0_to_1024() {
    let mut rng = Rng(0x51CE_1E5E);
    for size in 0..=1024usize {
        let input: Vec<u8> = (0..size).map(|_| rng.next() as u8).collect();
        let packed = compress(&input, 9);
        let out = decompress(&packed).expect("解压失败");
        assert_eq!(out.len(), input.len());
        assert!(out == input, "size={size} 往返不一致");
    }
}

#[test]
fn structured_multi_level() {
    let mut rng = Rng(0xABCDEF);
    for case in 0..30 {
        let len = 1 + (rng.next() as usize) % 400_000;
        let input = structured(&mut rng, len);
        // L10/L12（最优解析）较慢：仅在较小用例上全档覆盖
        let mut levels: Vec<u8> = vec![1, 2, 4, 6, 9];
        if len <= 100_000 {
            levels.extend([10, 12]);
        } else {
            levels.push(10);
        }
        for level in levels {
            let packed = compress(&input, level);
            let out = decompress(&packed)
                .unwrap_or_else(|e| panic!("用例 {case} 级别 {level} 解压失败：{e}"));
            assert_eq!(out, input, "用例 {case} 级别 {level} 内容不一致");
        }
    }
}

#[test]
fn boundary_patterns() {
    let cases: Vec<Vec<u8>> = vec![
        vec![],
        vec![0],
        vec![0, 1],
        vec![0, 0, 0, 0],
        vec![7u8; 1 << 20],                     // 恰一个整块
        vec![7u8; (1 << 20) + 1],               // 跨块边界
        vec![7u8; (1 << 20) - 1],
        (0..1_500_000u32).map(|i| i as u8).collect(), // 大周期
    ];
    for input in &cases {
        for level in [1u8, 9, 12] {
            let packed = compress(input, level);
            let out = decompress(&packed).expect("解压失败");
            assert_eq!(&out, input);
        }
    }
}

#[test]
fn deterministic_fuzz_roundtrip() {
    let mut rng = Rng(0xF00D);
    for case in 0..120 {
        let len = 1 + (rng.next() as usize) % 65_000;
        let input: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        let level = (rng.next() % 9 + 1) as u8;
        let packed = compress(&input, level);
        assert_eq!(
            decompress(&packed).expect("解压失败"),
            input,
            "用例 {case} 失败"
        );
    }
}

#[test]
fn corruption_never_panics() {
    let mut rng = Rng(0xDEAD);
    let mut input = Vec::new();
    for _ in 0..3000 {
        input.push(b'A' + (rng.next() % 8) as u8);
    }
    let head = input[..2000].to_vec();
    input.extend_from_slice(&head);
    let packed = compress(&input, 9);
    // 翻转 / 截断 / 拼接
    for k in 0..packed.len() {
        let mut bad = packed.clone();
        bad[k] ^= 0x80;
        let _ = decompress(&bad); // 只要求不 panic，返回 Err 或还原失败皆可
    }
    for k in [0, 1, 5, 15, 16, 17, 100, packed.len() / 2, packed.len() - 1] {
        let _ = decompress(&packed[..k]);
    }
    let mut doubled = packed.clone();
    doubled.extend_from_slice(&packed[..8]);
    assert!(decompress(&doubled).is_err(), "尾随垃圾应报错");
}

#[test]
fn empty_and_incompressible() {
    assert_eq!(decompress(&compress(&[], 9)).unwrap(), Vec::<u8>::new());
    let mut rng = Rng(1);
    let random: Vec<u8> = (0..50_000).map(|_| rng.next() as u8).collect();
    let packed = compress(&random, 9);
    // 随机数据走原样回落：总长有界
    assert!(packed.len() < random.len() + 64, "输出 {} 过度膨胀", packed.len());
    assert_eq!(decompress(&packed).unwrap(), random);
}
