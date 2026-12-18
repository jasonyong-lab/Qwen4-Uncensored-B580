# Qwen4 Uncensored on Intel Arc B580

**Windows · 12 GB VRAM · Strata SYCL · Native Rust console**  
v0.1.0 Experimental | Personal deployment notes and source code, not an official project

[中文](README.md)

![Windows](https://img.shields.io/badge/Windows-0078D6?logo=windows&logoColor=white) ![Intel Arc B580](https://img.shields.io/badge/Intel%20Arc-B580%2012GB-0071C5?logo=intel&logoColor=white) ![Speed](https://img.shields.io/badge/decode-~100%20tok%2Fs-brightgreen) ![Context](https://img.shields.io/badge/context-307K-blue) ![License](https://img.shields.io/badge/license-MIT-lightgrey)

![qwen4ctl console](docs/console.png)


Run the uncensored Qwen4-35B-A3B (Heretic v3 · UD-IQ4_XS) locally on an Intel Arc B580 12GB, at roughly 100 tok/s decode speed. Includes Windows SYCL adaptations, a Rust console, and a deployment guide.

This project shares how I run Qwen4-35B-A3B on an Intel Arc B580. It includes local server launch scripts, model conversion tools, SYCL engine changes, and a Rust desktop console. You need to build it together with the upstream projects. **This source package contains no model weights, derived data, or prebuilt binaries.**

[Install & build](INSTALL.md) · [Source origins](NOTICES.md) · [Official base model](https://huggingface.co/Qwen/Qwen4-35B-A3B)

## Highlights

- **35B on 12GB VRAM**: uncensored Qwen4-35B-A3B (Heretic v3 · UD-IQ4_XS) running locally on a B580
- **~100 tok/s**: 96.55 tok/s median decode over 49 measured rounds, 307K context
- **Native Rust console**: chat, service management, resource monitoring, 300-second idle unload
- **Bilingual docs**: deployment, downloads, limitations, and credits, ready to follow

## Measured results

Reference machine: Ryzen 5 5600XT, 32 GB RAM, Intel Arc B580 12 GB. The table below comes from 49 rounds of records on the original personal deployment. The public copy uses a different initial expert ordering and draft vocabulary, and has not yet been re-run end to end.

| Metric | Historical result |
|---|---:|
| Configured context limit | 307,200 tokens |
| Median decode speed over 20 stability questions per round, then median over 49 rounds | 96.55 tok/s |
| Stability + capability questions passed | 2,044 / 2,058 |
| Fixed midpoint retrieval, 294,019 input tokens | 49 / 49 hits, median 209.7 s |

Speed figures include thinking generation. Questions repeat across rounds, and fixed-position retrieval does not represent multi-document reasoning ability.

## Download the model

This setup uses the community [OS-Software / Heretic v3 GGUF](https://huggingface.co/OS-Software/Qwen4-35B-A3B-Uncensored-Heretic-v3-GGUF/tree/main) build, quantization `UD-IQ4_XS`. Download only these two shards; you do not need the official base model separately.

| Hugging Face direct link | Keep the original filename |
|---|---|
| [Shard 1 / 2](https://huggingface.co/OS-Software/Qwen4-35B-A3B-Uncensored-Heretic-v3-GGUF/resolve/main/Qwen4-35B-A3B-Uncensored-Heretic-v3-UD-IQ4_XS-00001-of-00002.gguf?download=true) | `Qwen4-35B-A3B-Uncensored-Heretic-v3-UD-IQ4_XS-00001-of-00002.gguf` |
| [Shard 2 / 2](https://huggingface.co/OS-Software/Qwen4-35B-A3B-Uncensored-Heretic-v3-GGUF/resolve/main/Qwen4-35B-A3B-Uncensored-Heretic-v3-UD-IQ4_XS-00002-of-00002.gguf?download=true) | `Qwen4-35B-A3B-Uncensored-Heretic-v3-UD-IQ4_XS-00002-of-00002.gguf` |

Place both files under `models/Qwen4-Uncensored-Heretic-v3/` in the repository. Together they are about 30 GiB, and preparing derived files needs tens of GiB more. Read the third-party model card and license before downloading. The links point to `main`, so the publisher may update the files later.

## Check the source without downloading the model

Open PowerShell 7 in the extracted directory and run `pwsh -NoProfile -File ./check.ps1` to verify the files and default launch parameters. Then follow the [install guide](INSTALL.md) to build.

| Entry point | Purpose |
|---|---|
| `qwen4ctl/` | Native GUI and CLI: chat, service management, resource monitoring |
| `strata/overlay/` | SYCL and Python source overlay files for the upstream project |
| `strata/strata-qwen4-serve.json` | Relative-path configuration template |
| `setup.ps1` | Generates a random local key and initial expert ordering |
| `prepare-model.ps1` | Reads the GGUF locally, builds packs, split tensors, and MTP data |
| `strata/start-qwen4-sycl-server.ps1` | Loopback listener, exact routing, idle unload |

## Known limitations

- There have been cases of empty body text after thinking, wrong answers on code questions, and empty web-search results. The service maps off / none to a low-thinking tier.
- Automatic VRAM estimation is not guaranteed accurate on multi-GPU setups. Do not start two engine instances at once, and do not force-skip the budget check when VRAM is insufficient.
- Default address is `http://127.0.0.1:18080/v1`, loaded on demand, unloaded after 300 seconds idle. Full third-party client flows have not been acceptance-tested yet.
- The console supports optional web search and external OCR. For private tasks, turn web search off and do not configure external OCR. The access panel can display and copy keys — mask them before sharing screenshots.
- Share only the initial source package; do not zip up a used directory. Configuration, logs, chats, disk cache, and models should stay on your own machine.

Original parts are under [MIT](LICENSE); upstream projects and dependencies are listed in [NOTICES.md](NOTICES.md).

## Acknowledgements

Thanks to [Niko1221 / Strata](https://github.com/Niko1221/Strata) for the engine and serving framework, [NeneNyann's Windows Intel SYCL branch](https://github.com/NeneNyann/Strata-intel-sycl-windows), and [llama.cpp and ggml](https://github.com/ggml-org/llama.cpp) for the compute kernels. The model comes from [Qwen](https://huggingface.co/Qwen/Qwen4-35B-A3B); this project uses [OS-Software's Heretic v3 GGUF](https://huggingface.co/OS-Software/Qwen4-35B-A3B-Uncensored-Heretic-v3-GGUF).

This project shares the B580 local deployment, inference parameters, source adaptations, and the Rust console. GPT-6.3 Astra was used as a development aid. See [NOTICES.md](NOTICES.md) for upstream contributions, historical references, and licenses.
