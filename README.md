<div align="center">

# Celeste

**A modern lossless compressor in pure Rust — LZ77 hash-chain matching, optimal parsing, and a hand-rolled 16-bit rANS entropy coder. Zero dependencies.**

English · [简体中文](README_Chinese.md)

*Written like a paper, built like a library: full design derivations, evaluation with negative results, and a reproducible benchmark harness.*

</div>

---

## Abstract

**Celeste** is an experimental lossless compression engine that re-derives the modern LZ + entropy-coding pipeline from first principles in ~3,400 lines of dependency-free Rust. It pairs a zlib-style LZ77 matcher (multiply-shift hashing, hash chains, lazy parsing) with an **asymmetric numeral systems (rANS)** entropy coder of our own construction — 16-bit I/O, 16-bit probability precision, a u32 state whose admissible interval *exactly* fills `[2¹⁶, 2³²)` — and an **optimal parser**: a Viterbi dynamic program that chooses, per position, between literals and matches priced by a bootstrapped statistical model. Frequency tables are quantized, sparsified, and compressed *by the coder itself*; the container adds parallel block processing and per-block CRC32 with automatic raw-storage fallback.

On a mixed 31-file corpus, Celeste L12 produces **smaller output than `zlib -9` on 22/31 files** and beats `brotli -9` on 8/31 — including structured corpora where it wins decisively (JSON logs **0.789 vs 0.916/0.884** bpb, decompressing at up to **1.6 GB/s**). All components are published techniques (Duda 2014; Giesen 2014; Collet 2016); the contribution is a complete, tested, mathematically documented integration, with every design decision — including the ones experiments **rejected** — recorded in the source.

> **Novelty statement.** This is an engineering artifact, not a research contribution. It is written to be *read*: the derivations below are the actual proofs the implementation relies on.

---

## 1. Introduction

zlib set the template for practical lossless compression: LZ77 matching with hash chains, Huffman entropy coding, 32 KiB windows, and a format simple enough to survive thirty years of deployment. The state of the art has since moved — LZMA popularized optimal parsing, Brotli added context modeling and a trained dictionary, and Zstandard replaced Huffman with table-based ANS coding — but the *combination* of these ideas remains scattered across large C/C++ codebases.

Celeste is a from-scratch reconstruction of that pipeline under one constraint: **every mechanism must be derivable and verifiable from the text that ships with it.** The result is a small, readable engine whose compression ratio exceeds `zlib -9` almost everywhere and reaches `brotli -9` territory on structured data, at speeds from ~1 MB/s (L12, "maximum ratio") to ~500 MB/s (L1).

### 1.1 Contributions

- A **16-bit-precision rANS coder** with a self-contained proof of encoder/decoder renormalization equivalence (§3), verified against Fabian Giesen's reference derivation.
- An **optimal parser with price bootstrapping** (§4.2): greedy statistics → Viterbi DP → re-estimated statistics → second DP, with **exact candidate selection** — all candidates are fully encoded and the smallest payload wins, guaranteeing L11/L12 are *never* worse than the greedy parse.
- **Self-compressing sparse frequency tables** (§5.4): table headers are quantized to sparse symbol/value pairs and compressed by the block's own rANS coder, cutting small-file header overhead by 2–4%.
- **A negative-results section** (§7.4): entropy sectioning at 64/256 KiB granularity and 3-byte matches were implemented, measured, and rejected — with the numbers.

---

## 2. Overview

```text
                    input
                      │
        ┌─────────────▼─────────────┐
        │  LZ77 match finder        │  4-byte multiply-shift hash → hash chains
        │  lazy parsing (zlib-style)│  rep0 competition, nice_len cutoff
        └─────────────┬─────────────┘
                      │ token stream  = lit-runs + matches(len, dist)
        ┌─────────────▼─────────────┐
        │  optimal parser (L10+)    │  Viterbi DP over {literal, rep0..2, chain candidates}
        │  exact candidate pick     │  every candidate fully encoded; smallest payload wins
        └─────────────┬─────────────┘
                      │
        ┌─────────────▼──────────────────────────────────────────┐
        │ entropy coding (per 1 MiB block, per section)          │
        │  · literals   : order-0 / order-1(16 ctx) adaptive rANS│
        │  · litrun/len : zstd-style variable codes → rANS       │
        │  · dist       : 3 repeat offsets + geometric codes     │
        │  · ext bits   : contiguous bit packing (≤1 bit waste)  │
        │  · freq tables: u16 sparse pairs → self-compressed     │
        └─────────────┬──────────────────────────────────────────┘
                      │
        ┌─────────────▼─────────────┐
        │ container                 │  1 MiB blocks · parallel encode/decode
        │  per-block CRC32 (IEEE)   │  raw-storage fallback for incompressible data
        └───────────────────────────┘
```

---

## 3. The rANS Entropy Coder

rANS interprets the coder state `x` as an exact arithmetic encoding of the symbol stream: appending a symbol applies the injection `C`, popping applies its inverse `D`. Unlike bit-wise arithmetic coding, renormalization moves **whole I/O words backwards**, so the encoder must run in the *reverse* of decode order — a stack, not a stream.

### 3.1 Parameters and the state invariant

We use probability total `M = 2¹⁶` (16-bit precision), I/O radix `b = 2¹⁶` (16-bit words), and a u32 state maintained in the invariant

```text
L ≤ x < L·b        where L = M = 2¹⁶      i.e.  x ∈ [2¹⁶, 2³²)  — exactly u32
```

The encode step for symbol `s` with frequency `f` and cumulative frequency `c`:

```text
x' = ⌊x / f⌋·M + (x mod f) + c
```

**Upper bound.** The encoder first renormalizes with threshold `L·f`: while `x ≥ L·f`, emit the low 16-bit word and shift (`x >>= 16`). Afterwards `x < L·f`, so `⌊x/f⌋ ≤ L − 1` and `x' ≤ (L−1)·M + (M−1) = L·M − 1 = 2³² − 1` — the step *exactly* fills the u32 range without overflow.

**Lower bound.** After renormalization `x ≥ L·f/b = f` (one push: `x' ≥ (L·f)>>16 = f`; no push: `x ≥ L ≥ f` since `f ≤ M`). Hence `x' ≥ ⌊x/f⌋·M ≥ M = L`, and the invariant is preserved.

### 3.2 Renormalization is an exact inverse

The decoder pulls while `x < L` (`x = x·b + word`). The two thresholds act on *different* state values (encoder: pre-step; decoder: post-step), yet the invariant `x ∈ [L, L·b)` forces their word counts to agree exactly — the proof reduces to showing every intermediate reconstruction step stays below `L`, which follows directly from `x < L·b`. The full derivation ships as module documentation in [`src/rans.rs`](src/rans.rs) and was cross-checked against Fabian Giesen's reference implementation before the first commit.

Two consequences we rely on:

- **Exact inversion**: decoding the whole stream returns the state to its initial value `L` with *zero* bytes unconsumed. Both facts are checked on every decode and double as corruption detectors (§8).
- **Zero-cost saturated symbols**: a symbol with `f = M` leaves the state untouched (`x' = x`), so runs of a single byte cost *zero* bits. A 4,096-byte block of one repeated byte compresses to **30 bytes** total.

### 3.3 Engineering details

- **Reciprocal division.** The hot encode path replaces `x / f` with the fixed-point reciprocal trick from `ryg_rans` (Alverson): `q = mulhi(x, rcp_f) >> s`, with the `f = 1` special case folded into a bias so that the algebraic identity `x' = x + bias + q·(M − f)` matches the exact formula bit-for-bit.
- **16-bit probability precision** doubles the modeling granularity of byte-oriented rANS (8-bit) and pays for itself on skewed distributions.
- **Integrity checks** beyond CRC: terminal state `x = L`, byte-exact exhaustion, per-section extra-bit exhaustion.

---

## 4. Match Finding and Optimal Parsing

### 4.1 Hash chains and lazy parsing

4-byte multiply-shift hashing (`v·0x9E3779B1 >> shift`) indexes a `head/prev` pair of arrays forming per-hash chains — zlib's structure at a 1 MiB intra-block window. Lazy parsing (compare the match at *i* against the one at *i+1*), `nice_len` cutoffs, and zlib-style depth shrinkage once a long match is found keep the search fast in practice. A **rep0 candidate** — the previous match's distance re-extended at the current position — competes with hash candidates on equal terms, winning ties because rep codes are cheaper.

### 4.2 Optimal parsing as dynamic programming

Levels 10–12 replace heuristics with a **Viterbi DP** over positions:

```text
cost[i+1] = min over transitions from i of (cost[i] + price(transition))
transitions:  literal byte (order-1 price),  rep0/1/2 match,  hash-chain candidates
price = -log₂(f/M) of the code + raw extension bits
```

Prices come from a statistical model built on the **greedy** parse (round 0); round 1 re-runs the DP on prices re-estimated from round-0 tokens. Approximations — litrun priced at its code-weighted mean, rep tracking refined over two iterations — are documented in the source.

### 4.3 Exact candidate selection

Estimated prices are a proxy: a parse with lower *estimated* cost can code *larger* after model re-fitting. So L11/L12 do something stronger — **every candidate parse is fully encoded** (tables, streams, framing) and the smallest payload wins. This converts a modeling subtlety into a hard guarantee:

> **Proposition.** On any input, L12 output ≤ greedy-parse output, by construction.

Measured effect: `words.txt` 2.120 → 2.114 bpb; several ±0.3% estimation wobbles eliminated. Cost: L12 performs up to 3 full encodes (partially hidden by intra-block parallelism, §6).

---

## 5. Token Stream and Statistical Modeling

### 5.1 Variable-length codes

Values (literal-run length, match length, distance) use a zstd-style split: a *direct range* coded as one rANS symbol, then a `⌊log₂⌋`-bucketed code with raw extension bits. Coverage is contiguous and injective by construction (`base = direct + 2ⁿᵇ − 1`).

### 5.2 Repeat offsets

Distance codes 0–2 alias the three most recent explicit distances (rep0..2), updated only by explicit matches — the zstd rule. rep1/rep2 usage is decided by the DP for L10+ and by the token mapper otherwise.

### 5.3 Order-0 / order-1 literals, chosen per section

Literals are decoded in **forward run order with a prefix context** (high nibble of the previous byte, 16 contexts). The trick that makes order-1 work with a backwards-pulling rANS: the encoder pushes literals in *reverse* run order, so the decoder pops `lit₀` first and the prefix chain is always materialized. Per block (or section), the coder *estimates* the total bit cost of order-0 vs order-1 modeling **including table payload** and emits a 1-byte model flag — small blocks automatically fall back to order-0.

### 5.4 Self-compressing sparse frequency tables

Each frequency row is serialized sparsely (symbol/value pairs) or densely, whichever is smaller, quantized to u16 (`f = M` saturates to `M−1`; the decoder re-normalizes, so both sides agree bit-exactly). All rows of a section are concatenated into one byte stream and compressed by the section's own rANS coder — the table header's header too (u8-quantized sparse pairs). Pure recursion with no chicken-and-egg: the byte-frequency table travels in 2 bytes when degenerate.

### 5.5 Bit-packed extension bits

Extension bits (up to 20 per field) are packed **contiguously** into a forward bitstream. Byte-rounding per field (the naive layout) wastes up to 7 bits per match; measured on real corpora that difference alone was worth **10–18% of total output** — the single cheapest large win in the project.

---

## 6. Container Format and Parallelism

Blocks of 1 MiB are independent ⇒ embarrassingly parallel: encode and decode shard contiguous frame ranges across `std::thread::scope` workers and reassemble in order; output is byte-identical regardless of thread count. Each block carries a CRC32 (IEEE, zlib-compatible, table generated at compile time). Incompressible blocks fall back to raw storage, so the output never exceeds the input by more than a few dozen bytes. Blocks may be split into *entropy sections* (independent models, continuous rep state, shared LZ window) — see §7.4 for why the default keeps them off.

---

## 7. Evaluation

### 7.1 Methodology

31-file mixed corpus (~110 MB): 22 IETF RFC texts (RFC Editor), an English word list (dwyl/english-words), CJK text (pinyin-data, OpenCC), 8.7 MB of aggregated npm JavaScript, a 30 MB slice of `node.exe` (binary), 21 MB of generated JSON logs, and degenerate cases (1.2 KB tiny file, all-same-byte blocks). Best-of-N timings on one x86-64 machine (Windows, GNU toolchain), warm cache, every result round-trip-verified before timing. Baselines are pure Rust: `flate2`/miniz_oxide (zlib), `lz4_flex`, `brotli`. Reproduce with `cargo test --release --test bench -- --ignored --nocapture`. Corpus details: [docs/corpus.md](docs/corpus.md).

Metric: **bits per byte (bpb)** — lower is better. Compression ratio is deterministic; speeds are best of 3 runs.

### 7.2 Headline results

| Corpus | zlib -9 | brotli -9 | Celeste L9 | Celeste L12 | L12 decode |
|---|---:|---:|---:|---:|---:|
| **JSON logs** 21 MB | 0.916 | 0.884 | 0.896 | **0.789** | 1361 MB/s |
| **Word list** 4.9 MB | 2.421 | 2.359 | 2.515 | **2.114** | 281 MB/s |
| **CJK pinyin** 1.0 MB | 2.821 | 2.455 | 2.824 | **2.188** | 130 MB/s |
| **Binary** (`node.exe`) 30 MB | 3.507 | 2.882 | 3.193 | 3.038 | 614 MB/s |
| **JS source** 8.7 MB | 1.969 | 1.416 | 1.583 | 1.510 | 608 MB/s |
| **RFC 9110** (HTTP) 503 KB | 2.212 | 1.928 | 1.999 | 1.892 | 205 MB/s |
| Tiny RFC 1.2 KB | 3.177 | 2.925 | 6.308 | 6.095 | 17 MB/s |

**Win counts vs `zlib -9`**: L5 17/31 · L9 19/31 · L10 21/31 · **L12 22/31**; L12 also beats `brotli -9` on 8/31. Throughput: L1 up to ~460 MB/s compress / ~3.4 GB/s decompress; L9 ~20–40 MB/s / 100–750 MB/s; L12 ~0.3–3 MB/s / 17–1361 MB/s (parallel).

### 7.3 Full results

<details>
<summary>31 files — bpb and L12 throughput (click to expand)</summary>

| Corpus | size | L9 | L12 | zlib-9 | brotli-9 | L12 C MB/s | L12 D MB/s |
|---|---:|---:|---:|---:|---:|---:|---:|
| binary_node.bin | 30.0M | 3.193 | 3.038 | 3.507 | 2.882 | 2.9 | 613.6 |
| code_js.txt | 8.7M | 1.583 | 1.510 | 1.969 | 1.416 | 1.4 | 608.0 |
| pinyin_cn.txt | 1.0M | 2.824 | 2.188 | 2.821 | 2.455 | 0.3 | 129.5 |
| rfc1521.txt | 187K | 2.183 | 2.103 | 2.348 | 2.088 | 0.9 | 177.1 |
| rfc1866.txt | 147K | 2.068 | 1.998 | 2.120 | 1.960 | 1.1 | 137.0 |
| rfc1951.txt | 36.9K | 2.532 | 2.480 | 2.411 | 2.278 | 1.1 | 87.1 |
| rfc2068.txt | 378K | 2.050 | 1.956 | 2.228 | 1.977 | 0.6 | 110.9 |
| rfc2616.txt | 422K | 2.029 | 1.935 | 2.208 | 1.957 | 0.6 | 159.2 |
| rfc2629.txt | 48.7K | 2.222 | 2.169 | 2.140 | 2.028 | 1.2 | 137.7 |
| rfc2818.txt | 15.2K | 3.160 | 3.152 | 2.868 | 2.710 | 2.3 | 83.5 |
| rfc3022.txt | 37.7K | 2.665 | 2.611 | 2.554 | 2.411 | 1.5 | 121.0 |
| rfc4271.txt | 223K | 1.706 | 1.637 | 1.779 | 1.625 | 0.8 | 169.1 |
| rfc4291.txt | 52.9K | 2.216 | 2.163 | 2.151 | 2.030 | 1.2 | 140.6 |
| rfc5321.txt | 226K | 2.248 | 2.160 | 2.381 | 2.168 | 0.9 | 145.2 |
| rfc7208.txt | 144K | 2.221 | 2.153 | 2.341 | 2.121 | 1.4 | 154.7 |
| rfc7209.txt | 34.0K | 2.529 | 2.483 | 2.418 | 2.286 | 2.2 | 119.1 |
| rfc7230.txt | 206K | 2.177 | 2.094 | 2.300 | 2.089 | 0.9 | 62.8 |
| rfc7231.txt | 235K | 2.004 | 1.922 | 2.157 | 1.916 | 1.0 | 187.1 |
| rfc7232.txt | 56.7K | 2.197 | 2.148 | 2.161 | 2.027 | 1.9 | 144.9 |
| rfc7233.txt | 46.9K | 2.241 | 2.195 | 2.165 | 2.047 | 1.9 | 125.9 |
| rfc7234.txt | 90.6K | 2.101 | 2.033 | 2.112 | 1.968 | 1.5 | 168.5 |
| rfc7235.txt | 38.1K | 2.433 | 2.394 | 2.333 | 2.203 | 2.1 | 47.5 |
| rfc7540.txt | 210K | 1.905 | 1.829 | 1.990 | 1.823 | 1.0 | 192.2 |
| rfc7541.txt | 118K | 1.492 | 1.447 | 1.516 | 1.367 | 0.7 | 127.5 |
| rfc793.txt | 173K | 1.936 | 1.862 | 1.992 | 1.871 | 0.8 | 186.9 |
| rfc863.txt | 1.2K | 6.308 | 6.095 | 3.177 | 2.925 | 1.4 | 17.1 |
| rfc9110.txt | 503K | 1.999 | 1.892 | 2.212 | 1.928 | 0.7 | 205.0 |
| rfc9111.txt | 84.5K | 2.243 | 2.181 | 2.269 | 2.111 | 1.8 | 160.0 |
| struct_json.log | 21.3M | 0.896 | 0.789 | 0.916 | 0.884 | 1.2 | 1361.3 |
| tschars_cn.txt | 105K | 2.330 | 2.179 | 2.394 | 1.849 | 0.3 | 86.3 |
| words.txt | 4.9M | 2.515 | 2.114 | 2.421 | 2.359 | 1.4 | 281.1 |

Machine: x86-64, Windows, `stable-x86_64-pc-windows-gnu`, `lto = "fat"`, `codegen-units = 1`.
</details>

### 7.4 Negative results (measured and rejected)

Negative results are part of the record — each of these was implemented, benched, and reverted:

- **Entropy sectioning** (per-section model re-estimation inside a block, LZ window preserved): 64 KiB and 256 KiB granularity measured **−1…−2%** on multi-section files, monotonically worse with finer splits. The estimate-noise of order-1×16 rANS at reduced sample sizes outweighs the adaptive gain — deflate's dynamic-restart advantage does **not** transfer to this model family. The machinery ships with an 8 MiB section target (inert for 1 MiB blocks), documented for future larger blocks.
- **3-byte matches**: with order-1 literals at ~3–4 bpb, three literals cost ~10–12 bits while a 3-byte match costs ~15–19 bits (len + dist + litrun). Expected value is negative; not implemented. This inverts deflate's trade-off, where expensive literals made 3-byte matches profitable.
- **Cross-price-table candidate comparison**: comparing DP costs computed under *different* price tables picked parses that coded worse. Replaced by exact full-encode selection (§4.3).

---

## 8. Correctness Methodology

Losslessness is a hard invariant, enforced in four layers:

1. **Mathematical** — the rANS bounds of §3 are proofs, and the terminal-state check (`x = L`, zero unconsumed bytes) verifies them at decode time on every block.
2. **Structural** — every length field is cross-checked (section coverage sums to block length; extra-bit stream consumed exactly; container tail must be empty).
3. **Testing** — 29 tests: rANS properties under skewed/extreme/uniform/degenerate tables, parser reconstruction self-checks, block and container round-trips, all input sizes 0–1024, deterministic fuzzing across levels, and **byte-flip corruption sweeps** (every corrupted byte and every truncation point must error, never panic).
4. **Determinism** — output is byte-identical regardless of thread count; verified in tests.

Reproduce: `cargo test --release`.

---

## 9. Limitations and Future Work

- **No preset dictionary.** brotli's remaining lead on small/binary inputs comes largely from its shipped 120 KB trained dictionary. Planned: dictionary-seeded matching with format support for cross-dictionary distances.
- **Entropy sectioning** is inert at current block sizes (§7.4); it becomes interesting again if blocks grow beyond 4 MiB.
- **Decode-side alias tables** (O(1) with O(n) construction) could lift the decode ceiling further.
- **DP refinement noise**: rep1/2 tracking costs ≤0.5% on a few texts (estimated-vs-refit divergence); exact selection already bounds the damage, and a full encode-compare across DP variants would remove it at 2–3× encode cost.

---

## 10. Repository Layout, Build and Usage

```text
src/rans.rs     rANS coder: invariant derivation, normalization, reciprocal division
src/lz.rs       hash-chain finder, lazy parse, optimal-parse DP, price model
src/block.rs    token ⇄ entropy orchestration, repcodes, sparse table packs, sections
src/format.rs   container framing, CRC32, parallel workers, raw fallback
src/main.rs     CLI: compress / decompress / bench / selftest
tests/          integration round-trips, corruption sweeps, cross-library benchmark
```

```bash
cargo build --release
./target/release/celeste c <file> [-l 1..12]     # → <file>.clst
./target/release/celeste d <file>.clst
./target/release/celeste bench <files...> -l 12
./target/release/celeste selftest
cargo test --release                             # full suite
cargo test --release --test bench -- --ignored --nocapture   # cross-library benchmark
```

Library API:

```rust
let packed = celeste::compress(data, 9);
let data2 = celeste::decompress(&packed)?;   // Result<Vec<u8>, Error>
```

*Note*: built with the `x86_64-pc-windows-gnu` toolchain in our environment (no MSVC Build Tools installed); builds identically on any standard Rust target.

---

## 11. References

1. J. Duda. *Asymmetric numeral systems: entropy coding combining speed of Huffman coding with compression rate of arithmetic coding.* arXiv:1311.2540, 2014.
2. F. Giesen. *ryg_rans* — reference rANS implementation and notes. https://github.com/rygorous/ryg_rans, 2014.
3. L. Peter Deutsch. *DEFLATE Compressed Data Format Specification, Version 1.3.* RFC 1951, 1996.
4. J. Alakuijala, Z. Szabadka. *Brotli Compressed Data Format.* RFC 7932, 2016.
5. Y. Collet, M. Kucherawy. *Zstandard Compression and the 'application/zstd' Media Type.* RFC 8878, 2021.
6. I. Pavlov. *LZMA SDK* — heritage of optimal parsing. https://www.7-zip.org/, 1998–2016.
7. J. Ziv, A. Lempel. *A Universal Algorithm for Sequential Data Compression.* IEEE Trans. Inf. Theory, 23(3), 1977.
8. R. Alverson. *Integer division using reciprocals.* IEEE ASYNC, 1995.

## How to cite

```bibtex
@software{celeste_2026,
  author  = {Sunset1014},
  title   = {Celeste: a pure-Rust lossless compressor combining LZ77 hash chains,
             optimal parsing, and a hand-rolled 16-bit rANS entropy coder},
  year    = {2026},
  url     = {https://github.com/Sunset1014/celeste-compress},
  note    = {Full design derivations and negative-result evaluation in the README}
}
```

## License

MIT — see [LICENSE](LICENSE).
