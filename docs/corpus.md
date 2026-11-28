# Benchmark corpus

The 31-file mixed corpus used in the README evaluation (~110 MB total).
All files are treated strictly as data. Sources are public.

| File | Size | Source |
|---|---:|---|
| `rfc1951/2068/2616/2629/2818/3022/4271/4291/5321/7208/7209/7230-7235/7540/7541/793/863/9110/9111.txt` (22 files) | 15 KB – 503 KB | [RFC Editor](https://www.rfc-editor.org/) — plain-text RFCs, natural structured English |
| `words.txt` | 4.9 MB | [dwyl/english-words](https://github.com/dwyl/english-words) — one word per line |
| `pinyin_cn.txt` | 1.0 MB | [mozillazg/pinyin-data](https://github.com/mozillazg/pinyin-data) `pinyin.txt` — CJK + IPA diacritics |
| `tschars_cn.txt` | 105 KB | [BYVoid/OpenCC](https://github.com/BYVoid/OpenCC) `TSCharacters.txt` — traditional/simplified mapping |
| `code_js.txt` | 8.7 MB | Concatenation of ~6,000 `.js/.json/.ts/.md` files from a local npm installation, with `=== FILE: path ===` markers |
| `binary_node.bin` | 30 MB | First 30 MB of `node.exe` (Node.js binary) — executable binary |
| `struct_json.log` | 21.3 MB | 120,000 generated JSON log records (timestamped, nested objects, mixed CJK/ASCII, IP addresses, durations) — synthetic structured data |
| `rfc863.txt` | 1.2 KB | Tiny-file degenerate case |

## Degenerate cases exercised in tests (not in the table)

- all-same-byte blocks (up to 1 MiB), empty input, 1-byte input, uniform random data (incompressible — exercises raw-storage fallback).

## Reproduce

```bash
cargo test --release --test bench -- --ignored --nocapture
# or per-file via the CLI:
./target/release/celeste bench <files...> -l 12 --rounds 3
```

Timings are best-of-3 after one warm-up round; every configuration round-trip-verifies output before timing.
