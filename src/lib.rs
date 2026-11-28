//! # Celeste —— 无损压缩器
//!
//! 以 zlib 的设计哲学为起点、用现代组件重构的实验性无损压缩引擎：
//!
//! * **LZ77 匹配查找**：4 字节乘法散列 + 哈希链 + 惰性解析（zlib 风格，窗口为块内）
//! * **rANS 熵编码**：16 位 IO、16 位概率精度、32 位状态（详见 [`rans`] 模块文档）
//! * **容器格式**：分块（默认 1 MiB）、逐块 CRC32 校验、不可压数据自动回落原样存储
//!
//! 核心库零依赖；往返正确性由测试与逐块校验保证。
//!
//! ```no_run
//! let data = b"hello hello hello hello";
//! let packed = celeste::compress(data, 9);
//! let unpacked = celeste::decompress(&packed).unwrap();
//! assert_eq!(&unpacked, &data[..]);
//! ```

pub mod block;
pub mod format;
pub mod lz;
pub mod rans;

pub use format::{compress, decompress, crc32};

/// 解压/解析错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// 数据过短或结构不完整。
    Truncated(&'static str),
    /// 内容校验失败（CRC、rANS 终态、逻辑不一致等）。
    Corrupt(&'static str),
    /// 不支持的容器版本。
    BadVersion { found: u8 },
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::Truncated(w) => write!(f, "数据被截断或不完整：{w}"),
            Error::Corrupt(w) => write!(f, "数据损坏：{w}"),
            Error::BadVersion { found } => write!(f, "不支持的版本号：{found}"),
        }
    }
}

impl std::error::Error for Error {}
