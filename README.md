# Sinter

**Sinter** 是一个 Deno 风格的 JavaScript 宿主运行时：把固定的 LibJS
引擎与 Rust 在编译期焊接在一起，引擎周边的能力（HTTP、TLS、定时器、模块
系统等）则通过组合现有高性能 crate 来实现，而不是重复造轮子。

- 一台 VM 绑定一个线程：GC 句柄不跨线程，跨线程通信只经由带背压的
  完成消息通道与 `Bytes` 帧。
- 取消是协作式的：线程安全的一次性 `AbortHandle` 是唯一原语，JS 侧的
  `AbortController`/`AbortSignal` 建立在其之上。
- `unsafe` 被限制在引擎边界 crate 内，每处都附有 `SAFETY` 说明。

## 快速上手

工具链由 `rust-toolchain.toml` 固定（1.98.0），安装一次即可：

```sh
rustup toolchain install 1.98.0 --profile minimal --component rustfmt,clippy
```

运行完整质量门禁：

```sh
scripts/gate.sh          # fmt + clippy + 引擎校验 + 依赖方向 + tsc + 测试
```

最小示例：

```rust
use sinter_core::{RuntimeCore, SinterError};

fn main() -> Result<(), SinterError> {
    let mut core = RuntimeCore::new()?;
    let value = core.eval_script("answer.js", "6 * 7")?;
    assert_eq!(value.as_i32(), 42);
    Ok(())
}
```

首次编译需要构建引擎原生库，耗时几分钟且占用较多磁盘空间，之后为增量编译。

## 兼容语料与失败夹具（Week 11 Track B）

`compat/` 保存首批 npm 语料的静态分桶与最小失败夹具（不接入构建/门禁，
不改运行时能力面）：

```sh
# 仅联网准备步骤：按 manifest 下载校验并解包源码快照（解包目录不入库）
python3 compat/fetch_corpus.py --manifest compat/corpus/manifest.json --sources compat/corpus/unpacked
# 离线确定性分桶，生成 compat/buckets.json 与 compat/report.md
python3 scripts/compat_scan.py --manifest compat/corpus/manifest.json --sources compat/corpus/unpacked --out compat/buckets.json
```

夹具位于 `compat/fixtures/<bucket>/<case>/`（当前 10 个，三桶 3/3/4），
每个目录的 `cases.json` 记录入口、当前失败签名与 `week12_target`；说明与
Week 12 预期通过条件见 `compat/fixtures/README.md`。
