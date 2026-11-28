//! Celeste 命令行工具。
//!
//! ```text
//! celeste c <输入> [输出] [-l 级别]   压缩（默认输出 = 输入 + .clst）
//! celeste d <输入> [输出]             解压（默认剥离 .clst 后缀）
//! celeste bench <文件...> [-l 级别]   基准（仅本引擎；跨库对比见 tests/bench.rs）
//! celeste selftest                    快速自检（往返 + 抗损坏）
//! ```

use std::fs;
use std::io::Write;
use std::time::Instant;

use celeste::{compress, decompress};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        print_usage();
        std::process::exit(2);
    }
    let code = match args[0].as_str() {
        "c" => cmd_compress(&args[1..]),
        "d" => cmd_decompress(&args[1..]),
        "bench" => cmd_bench(&args[1..]),
        "selftest" => cmd_selftest(),
        _ => {
            eprintln!("未知命令：{}", args[0]);
            print_usage();
            2
        }
    };
    std::process::exit(code);
}

fn print_usage() {
    eprintln!(
        "用法：\n  celeste c <输入> [输出] [-l 级别]\n  celeste d <输入> [输出]\n  celeste bench <文件...> [-l 级别] [--rounds N]\n  celeste selftest"
    );
}

fn parse_flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

fn human(n: f64) -> String {
    if n >= 1e9 {
        format!("{:.2} GB", n / 1e9)
    } else if n >= 1e6 {
        format!("{:.2} MB", n / 1e6)
    } else if n >= 1e3 {
        format!("{:.2} KB", n / 1e3)
    } else {
        format!("{} B", n as u64)
    }
}

fn cmd_compress(args: &[String]) -> i32 {
    let mut level = 7u8;
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-l" => {
                level = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(7);
                i += 2;
            }
            _ => {
                pos.push(args[i].clone());
                i += 1;
            }
        }
    }
    if pos.is_empty() {
        eprintln!("缺少输入文件");
        return 2;
    }
    let input = match fs::read(&pos[0]) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("读取 {} 失败：{e}", pos[0]);
            return 1;
        }
    };
    let out_path = pos
        .get(1)
        .cloned()
        .unwrap_or_else(|| format!("{}.clst", pos[0]));
    let t = Instant::now();
    let packed = compress(&input, level);
    let dt = t.elapsed();
    if let Err(e) = fs::File::create(&out_path).and_then(|mut f| f.write_all(&packed)) {
        eprintln!("写 {out_path} 失败：{e}");
        return 1;
    }
    let secs = dt.as_secs_f64().max(1e-9);
    println!(
        "{} → {}（{} → {}，{:.3} bpb，压缩 {:.1} MB/s，耗时 {:.2}s，级别 {level}）",
        pos[0],
        out_path,
        human(input.len() as f64),
        human(packed.len() as f64),
        packed.len() as f64 * 8.0 / input.len().max(1) as f64,
        input.len() as f64 / 1e6 / secs,
        secs
    );
    0
}

fn cmd_decompress(args: &[String]) -> i32 {
    let files: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    if files.is_empty() {
        eprintln!("缺少输入文件");
        return 2;
    }
    let input = match fs::read(files[0]) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("读取 {} 失败：{e}", files[0]);
            return 1;
        }
    };
    let t = Instant::now();
    let out = match decompress(&input) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("解压失败：{e}");
            return 1;
        }
    };
    let dt = t.elapsed();
    let out_path = match files.get(1) {
        Some(p) => (*p).clone(),
        None => files[0]
            .strip_suffix(".clst")
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("{}.out", files[0])),
    };
    if let Err(e) = fs::File::create(&out_path).and_then(|mut f| f.write_all(&out)) {
        eprintln!("写 {out_path} 失败：{e}");
        return 1;
    }
    let secs = dt.as_secs_f64().max(1e-9);
    println!(
        "{} → {}（{} → {}，解压 {:.1} MB/s，耗时 {:.2}s）",
        files[0],
        out_path,
        human(input.len() as f64),
        human(out.len() as f64),
        out.len() as f64 / 1e6 / secs,
        secs
    );
    0
}

fn cmd_bench(args: &[String]) -> i32 {
    let mut level = 9u8;
    let rounds = parse_flag(args, "--rounds")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(3);
    let mut files = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-l" => {
                level = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(9);
                i += 2;
            }
            "--rounds" => i += 2,
            _ => {
                files.push(args[i].clone());
                i += 1;
            }
        }
    }
    if files.is_empty() {
        eprintln!("缺少基准文件");
        return 2;
    }
    println!(
        "{:<44} {:>12} {:>8} {:>10} {:>10}",
        "文件", "大小", "bpb", "压 MB/s", "解 MB/s"
    );
    for f in &files {
        let data = match fs::read(f) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("跳过 {f}：{e}");
                continue;
            }
        };
        // 预热 1 轮 + 校验
        let packed = compress(&data, level);
        if match decompress(&packed) {
            Ok(o) => o != data,
            Err(_) => true,
        } {
            eprintln!("错误：{f} 往返校验失败！");
            return 1;
        }
        let (mut cs, mut ds) = (f64::INFINITY, f64::INFINITY);
        let mut best_len = packed.len();
        for _ in 0..rounds {
            let t = Instant::now();
            let pk = compress(&data, level);
            cs = cs.min(data.len() as f64 / 1e6 / t.elapsed().as_secs_f64().max(1e-9));
            best_len = best_len.min(pk.len());
            let t = Instant::now();
            let _ = decompress(&pk);
            ds = ds.min(data.len() as f64 / 1e6 / t.elapsed().as_secs_f64().max(1e-9));
        }
        println!(
            "{:<44} {:>12} {:>8.3} {:>10.1} {:>10.1}",
            f,
            human(data.len() as f64),
            best_len as f64 * 8.0 / data.len().max(1) as f64,
            cs,
            ds
        );
    }
    0
}

fn cmd_selftest() -> i32 {
    let mut failures = 0;
    let cases: Vec<Vec<u8>> = vec![
        vec![],
        vec![0u8],
        vec![255u8; 1],
        b"hello".to_vec(),
        b"aaaaaaaaaaaaaaaaaaaaaaaa".to_vec(),
        (0..100_000u32).map(|i| (i % 251) as u8).collect(),
        {
            let mut rng = 0xC0FFEEu64;
            (0..300_000)
                .map(|_| {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    rng as u8
                })
                .collect()
        },
        {
            let mut v = Vec::new();
            let pat: Vec<u8> = (0..1024).map(|i| (i * 31 + 7) as u8).collect();
            for _ in 0..600 {
                v.extend_from_slice(&pat);
            }
            v
        },
    ];
    for (k, input) in cases.iter().enumerate() {
        for level in [1u8, 5, 9, 12] {
            let packed = compress(input, level);
            match decompress(&packed) {
                Ok(out) if out == *input => {}
                Ok(_) => {
                    eprintln!("用例 {k} 级别 {level}：内容不一致！");
                    failures += 1;
                }
                Err(e) => {
                    eprintln!("用例 {k} 级别 {level}：解压失败 {e}");
                    failures += 1;
                }
            }
        }
    }
    // 抗损坏冒烟：翻转每个字节都不应 panic
    let input = vec![b'z'; 50_000];
    let packed = compress(&input, 5);
    for k in (0..packed.len()).step_by(13) {
        let mut bad = packed.clone();
        bad[k] = bad[k].rotate_left(3);
        let _ = decompress(&bad);
    }
    if failures == 0 {
        println!("selftest 通过：{} 个用例 × 3 级别 + 损坏冒烟", cases.len());
        0
    } else {
        eprintln!("selftest 失败：{failures} 项");
        1
    }
}
