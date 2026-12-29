# Winc2Unity

Winc2Unity 是面向 Winc 编辑器的 Unity 集成插件，通过声明式插件接入 Unity C#、ShaderLab 与 Unity HLSL 语言服务，并提供 ShaderLab、ComputeShader 与 Unity HLSL 语法定义和高亮。插件支持 **macOS** 与 **Windows** 上的 Unity 工程，打开可信工程根目录后即可在 `.cs`、`.shader`、`.hlsl`、`.compute`、`.cginc`、`.hlsli` 等文件中使用。

## Winc 适用性

本插件针对 Winc 的自定义分支（`Laevatain0308/Winc` 的 `custom` 分支，基于官方 Winc `dev` 分支）开发和验证；官方上游发行版的功能与协议可能不同，未做完整兼容性承诺。

- **标准 LSP 能力**：C# 与 Shader 的主体功能通过标准语言服务器协议提供，包括补全、悬停、跳转、参数提示、语义着色和诊断。Winc 对声明式插件、`contributes.languageServers` 与 `textDocument/inactiveRegions` 的支持可承载这些基础能力。
- **custom Winc 专属能力**：Shader 的「上下文」「变体」工具栏依赖 custom Winc 新增的 `winc/documentContext` 文档级上下文胶囊协议及 `winc.shader.*` 命令；参数提示的多重载分页展示、可配置补全防抖、双轴语义配色与扩展语义 token（如 `controlKeyword`）同样是 custom Winc 的编辑器侧增强。在不支持这些能力的官方发行版上，插件不会发送 `winc/documentContext`，Shader 会退回默认上下文，相关呈现与交互取决于 Winc 客户端的默认行为。
- **版本要求**：插件清单 `plugin.json` 声明 `winc >= 0.3.1000`；如需完整的 Shader 上下文/变体切换体验，请搭配带 `winc/documentContext` 的 custom Winc 构建使用。

## C# 语言服务

[winc-unity-csharp-lsp](winc-unity-csharp-lsp) 调用 [workspace.py](workspace.py)，按 Winc 提供的工作目录识别 Unity 工程：

- **非 Unity C# 工程**直接 `exec` 运行原生 `csharp-ls` 默认发现。
- **Unity 工程**由 [proxy.py](proxy.py) 编排运行：优先读取同名 `.sln`（无则 `.slnx`），仅使用工程内 `.csproj` 并排除 `.Player.csproj`；在 `.local/solutions/` 生成隔离的影子 `.csproj` 与 `Active.slnx`，将非活跃项目的 `<ProjectReference>` 改写为复用 `Library/ScriptAssemblies/*.dll`（含完整传递依赖闭包与过期/脏文件自动回退保护），不改写 Unity 原文件。
- **按需加载与跨程序集正确性**：打开延迟项目源码、对包或延迟程序集符号执行 F12（通过 [metadata.py](metadata.py) 的纯 Python ECMA-335 类型索引反查所属 `.csproj`）或执行跨程序集引用查找 / 实现查找 / 重命名时，代理透明晋升所需程序集并重放未保存的 UTF-16 文档缓冲区；同时监听 `.csproj`/`.sln`/`.slnx` 与脚本增删实现自动同步。
- **Hover 与补全增强**：[hover.py](hover.py) 与 [completion.py](completion.py) 结合 ECMA-335 元数据、包源码 `///` 懒解析与锁定开源注解（[data/unity_annotations.json](data/unity_annotations.json)，来源与许可证见 [data/NOTICE.md](data/NOTICE.md)），为源码、未晋升包 DLL 与 Unity 核心 API 补全完整声明、枚举值、`[Pure]`/`[NotNull]`、Unity 生命周期片段、未导入类型自动 `using`、成员优先排序、`ScriptReference` 与源码链接；代理层采用非阻塞并发转发、0 ms `$/cancelRequest` 透传与 60 ms 主动推送诊断。

可通过环境变量 `WINC_UNITY_LSP_MODE` 切换加载策略：

- `auto`（默认）：包项目一律复用预编译 DLL 并按需晋升；小型用户工程直接加载全部 `Assets/` 项目，大型多 asmdef 工程自动按首个打开文件延迟加载非活跃用户项目。
- `lazy`：强制仅加载首个打开文件所属程序集，其余程序集全部延迟加载并按需晋升。
- `editable`：加载全部可编辑项目，延迟全部包项目。
- `full`：全量 Editor 解决方案基线模式（不经代理）。

用户配置中的 `lsp.commands.csharp` 是全局项。只对可信项目启用，MSBuild 会读取项目提供的构建逻辑。无需安装第三方 Winc 桥接包。安装位置需要保持不变，移动仓库前请先撤销登记。

## Shader LSP

ShaderLab 与 Unity HLSL 由 [winc-unity-shader-lsp](winc-unity-shader-lsp) 提供，核心实现在 [shader-lsp/](shader-lsp/)（Rust），支持 `.shader`、`.compute`、`.hlsl`、`.cginc`、`.hlsli` 等文件。

- **上下文与变体**：索引 `.shader` 的 Pass、`#pragma vertex`/`fragment`/`kernel` 入口、`#pragma target` 与 `#pragma multi_compile`/`shader_feature` 关键字组，并递归收集 `#include_with_pragmas` 链上的关键字组、入口点和无条件 `#pragma target`。在 custom Winc 中，编辑器工具栏会显示「上下文」和「变体」胶囊：可指定 `Shader:Pass` 上下文、开关关键字组合、查看当前启用的宏与默认变体；切换后立即刷新非活动分支、语义着色、补全与导航。
- **导航、悬停与补全**：支持 `#include`/`#include_with_pragmas` 路径跳转、`#pragma vertex`/`fragment`/`kernel` 入口函数跳转、嵌套 include 中的普通 HLSL 函数等符号跳转，以及关键字、pragma、结构成员补全、参数提示与悬停。当前上下文启用的关键字会按文档同步给语义后端，因此由头文件条件派生的宏（例如 `REQUIRES_VERTEX_SHADOW_COORD_INTERPOLATOR`、`MAIN_LIGHT_CALCULATE_SHADOWS`）也能在对应变体下正确解析；未启用对应宏时相关跳转与悬停返回空。
- **语义着色与诊断**：按当前上下文与变体投影非活动区域，向 Winc 发送 `textDocument/inactiveRegions` 与 `winc/documentContext`；语义 token 按文档独立缓存，避免多标签互相污染。DXC 在后台校验当前 Shader 入口或 ShaderLab 块并只发布 `unity-dxc` 诊断；送入 DXC 前，ShaderLab 块、独立 HLSL 文档与嵌套 include 中的 `#include_with_pragmas` 会被改写为等长 `#include` 形式，保持行列偏移与引用文件的 pragma 语义。DXC 不可用时不发布 DXC 诊断，其余语言功能仍可工作。
- **多标签隔离与性能**：每个打开文档独立维护上下文、启用关键字、投影文本和宏环境。只有文档或关键字状态变化时才同步给语义后端；切换变体只失效当前文档的分析缓存，其他标签页不受影响。宏签名未变化时不会重复发送宏同步请求，DXC 校验与分析请求异步执行，不阻塞编辑。

DXC 成功验证当前 HLSL 后，代理通过内部 Hover 请求的可选字段 `activeMacroNames` 传递可能冲突的宏名。补丁只对绑定唯一、条件路径一致且无相关宏冲突的同文件结构体参数数值字段复用单文件结果；文档、依赖或变体重新调度后旧结果即失效。未完成验证、宏冲突、跨文件、缺少 DXC 等情况保留完整分析，Winc 无需识别该字段。

## 常用键位

| Winc 中的 VS Code 键位 | 用途 |
|---|---|
| ⌘I、Tab | 请求、接受补全 |
| ⌘K 后 ⌘I | 显示文档 |
| ⌘⇧Space | 显示或翻页查看重载（取决于 Winc 版本） |
| F12、⇧F12 | 转到定义、查找引用 |
| ⌘⇧P → 重新启动语言服务器 | 手动重置语言服务状态 |

键位可在 Winc 的键位设置中调整。

## 构建与安装

插件支持 **Windows** 与 **macOS**，依赖 **Python 3.9+**、**.NET SDK 10**、**Rust 工具链** 与 **Git**；Shader 的 Unity DXC 诊断依赖本机 Unity 编辑器自带的 `dxcompiler.dll`（Windows）或 `libdxcompiler.dylib`（macOS）。

### Windows 安装与使用说明（开箱即用，免装 Rust）

本仓库已预编译并内置了 Windows x64 产物（`winc-unity-csharp-lsp.exe`、`winc-unity-shader-lsp.exe` 与打好补丁的 `.tools/ownself/`），**普通用户无需安装 Rust 工具链，也无需自行编译**。

#### 1. 环境准备
- **Python 3.9+**（确保 `python` 在 `PATH` 中可用）
- **.NET SDK 10**（`dotnet --version` 为 `10.x`，用于运行 `csharp-ls` 和 Shader 语义后端 `ownself`）
- **Unity Editor**（可选但推荐，用于 Shader DXC 诊断与 `CGIncludes` 头文件解析）：插件会自动扫描 `C:\Program Files\Unity\Hub\Editor\<版本>\Editor\Data\` 下的 `Tools\dxcompiler.dll` 与 `Resources\CGIncludes`（及旧版 `CGIncludes`）。如果 Unity 安装在自定义盘符或路径，可设置环境变量 `WINC_SHADER_DXC_DIR` 指向 `dxcompiler.dll` 所在目录。

#### 2. 克隆插件到 Winc 插件目录
建议直接克隆到 `%APPDATA%\winc\plugins\laevatain.unity`（安装后目录路径不要移动）：

```powershell
git clone https://github.com/firefirefire1/Winc2UnityEx.git "$env:APPDATA\winc\plugins\laevatain.unity"
cd "$env:APPDATA\winc\plugins\laevatain.unity"
```

#### 3. 运行一键初始化脚本
在插件根目录的 PowerShell 中执行 [setup_windows.ps1](setup_windows.ps1)：

```powershell
powershell -ExecutionPolicy Bypass -File .\setup_windows.ps1 -EnableInWinc
```

该脚本会自动完成：
1. 安装 `csharp-ls 0.28.0` 到 `.tools\csharp-ls.exe`；
2. 将插件目录加入当前用户的 `PATH`（让 Winc 能找到 `winc-unity-csharp-lsp.exe` 与 `winc-unity-shader-lsp.exe`）；
3. 在 `%APPDATA%\winc\config.json` 中自动开启 `lsp.enabled`、`plugins.enabled` 和 `plugins.active["laevatain.unity"]`（不加 `-EnableInWinc` 则仅装工具和配 `PATH`）。

#### 4. 重启 Winc 并打开 Unity 工程
1. **完全关闭并重启 Winc**（使新写入的用户 `PATH` 生效）。
2. 确保 Unity 工程根目录已生成 `.sln` 与 `.csproj`（用 Unity 自带的 `Visual Studio Editor` 等包生成即可，**无需安装第三方 Winc 桥接包**；若已安装 `unity-ide-winc` 用于从 Unity 双击跳转 Winc，二者互不冲突可共存）。
3. 用 Winc 打开 Unity 工程根目录，按提示放行 `winc-unity-csharp-lsp` 与 `winc-unity-shader-lsp` 的进程权限，即可在 `.cs`、`.shader`、`.hlsl`、`.compute`、`.cginc`、`.hlsli` 中使用。

#### 5. Windows 常见问题排查
- **提示「在本机登录环境的 PATH 中未找到 `winc-unity-csharp-lsp.exe`」**：确认插件目录已在用户 `PATH` 中，并**彻底关闭重启 Winc**；可新开一个 PowerShell 执行 `where.exe winc-unity-csharp-lsp.exe` 与 `where.exe winc-unity-shader-lsp.exe` 确认能输出插件目录路径。
- **Unity 安装在非 `C:\Program Files` 路径导致没有 Shader DXC 诊断**：设置系统/用户环境变量 `WINC_SHADER_DXC_DIR` 为 Unity 的 `Editor\Data\Tools`（即包含 `dxcompiler.dll` 的目录）后重启 Winc。

#### 6. （可选）在 Windows 上从源码重新编译
仅当你修改了 `shader-lsp/` Rust 源码、`shader-lsp/backend/` 补丁或 [winc_csharp_launcher.rs](winc_csharp_launcher.rs) 时才需要。安装 Rust 工具链（`x86_64-pc-windows-msvc` 或 `x86_64-pc-windows-gnu`）后运行 [build_windows.ps1](build_windows.ps1)：

```powershell
powershell -ExecutionPolicy Bypass -File .\build_windows.ps1 -AddToPath
```

### macOS 构建与安装

```sh
dotnet tool install csharp-ls --version 0.28.0 --tool-path "$PWD/.tools"
git clone https://github.com/ownself/shaderlab-ls.git .local/s0/own
bash build_shader_backend.sh
cargo build --release --locked --manifest-path shader-lsp/Cargo.toml
ln -s "$PWD/winc-unity-shader-lsp" /opt/homebrew/bin/winc-unity-shader-lsp
ln -s "$PWD/winc-unity-csharp-lsp" /opt/homebrew/bin/winc-unity-csharp-lsp
```

已有 shaderlab-ls 仓库时可跳过克隆，运行 `bash build_shader_backend.sh /path/to/shaderlab-ls`（Windows 下运行 `powershell -ExecutionPolicy Bypass -File .\build_shader_backend.ps1 -SourceRepo D:\path\to\shaderlab-ls`）。脚本从固定提交 `dc7c622` 导出临时副本并应用 [shader-lsp/shaderlab-ls.patch](shader-lsp/shaderlab-ls.patch)，构建到 `.tools/ownself/`。补丁包含语义 token 隔离、字段悬停快路径和按文档宏环境（`shaderlab.setDocumentMacros`）等 Winc2Unity 专用改动；`winc-unity-shader-lsp` 与 `.tools/ownself/` 按同一版本配套构建与发布，不针对其他 ownself 版本做兼容。环境变量 `WINC_SHADER_OWNSELF` 仅用于调试时显式指定包含同一补丁的 ownself 构建。

Shader 代理只发布 Unity DXC 诊断，初始化时关闭语义后端的重复诊断。当前上下文启用关键字会以 `definedMacros` 形式按文档同步给 ownself，未启用关键字按 ownself 编辑器关闭环境处理；切换变体、上下文或关闭文档时同步更新或清理，不会遗留到其他文档。

macOS 上将仓库绝对路径加入 Winc 配置的 `plugins.dev` 后重新打开 Winc，按提示确认工作区的进程权限，即可通过 [plugin.json](plugin.json) 加载插件。插件声明的命令 `winc-unity-shader-lsp` 与 `winc-unity-csharp-lsp` 需要位于 Winc 可见的 PATH 中（示例使用 `/opt/homebrew/bin`，可按实际环境调整）。已有用户级 C# 命令时，该命令优先。
