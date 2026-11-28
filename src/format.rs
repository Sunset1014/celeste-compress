//! 容器格式与 CRC32。
//!
//! # 布局
//!
//! ```text
//! 文件头（16 字节）：
//!   magic   "CLST"              4 字节
//!   version = 1                 1 字节
//!   block_log = 20              1 字节（块长 = 1 << block_log）
//!   flags                       2 字节（保留，须为 0）
//!   total_orig                  8 字节小端（原始总长）
//! 随后逐块：
//!   btype                       1 字节（0 = 原样存储，1 = rANS 压缩块）
//!   payload_len                 4 字节小端
//!   payload
//! ```
//!
//! 压缩块 payload 内含自身的 orig_len / CRC32，解压后逐块校验；
//! 不可压数据自动回落原样存储，保证输出永不大于输入（+封包开销）。

use crate::block;
use crate::lz;
use crate::Error;

/// 文件魔数。
pub const MAGIC: &[u8; 4] = b"CLST";
/// 当前版本。
pub const VERSION: u8 = 5;
/// 默认块长对数（1 MiB）。
pub const BLOCK_LOG: u8 = 20;
/// 文件头大小。
const HEADER: usize = 16;

// ---------------------------------------------------------------------------
// CRC32（IEEE 802.3，与 zlib 一致），编译期生成表，无运行时依赖。
// ---------------------------------------------------------------------------
const fn make_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = make_crc_table();

/// CRC32（IEEE，zlib 兼容）。
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = CRC_TABLE[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

// ---------------------------------------------------------------------------
// 压缩 / 解压
// ---------------------------------------------------------------------------

/// 压缩（level ∈ 1..=9）。
pub fn compress(input: &[u8], level: u8) -> Vec<u8> {
    let level = level.clamp(1, 12);
    let p = lz::level_params(level);
    let mut out = Vec::with_capacity(input.len() / 2 + 64);
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.push(BLOCK_LOG);
    out.extend_from_slice(&[0u8, 0u8]);
    out.extend_from_slice(&(input.len() as u64).to_le_bytes());
    if input.is_empty() {
        return out;
    }
    // 块独立 ⇒ 分块并行编码；少量块时退化为单线程路径
    let blocks: Vec<&[u8]> = input.chunks(1usize << BLOCK_LOG).collect();
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    // 块数少于核数时启用块内节并行，吃满多核
    let inner = blocks.len() < cores;
    let frames: Vec<Vec<u8>> = if blocks.len() > 1 && cores > 1 {
        let n_workers = cores.min(blocks.len());
        let per = blocks.len().div_ceil(n_workers);
        let mut frames: Vec<Vec<u8>> = (0..blocks.len()).map(|_| Vec::new()).collect();
        std::thread::scope(|s| {
            let mut handles = Vec::new();
            for (w, group) in blocks.chunks(per).enumerate() {
                let base = w * per;
                handles.push(s.spawn(move || -> Vec<(usize, Vec<u8>)> {
                    group
                        .iter()
                        .enumerate()
                        .map(|(k, chunk)| (base + k, encode_frame(chunk, &p, inner)))
                        .collect()
                }));
            }
            for h in handles {
                for (idx, f) in h.join().unwrap() {
                    frames[idx] = f;
                }
            }
        });
        frames
    } else {
        blocks.iter().map(|chunk| encode_frame(chunk, &p, inner)).collect()
    };
    for f in frames {
        out.extend_from_slice(&f);
    }
    out
}

/// 单块封包：压缩无益时回落原样存储（payload = [crc32][原始数据]）。
fn encode_frame(chunk: &[u8], p: &lz::Level, inner_parallel: bool) -> Vec<u8> {
    let packed = block::encode_block(chunk, p, inner_parallel);
    if packed.len() < chunk.len() + 4 {
        let mut f = Vec::with_capacity(packed.len() + 5);
        f.push(1u8);
        f.extend_from_slice(&(packed.len() as u32).to_le_bytes());
        f.extend_from_slice(&packed);
        f
    } else {
        let mut f = Vec::with_capacity(chunk.len() + 9);
        f.push(0u8);
        f.extend_from_slice(&((chunk.len() + 4) as u32).to_le_bytes());
        f.extend_from_slice(&crc32(chunk).to_le_bytes());
        f.extend_from_slice(chunk);
        f
    }
}

/// 解压并逐块校验（块间并行）。
pub fn decompress(data: &[u8]) -> Result<Vec<u8>, Error> {
    if data.len() < HEADER {
        return Err(Error::Truncated("容器头不完整"));
    }
    if &data[0..4] != MAGIC {
        return Err(Error::Corrupt("魔数不符"));
    }
    let version = data[4];
    if version != VERSION {
        return Err(Error::BadVersion { found: version });
    }
    let total_orig = u64::from_le_bytes(data[8..16].try_into().unwrap()) as usize;
    // 先线性扫描帧边界（帧 = [btype u8][plen u32][payload]）
    let mut pos = HEADER;
    let mut frames: Vec<&[u8]> = Vec::new();
    let mut produced = 0usize;
    while produced < total_orig {
        let frame_start = pos;
        if pos + 5 > data.len() {
            return Err(Error::Truncated("块描述符不完整"));
        }
        let btype = data[pos];
        let plen = u32::from_le_bytes(data[pos + 1..pos + 5].try_into().unwrap()) as usize;
        pos += 5;
        if pos + plen > data.len() {
            return Err(Error::Truncated("块 payload 被截断"));
        }
        let payload = &data[pos..pos + plen];
        pos += plen;
        match btype {
            0 => {
                if plen < 4 {
                    return Err(Error::Corrupt("原样块过短"));
                }
                produced += payload.len() - 4;
                frames.push(&data[frame_start..pos]);
            }
            1 => {
                // 压缩块的原长在 payload 头部（前 4 字节）
                if plen < 4 {
                    return Err(Error::Corrupt("压缩块过短"));
                }
                produced += u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
                frames.push(&data[frame_start..pos]);
            }
            _ => return Err(Error::Corrupt("未知块类型")),
        }
    }
    if produced != total_orig {
        return Err(Error::Corrupt("解出总长与容器声明不符"));
    }
    if pos != data.len() {
        return Err(Error::Corrupt("容器尾部存在多余字节"));
    }

    // 并行解码到预分配槽位
    let n_workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(frames.len().max(1));
    let mut chunks: Vec<Result<Vec<u8>, Error>> =
        (0..frames.len()).map(|_| Ok(Vec::new())).collect();
    if frames.len() > 1 && n_workers > 1 {
        let per = frames.len().div_ceil(n_workers);
        std::thread::scope(|s| {
            let mut handles = Vec::new();
            for (w, group) in frames.chunks(per).enumerate() {
                let base = w * per;
                handles.push(s.spawn(move || -> Vec<(usize, Result<Vec<u8>, Error>)> {
                    group
                        .iter()
                        .enumerate()
                        .map(|(k, frame)| (base + k, decode_frame(frame)))
                        .collect()
                }));
            }
            for h in handles {
                for (idx, r) in h.join().unwrap() {
                    chunks[idx] = r;
                }
            }
        });
    } else {
        for (k, frame) in frames.iter().enumerate() {
            chunks[k] = decode_frame(frame);
        }
    }
    let mut out = Vec::with_capacity(total_orig.min(1 << 30));
    for c in chunks {
        out.extend_from_slice(&c?);
    }
    Ok(out)
}

/// 解码单帧（[btype][plen][payload]：btype 0 原样 / 1 压缩，含 CRC 校验）。
fn decode_frame(frame: &[u8]) -> Result<Vec<u8>, Error> {
    let btype = frame[0];
    let payload = &frame[5..];
    match btype {
        0 => {
            let crc = u32::from_le_bytes(payload[0..4].try_into().unwrap());
            let raw = &payload[4..];
            if crc32(raw) != crc {
                return Err(Error::Corrupt("原样块 CRC 校验失败"));
            }
            Ok(raw.to_vec())
        }
        1 => block::decode_block(payload),
        _ => Err(Error::Corrupt("未知块类型")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_known_values() {
        assert_eq!(crc32(b""), 0x0000_0000);
        // zlib 目标值
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b"hello world"), 0x0D4A_1185);
    }

    #[test]
    fn roundtrip_basic() {
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            b"a".to_vec(),
            b"hello hello hello".to_vec(),
            vec![9u8; 300_000],
        ];
        for input in &cases {
            let packed = compress(input, 9);
            let out = decompress(&packed).unwrap();
            assert_eq!(&out, input);
        }
    }

    #[test]
    fn fallback_stays_small() {
        // 随机数据不应膨胀（每块开销 ≤ 5 + 4 字节 + 头 16 字节）
        let mut rng = 0x1234_5678u64;
        let mut input = Vec::with_capacity(2_000_000);
        for _ in 0..input.capacity() {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            input.push(rng as u8);
        }
        let packed = compress(&input, 9);
        assert!(
            packed.len() < input.len() + 64,
            "随机数据输出 {} 大于输入 {} + 开销",
            packed.len(),
            input.len()
        );
        assert_eq!(decompress(&packed).unwrap(), input);
    }

    #[test]
    fn container_corruption_rejected() {
        let input = vec![b'x'; 100_000];
        let packed = compress(&input, 5);
        assert!(decompress(&packed[..4]).is_err());
        assert!(decompress(&packed[..30]).is_err());
        let mut bad = packed.clone();
        bad[10] ^= 1; // 翻转 payload 内部
        assert!(decompress(&bad).is_err());
        let mut bad2 = packed.clone();
        bad2[4] = 9; // 坏版本
        assert!(matches!(
            decompress(&bad2),
            Err(Error::BadVersion { found: 9 })
        ));
    }
}
