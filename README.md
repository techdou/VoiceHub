<p align="center">
  <img src="src/assets/voicehub.svg" width="72" height="72" alt="VoiceHub" />
</p>

# 声枢 VoiceHub

[![CI](https://github.com/techdou/VoiceHub/actions/workflows/ci.yml/badge.svg)](https://github.com/techdou/VoiceHub/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/techdou/VoiceHub)](https://github.com/techdou/VoiceHub/releases)

声枢是 Windows 上的语音输入工作区。按住小米蓝牙遥控器的语音键说话，松手后即可把识别结果填入当前输入框。也可以直接使用电脑麦克风和键盘快捷键。

当前源码内嵌 SayIt 0.2.5，提供本地和云端语音识别（ASR）、AI 整理、热词、文字替换和历史记录。内嵌模式直接接收遥控器音频，无需另装 SayIt 或虚拟声卡。

[下载 Windows 安装包或便携版](https://github.com/techdou/VoiceHub/releases/latest) · [反馈问题](https://github.com/techdou/VoiceHub/issues)

| 设备连接 | 按键映射 |
| --- | --- |
| ![选择遥控器与语音工具](site/assets/connection.png) | ![遥控器按键与动作配置](site/assets/buttons.png) |

## 安装与首次使用

需要 Windows 10 1809 或更高版本（x64）和 Microsoft Edge WebView2 Runtime。使用遥控器时需要支持低功耗蓝牙（BLE）的适配器。目前按小米蓝牙遥控器 2 Pro（RC003）校准，其他型号的支持情况取决于设备与固件。

1. 从 Releases 下载 x64 安装包，或将便携 ZIP 完整解压后运行。便携版需要随包附带的 DLL 和资源目录。安装包包含的功能以对应发行说明为准。
2. 使用遥控器时，先在 Windows 蓝牙设置中配对，再到声枢的「设备连接」页刷新并选择设备。语音工具选「声枢内嵌引擎」。
3. 打开「语音引擎」，选择本地、云 API 或服务器模式。使用本地模式时，先下载模型或加载已有的 GGUF 模型。 更换模型目录时，仅复制带有匹配下载记录的内置模型，原文件保留，目标中已有的同名目录会跳过。请预留足够的磁盘空间。
4. 遥控器接入后，可在「设备连接」页运行「测试音频链路」。使用电脑麦克风时，在设置中选好输入设备和「按住说话」快捷键。
5. 聚焦要输入的编辑框，按住语音键或快捷键说话，松手后检查结果。

关闭主窗口会收进托盘。更换版本或完全停止应用时，从托盘菜单退出。

## 语音识别与整理

| 模式 | 配置方式 |
| --- | --- |
| 本地 | 下载内置模型或选择 transcribe.cpp 支持的语音识别 GGUF 文件。可选择计算后端和显卡。 |
| 云 API | 添加豆包、千问、小米、Groq、OpenAI、Google Gemini、OpenRouter 等服务档案，按供应商要求填写模型和凭据。 |
| 服务器 | 在客户端填写自部署 SayIt 服务地址。服务端需要另行部署。 |

自部署服务若提供 OpenAI 兼容接口，也可在云 API 模式新建「OpenAI 兼容」档案。接口地址可以填基础地址（例如本机的 `http://127.0.0.1:8000/v1`），也可以填完整端点。客户端会探测转写或对话协议，模型和鉴权按实际服务填写。云端识别测试会发起请求，可能产生供应商费用。

AI 整理可单独开关。开启「上下文感知」后，可以选中文字再说出总结、解释或翻译指令。可编辑选区中的结果会尝试替换原文。只读内容的结果会显示在悬浮卡片里。

## 遥控器与故障排查

- 「按住说话」默认使用遥控器蓝牙音频直传。「免提」按一下开始、再按一下结束，使用电脑麦克风。
- 「按键映射」支持 RC003 的触摸板上、下、确认，主页、菜单、左、右、TV 和电源键，可为单击、双击或长按配置动作。遥控器的音量加减键和返回键在当前 Windows 输入路径中不可映射。
- 语音键在系统中表现为 F5。启用 F5 拦截时，遥控器在线期间也会拦截键盘 F5。需要恢复键盘 F5 时，可在「设备连接」中关闭该选项。
- RC003 固件单次语音流约 60 秒。实验性长录音会尝试重连蓝牙音频，蓝牙直传模式的整段录音上限为 5 分钟。
- 没有音频时先看连接状态和电平，再检查麦克风与识别模型。使用外部语音工具兼容模式时，还需检查 VB-CABLE 端点与工具快捷键。
- 识别成功但未填入文字时，检查当前输入框的焦点和权限。安全输入框及管理员权限窗口可能限制模拟输入。

按键统计只记录已选遥控器的可识别输入。语音统计记录录音会话数和时长，历史页可查看实际识别结果。

## 数据与隐私

| 数据 | 位置或去向 |
| --- | --- |
| 遥控器配置、使用统计和宿主日志 | `%APPDATA%\app.soundbridge.windows\` |
| 语音设置、历史、录音和默认模型 | `%LOCALAPPDATA%\app.soundbridge.windows\sayit\` |
| 云端识别、服务器识别和 AI 整理 | 按所选模式将音频或文本发送到配置的服务。即使使用本地识别，打开云端 AI 整理仍会发送文本。 |
| WebDAV 备份 | 启用后，所选数据会上传到配置的 WebDAV 服务。 |

API 密钥应在应用设置中填写。配置导出、数据库、录音和诊断包可能包含凭据或个人信息。分享反馈时请提供应用版本、复现步骤和脱敏后的必要片段。公开截图应使用示例数据或经脱敏的界面。

持久数据库暂时打不开时，应用使用临时库，并暂停保留期清理、导入和备份。数据库损坏时，应用会保留主库及关联的预写日志（WAL）。归属不明的 WAL 会单独保存。

## 从源码构建

在 Windows x64 上准备 Node.js 22、pnpm 11、Rust stable（MSVC 工具链）、Visual Studio 2022 C++ Build Tools、Windows SDK 和 CMake 工具组件。首次构建会编译原生语音识别依赖。

```powershell
git clone https://github.com/techdou/VoiceHub.git
cd VoiceHub
pnpm install --frozen-lockfile
pnpm build
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/build-native.ps1 -Action build -Standalone
.\target\debug\voicehub-app.exe
```

`-Standalone` 把前端资源嵌入可执行文件。开发时可在一个终端运行 `pnpm dev`，然后在另一个终端去掉 `-Standalone` 构建并启动桌面端。前端依赖 Tauri 原生接口，请在桌面应用中验证完整流程。

### 测试和打包

```powershell
pnpm test
pnpm build
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/build-native.ps1 -Action test
cargo clippy --workspace --all-targets --locked
```

也可运行 `scripts/ci-preflight.ps1` 依次检查依赖、前端、原生测试和独立应用构建。发布构建使用 `scripts/build-release.ps1`，在 `artifacts/` 生成 NSIS 安装包、便携 ZIP 和校验文件。传入 `-SkipInstaller` 可只构建便携版。默认构建支持 CPU 推理，Vulkan 是可选的构建能力。

## 仓库目录

| 路径 | 内容 |
| --- | --- |
| `src/` | Vue 遥控器工作区、界面资源和前端契约测试 |
| `src-tauri/` | Tauri 桌面宿主、托盘、命令路由和硬件配置存储 |
| `crates/voicehub-core/` | 遥控器协议、音频解码、手势、映射与统计 |
| `crates/voicehub-windows/` | Windows 蓝牙、原始输入、按键注入和音频接口 |
| `vendor/sayit/` | 内嵌语音工作区、原生识别运行时和上游归属信息 |
| `public/`、`site/` | 应用静态资源与公开落地页 |
| `scripts/`、`.github/workflows/` | 构建、打包、集成核验和持续集成 |
| `docs/`、`refs/` | 本地内部资料与参考检出 |
| `artifacts/`、`output/`、`dist/`、`target/` | 本地构建、测试和发布产物 |

仓库保留源码、运行资源、测试、依赖锁文件、公开 README 和必要的许可与归属文件。内部文档、开发工具配置、凭据、模型缓存和本地应用数据由 [`.gitignore`](.gitignore) 排除。提交前请检查暂存区。

## 许可证

组合应用按 [AGPL-3.0](vendor/sayit/LICENSE) 分发。原声桥硬件模块保留 [GPL-3.0-only](LICENSE) 声明。上游版本与改动详见 [SayIt 集成说明](vendor/sayit/UPSTREAM.md)，其他依赖见 [第三方声明](THIRD_PARTY_NOTICES.md)。小米遥控器和 VB-CABLE 为各自权利方的产品。
