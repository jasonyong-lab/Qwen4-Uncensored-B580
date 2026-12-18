# 来源与公开副本差异

- [Strata](https://github.com/Niko1221/Strata) 与 [Windows Intel SYCL 分支](https://github.com/NeneNyann/Strata-intel-sycl-windows) 为引擎与服务基础。覆盖层、模型准备脚本和相关适配保留 [Strata MIT 许可](strata/LICENSE-Strata.txt) 及文件内原有声明，包括涉及 ggml 的文件头。
- 覆盖层包括历史 SYCL 补丁触及的 19 个文件和 6 个服务文件，采用源码快照。服务入口取自本机实际使用的原版。仅凭快照无法保证与未来上游提交兼容。
- Rust 控制台通过 Cargo 引用 eframe、egui-winit、image 等依赖，版本由 Cargo.lock 记录。不随包提供依赖源码或二进制。公开副本不带本地修改的 egui-winit，因此 Windows 中文输入法行为可能有差异。
- 移除原头像、图标及原进程内存查询和进程名查找实现。公开副本使用独立的 win_process.rs。默认端口改为 18080，密钥本地生成，停止操作限定在核过启动命令的启动器进程树。
- 项目与 Qwen、Intel 及上游作者没有官方隶属关系。商标归各自权利人。模型及量化文件由各自发布页提供，不属于本仓库的 MIT 授权范围。
- 不含权重、词表文件、实测专家排序、推理运行时、驱动、截图、聊天或个人日志。原部署的 96k 草稿词表替换为上游目录中的 draft_vocab.bin，初始专家排序由本机脚本生成。实际吞吐和内存占用可能不同。


## 代码贡献及历史参考

- **Strata** · Copyright (c) 2026 Niko1221 and the Strata contributors。完整许可保存在 [strata/LICENSE-Strata.txt](strata/LICENSE-Strata.txt)。项目根目录的 MIT 声明仅覆盖本项目有权许可的原创部分。
- **ggml / llama.cpp** · Copyright (c) 2023-2026 The ggml authors。覆盖层的 native_mmvq.dp.cpp 和 native_moe.dp.cpp 保留上游 MIT 声明。两份文件头标明的[参考提交](https://github.com/ggml-org/llama.cpp/tree/3cf03257f219afbe7334045ff7c6a06ac68c627d)涉及矩阵计算和专家加权归约。
- **CC-David-CC** · 上游 responses.py 文件头注明的 #630 贡献涉及 Responses 事件组装、工具命名空间及工具结果顺序。原注释保留。
- **Arke** · 早期本机控制台的进程内存检测曾参考 [Koimsurai/Arke](https://github.com/Koimsurai/Arke) 的 memory_use 思路。旧实现已移除。本源码包使用 win_process.rs，未打包 Arke 上游源码或其 UI。此处记录历史来源，不将 Arke 纳入本项目 MIT 许可。
- **Qwen 和 OS-Software** · 分别提供基座和本项目使用的社区模型版本。仅链接模型页面与下载地址，不分发权重。请查阅各发布页条款。
