//! 跨库基准测试（默认忽略，需显式运行）。
//!
//! ```bash
//! cargo test --release --test bench -- --ignored --nocapture
//! ```
//!
//! 语料目录：`<_downloads>/corpus`（相对项目根），可用环境变量
//! `CELESTE_BENCH_DIR` 覆盖。所有基线均为纯 Rust 实现：
//! flate2(miniz_oxide)=zlib、lz4_flex=lz4、brotli 官方 Rust 移植。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use brotli::enc::BrotliEncoderParams;
use celeste::compress as cel_compress;
use celeste::decompress as cel_decompress;
use flate2::read::{DeflateDecoder, DeflateEncoder};
use flate2::Compression;

fn human(n: f64) -> String {
    if n >= 1e9 {
        format!("{:.2}G", n / 1e9)
    } else if n >= 1e6 {
        format!("{:.1}M", n / 1e6)
    } else if n >= 1e3 {
        format!("{:.1}K", n / 1e3)
    } else {
        format!("{}B", n as u64)
    }
}

struct Row {
    algo: String,
    packed: usize,
    c_mbps: f64,
    d_mbps: f64,
}

fn bench(name: &str, data: &[u8], comp: impl Fn(&[u8]) -> Vec<u8>, decomp: impl Fn(&[u8]) -> Option<Vec<u8>>) -> Option<Row> {
    // 正确性校验（含预热）
    let packed = comp(data);
    let verified = match decomp(&packed) {
        Some(o) => o == data,
        None => false,
    };
    if !verified {
        eprintln!("  !! {name} 往返校验失败");
        return None;
    }
    let t = Instant::now();
    let pk = comp(data);
    let cs = data.len() as f64 / 1e6 / t.elapsed().as_secs_f64().max(1e-9);
    let t = Instant::now();
    let _ = decomp(&pk);
    let ds = data.len() as f64 / 1e6 / t.elapsed().as_secs_f64().max(1e-9);
    Some(Row {
        algo: name.to_string(),
        packed: pk.len(),
        c_mbps: cs,
        d_mbps: ds,
    })
}

fn zlib_level(data: &[u8], level: u8) -> Vec<u8> {
    let mut e = DeflateEncoder::new(data, Compression::new(level as u32));
    let mut out = Vec::with_capacity(data.len() / 2 + 256);
    if std::io::Read::read_to_end(&mut e, &mut out).is_err() {
        return Vec::new(); // 失败 → 空输出 → 校验必然失败并报告
    }
    out
}

fn zlib_decompress(data: &[u8]) -> Option<Vec<u8>> {
    let mut d = DeflateDecoder::new(data);
    let mut out = Vec::new();
    std::io::Read::read_to_end(&mut d, &mut out).ok()?;
    Some(out)
}

fn brotli_level(data: &[u8], q: u8) -> Vec<u8> {
    let mut params = BrotliEncoderParams::default();
    params.quality = q as i32;
    let mut out = Vec::with_capacity(data.len() / 2 + 256);
    let mut reader = std::io::Cursor::new(data);
    if brotli::BrotliCompress(&mut reader, &mut out, &params).is_err() {
        return Vec::new();
    }
    out
}

fn brotli_decompress(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    brotli::BrotliDecompress(&mut std::io::Cursor::new(data), &mut out).ok()?;
    Some(out)
}

fn collect_corpus(dir: &Path) -> Vec<(String, PathBuf)> {
    fn walk(dir: &Path, v: &mut Vec<(String, PathBuf)>) {
        let rd = match fs::read_dir(dir) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("  read_dir({}) 失败：{e}", dir.display());
                return;
            }
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, v);
            } else if p.is_file() {
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(ext.as_str(), "txt" | "log" | "json" | "bin") {
                    v.push((p.file_name().unwrap().to_string_lossy().to_string(), p));
                }
            }
        }
    }
    let mut v = Vec::new();
    walk(dir, &mut v);
    v.sort();
    v
}

#[test]
#[ignore]
fn cross_library_bench() {
    let dir = std::env::var("CELESTE_BENCH_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../_downloads/corpus"));
    let files = collect_corpus(&dir);
    eprintln!("语料目录：{} 存在={}，找到 {} 个文件", dir.display(), dir.exists(), files.len());
    assert!(!files.is_empty(), "语料目录为空：{}", dir.display());

    for (name, path) in &files {
        let data = fs::read(path).expect("读语料失败");
        let mut rows = Vec::new();

        for lvl in [1u8, 5, 9, 10, 12] {
            if let Some(r) = bench(
                &format!("celeste-l{lvl}"),
                &data,
                |d| cel_compress(d, lvl),
                |p| cel_decompress(p).ok(),
            ) {
                rows.push(r);
            }
        }
        for (lvl, tag) in [(1u8, "-1"), (6, "-6"), (9, "-9")] {
            if let Some(r) = bench(
                &format!("zlib{tag}"),
                &data,
                |d| zlib_level(d, lvl),
                zlib_decompress,
            ) {
                rows.push(r);
            }
        }
        if let Some(r) = bench("lz4", &data, lz4_flex::compress_prepend_size, |p| {
            lz4_flex::decompress_size_prepended(p).ok()
        }) {
            rows.push(r);
        }
        // brotli 高级别很慢，限制在较小文件
        let small = data.len() <= 12_000_000;
        for q in [5u8, 9, 11] {
            if q == 11 && !small {
                continue;
            }
            if let Some(r) = bench(
                &format!("brotli-{q}"),
                &data,
                |d| brotli_level(d, q),
                brotli_decompress,
            ) {
                rows.push(r);
            }
        }

        println!("\n=== {name}（{} 字节）===", human(data.len() as f64));
        println!(
            "{:<14} {:>10} {:>8} {:>10} {:>10}",
            "算法", "压缩后", "bpb", "压 MB/s", "解 MB/s"
        );
        for r in &rows {
            println!(
                "{:<14} {:>10} {:>8.3} {:>10.1} {:>10.1}",
                r.algo,
                human(r.packed as f64),
                r.packed as f64 * 8.0 / data.len().max(1) as f64,
                r.c_mbps,
                r.d_mbps
            );
        }
    }
}
