# Windows 构建与运行

推荐使用独立空目录、同一 NTFS 分区和简短路径。准备 PowerShell 7、Git、Python 3.13、Rust stable、VS 2022 C++ Build Tools、Windows SDK、Intel Arc 驱动、Intel oneAPI DPC++ 和 oneMKL、CMake、Ninja。参考环境使用 oneAPI 2026.0 和 bmg-g21 AOT。

## 1. 初始化并构建控制台

从解压后的仓库根目录打开 PowerShell 7。

```powershell
./check.ps1
./setup.ps1
cargo test --manifest-path qwen4ctl/Cargo.toml --release --locked
cargo build --manifest-path qwen4ctl/Cargo.toml --release --locked
Copy-Item qwen4ctl/target/release/qwen4ctl.exe .
./qwen4ctl.exe config
```

若设置了 CARGO_TARGET_DIR，改从该目录的 release 子目录复制。GNU 链接器在中文临时目录报错时，可在当前终端让 TEMP 和 TMP 指向可写的纯英文路径。不要继承其他部署的 QWEN4CTL_CONF、QWEN4_LOCAL_KEY 或自动化 QA 环境变量。

setup.ps1 只生成缺少的文件。密钥在本机 qwen4ctl.conf 内，启动后活动配置也会包含密钥。请使用仅自己可访问的目录。初始专家排序按 40 层、每层 256 个专家交错生成。

## 2. 获取上游并应用源码

```powershell
$fork = 'strata/src/Strata-intel-sycl-windows'
git clone https://github.com/NeneNyann/Strata-intel-sycl-windows.git $fork
./apply-overlay.ps1
git -C $fork diff --stat
$term = "$fork/terminal"
python -m venv "$term/.venv"
& "$term/.venv/Scripts/python.exe" -m pip install -r "$term/requirements.txt"
```

覆盖脚本只对全新、干净的上游工作树操作。核对差异后再编译，保存脚本输出的上游提交号。历史参考为 `0164ff1e140012e0178e124c5756725c34ed7364`，尚未对原始 Git 对象进行完整验证。当前 main 若已变化，请先在新克隆中比较版本，不要强行覆盖本地改动。上游必须提供 terminal/data/draft_vocab.bin 和完整 Python 模块。

## 3. 构建 Intel SYCL 引擎

在 **x64 Native Tools Command Prompt for VS 2022** 中进入项目根目录。下面一段使用 cmd 语法。

```bat
call "C:\Program Files (x86)\Intel\oneAPI\setvars.bat" intel64
cd strata\src\Strata-intel-sycl-windows
cmake -S engine\sycl -B build-sycl-aot -G Ninja -DCMAKE_C_COMPILER=icx -DCMAKE_CXX_COMPILER=icx -DCMAKE_BUILD_TYPE=Release -DSTRATA_PORTABLE=OFF -DSTRATA_SYCL_AOT=bmg-g21 -DSTRATA_SYCL_PARITY=OFF -DSTRATA_GEOMETRY=q4_lite
cmake --build build-sycl-aot --target strata --parallel 6
copy build-sycl-aot\strata.exe ..\..\strata.exe
```

确认仓库根目录下出现 strata/strata.exe。若 oneAPI 使用自定义安装路径，调整 strata/strata-qwen4-serve.json 的 lib_dirs。其他显卡需自行评估编译目标和显存预算。

## 4. 准备数据

回到根目录的 PowerShell 7。按 [README 下载说明](README.md#下载模型) 放好两个分片。运行 `./prepare-model.ps1`，脚本使用本地文件，遇到已有输出会停止。若中途失败，先检查磁盘、分片和错误日志，再在新目录尝试。派生 pack 可能使用硬链接，勿手工改写共享文件。

## 5. 启动和检查

确保没有其他引擎占用显卡，端口 18080 空闲。

```powershell
./qwen4ctl.exe start
./qwen4ctl.exe status
Invoke-RestMethod http://127.0.0.1:18080/health
```

健康检查只说明服务在线。运行 `./qwen4ctl.exe` 打开原生控制台，发送一条短消息验证模型加载和正文。用 `./qwen4ctl.exe stop` 停止由该控制台启动的实例。若 PID 或启动器不匹配，应人工核实实例，勿按进程名批量终止。

## 验证范围

已在本机用离线依赖构建 Rust release，47 项测试通过。另在中文和空格路径测试了配置初始化、密钥保留、命令行读取及缺模型保护。Python 入口在本机已有上游模块配合下通过 --help。未在新下载的上游版本完成全量编译、模型转换、GPU 推理和 GUI 交互验证。
