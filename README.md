# Qwen4 Uncensored on Intel Arc B580｜B580 12GB 跑未审查 Qwen4，约 100 tok/s

**Windows · 12 GB 显存 · Strata SYCL · 原生 Rust 控制台**  
v0.1.0 Experimental ｜ 个人部署记录与源码，非官方项目

[English](README.en.md)

![Windows](https://img.shields.io/badge/Windows-0078D6?logo=windows&logoColor=white) ![Intel Arc B580](https://img.shields.io/badge/Intel%20Arc-B580%2012GB-0071C5?logo=intel&logoColor=white) ![Speed](https://img.shields.io/badge/decode-~100%20tok%2Fs-brightgreen) ![Context](https://img.shields.io/badge/context-307K-blue) ![License](https://img.shields.io/badge/license-MIT-lightgrey)

![qwen4ctl 控制台](docs/console.png)


在 Intel Arc B580 12GB 上本地运行未审查版 Qwen4-35B-A3B（Heretic v3 · UD-IQ4_XS），解码速度约 100 tok/s。包含 Windows SYCL 适配、Rust 控制台与部署指南。

这份项目分享我在 Intel Arc B580 上使用 Qwen4-35B-A3B 的方法。包含本地服务启动脚本、模型转换工具、SYCL 引擎改动和 Rust 桌面控制台。需要配合上游工程自行编译。**源码包不含模型、派生数据或预编译程序。**

[安装与构建](INSTALL.md) · [源码来源](NOTICES.md) · [官方基座](https://huggingface.co/Qwen/Qwen4-35B-A3B)

## 亮点

- **12GB 显存跑 35B**：未审查版 Qwen4-35B-A3B（Heretic v3 · UD-IQ4_XS）在 B580 上本地运行
- **约 100 tok/s**：49 轮实测解码中位数 96.55 tok/s，307K 上下文
- **原生 Rust 控制台**：聊天、服务管理、资源监控，闲置 300 秒自动卸载
- **中英双语文档**：部署、下载、限制、致谢都写清楚，照着就能装

## 实测记录

参考机为 Ryzen 5 5600XT、32 GB 内存、Intel Arc B580 12 GB。下表来自原有个人部署的 49 轮记录。公开副本更换了初始专家排序与草稿词表，尚未完成整套复跑。

| 指标 | 历史结果 |
|---|---:|
| 配置上下文上限 | 307,200 tokens |
| 每轮 20 道稳定性题的解码速度中位数，再对 49 轮取中位数 | 96.55 tok/s |
| 稳定性与能力题合计 | 2,044 / 2,058 次通过 |
| 固定中点检索，输入 294,019 tokens | 49 / 49 命中，耗时中位数 209.7 秒 |

速度统计包含思考生成。题目在不同轮次重复，固定位置检索也不能代表多文档推理能力。

## 下载模型

这套配置使用社区版 [OS-Software / Heretic v3 GGUF](https://huggingface.co/OS-Software/Qwen4-35B-A3B-Uncensored-Heretic-v3-GGUF/tree/main)，量化档为 `UD-IQ4_XS`。只需下载以下两份，不用另下官方基座。

| Hugging Face 直链 | 保留原文件名 |
|---|---|
| [分片 1 / 2](https://huggingface.co/OS-Software/Qwen4-35B-A3B-Uncensored-Heretic-v3-GGUF/resolve/main/Qwen4-35B-A3B-Uncensored-Heretic-v3-UD-IQ4_XS-00001-of-00002.gguf?download=true) | `Qwen4-35B-A3B-Uncensored-Heretic-v3-UD-IQ4_XS-00001-of-00002.gguf` |
| [分片 2 / 2](https://huggingface.co/OS-Software/Qwen4-35B-A3B-Uncensored-Heretic-v3-GGUF/resolve/main/Qwen4-35B-A3B-Uncensored-Heretic-v3-UD-IQ4_XS-00002-of-00002.gguf?download=true) | `Qwen4-35B-A3B-Uncensored-Heretic-v3-UD-IQ4_XS-00002-of-00002.gguf` |

把两个文件放入仓库下的 `models/Qwen4-Uncensored-Heretic-v3/`。合计约 30 GiB，准备派生文件另需数十 GiB。下载前请阅读第三方仓库的模型卡和许可。链接指向 main，发布者后续可能更新文件。

## 不下载模型也可以先检查源码

在解压后的目录打开 PowerShell 7，运行 `pwsh -NoProfile -File ./check.ps1` 校验文件和默认启动参数。接着按 [安装指南](INSTALL.md) 构建。

| 入口 | 用途 |
|---|---|
| `qwen4ctl/` | 原生 GUI 和命令行，提供聊天、服务管理、资源监控 |
| `strata/overlay/` | 上游工程的 SYCL 和 Python 源码覆盖文件 |
| `strata/strata-qwen4-serve.json` | 相对路径配置模板 |
| `setup.ps1` | 本机生成随机密钥和初始专家排序 |
| `prepare-model.ps1` | 本地读取 GGUF，生成 pack、拆分张量及 MTP 数据 |
| `strata/start-qwen4-sycl-server.ps1` | 回环监听、exact 路由、闲置卸载 |

## 已知限制

- 有过思考结束后正文为空、代码题答案错误和联网搜索无结果的情况。服务将 off / none 映射为低思考档。
- 自动显存估计无法保证多 GPU 下的准确性。不要同时启动两套引擎，显存不足时勿强行跳过预算检查。
- 默认地址为 `http://127.0.0.1:18080/v1`，按需加载，空闲 300 秒卸载。第三方客户端的完整流程尚未验收。
- 控制台支持可选联网搜索和外部 OCR。私密任务请关闭联网，不配置外部 OCR。接入面板可显示和复制密钥，分享截图前请遮挡。
- 只分享初始源码包，勿压缩已使用的目录。配置、日志、聊天、磁盘缓存和模型应留在本机。

原创部分见 [MIT](LICENSE)，上游与依赖见 [NOTICES.md](NOTICES.md)。

## 致谢

感谢 [Niko1221 / Strata](https://github.com/Niko1221/Strata) 的引擎与服务框架、[NeneNyann 的 Windows Intel SYCL 分支](https://github.com/NeneNyann/Strata-intel-sycl-windows)，以及 [llama.cpp 和 ggml](https://github.com/ggml-org/llama.cpp) 的计算内核工作。模型来自 [Qwen](https://huggingface.co/Qwen/Qwen4-35B-A3B)，本文使用 [OS-Software 的 Heretic v3 GGUF](https://huggingface.co/OS-Software/Qwen4-35B-A3B-Uncensored-Heretic-v3-GGUF)。

本项目分享 B580 的本地部署、推理参数、源码适配和 Rust 控制台。开发过程中使用了 GPT-6.3 Astra 辅助。具体上游贡献、历史参考及许可见 [NOTICES.md](NOTICES.md)。
