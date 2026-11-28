<p align="center">
  <img src="src/assets/voicehub.svg" width="80" height="80" alt="VoiceHub Logo" />
</p>

# 声枢 VoiceHub

[![CI](https://github.com/techdou/VoiceHub/actions/workflows/ci.yml/badge.svg)](https://github.com/techdou/VoiceHub/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/techdou/VoiceHub)](https://github.com/techdou/VoiceHub/releases)

声枢是面向 Windows 的语音输入工作区，整合原声桥的蓝牙遥控器与按键映射，以及内嵌 SayIt 0.2.5 的录音、识别、云供应商体系、AI 整理和文本填入功能。默认直接传输遥控器音频，无需运行独立 SayIt，也无需安装虚拟声卡。

```text
遥控器语音键 → 蓝牙音频 → 声枢录音会话 → 本地或第三方 ASR → 当前输入框
遥控器按键   → 设备来源校验 → 按键统计与自定义映射
```

## 界面预览

| 主工作区 | 按键映射 |
| :---: | :---: |
| ![主工作区](site/assets/home.png) | ![按键映射](site/assets/buttons.png) |

## 功能

- 本地 GGUF 语音模型：内置模型下载、已有模型目录、自定义模型文件路径、加载验证、语言与加速器选择；多显卡机器可指定识别用的显卡，启动即按所选显卡预热，不再反复重载。
- 云识别供应商：豆包、千问、小米、Groq、OpenAI、Google Gemini、OpenRouter 一家平台一份档案，模型从下拉选择，一把密钥覆盖同家全部模型；自填地址的「OpenAI 兼容」通道自动探测转写（transcriptions）与对话（chat）两种协议，豆包等对话端点与自部署服务均可直连。
- 划词讲解：开启「上下文感知」后，选中一段文字按住语音键下指令（总结、解释、翻译等），可编辑选区由 AI 直接改写；网页等只读内容则弹出悬浮窗 Markdown 卡片，原文不动。
- SayIt 语音设置：麦克风与快捷键、服务器连接、AI 服务与指令、热词、替换规则、历史重识别、收藏、导出和备份。
- 自愈：本地数据库损坏时，主库和写入日志（WAL）一起归档。中断的归档会在下次启动时续做，归属不明的 WAL 单独保留。数据库暂时打不开时使用临时库，跳过保留期清理并暂停导入和备份。主窗口崩溃或未能创建时自动重载或重建，键盘钩子被系统摘除后自动装回。本地模型识别长录音时按停顿分段，显卡出错时本次改用 CPU。
- 悬浮窗与窗口：录音波形可自定义配色；窗口收进托盘后降低主界面的内存占用，从托盘打开时恢复并解除最小化；「跟随系统默认」麦克风时跳过虚拟声卡。
- 独立声枢 Logo、统一工作区和主题。应用生命周期由声枢管理，不使用独立 SayIt 的自动更新器。
- 遥控器语音输入：音频解码、增益调节、电平显示与会话历史。
- 按键映射：RC003 实有 9 键（触摸板上/下/确认、Home、菜单、左、右、TV、电源）绑定快捷键、媒体控制、音量、打开应用、删除整行等动作，支持单击、双击和长按；返回/音量±在 Windows 用户态不可达，不参与映射。
- 按键映射改动即时保存生效，无需手动点保存；内置"删除整行"（Home → Shift+End → Backspace）等编辑动作，音量键同样支持双击 / 长按槽（如"音量减单击退格、双击删整行"）。
- 使用统计：按键次数、语音会话数、累计时长、最长单次时长，支持今日、本周、近 7 天和全部范围。
- 连接与音频自检、虚拟声卡安装引导、托盘常驻和可选开机自启。
- 语音触发（录音键模式）：录音键可选"按住说话"（蓝牙音频直传，默认）或"免提"（按一下开始、再按结束，经电脑麦克风收音）；改动随设备连接页保存即时生效。
- F5 拦截：遥控器语音键在系统层是 F5，声枢在遥控器在线期间拦截全部 F5（含键盘 F5），防止语音键漏出刷新网页丢失输入框内容；可在连接页关闭（关闭后仅靠录音会话窗口兜底），刷新网页用 Ctrl+R 不受影响。

## 环境要求

| 项目 | 要求 |
| --- | --- |
| 操作系统 | Windows 10 1809 或更高版本，x64 |
| 蓝牙 | 支持低功耗蓝牙（Bluetooth Low Energy，BLE）的适配器 |
| 遥控器 | 小米蓝牙遥控器 2 Pro（RC003，按键链路按真机实测校准）；其他型号未验证 |
| 窗口运行环境 | Microsoft Edge WebView2 Runtime |
| 音频桥接 | 内嵌模式无需虚拟声卡；外部输入法兼容模式需要 VB-CABLE |
| 文字识别 | 内嵌本地模型、第三方 API、自部署服务器，或外部输入法兼容模式 |

自定义本地文件必须是 transcribe.cpp 支持的语音识别 GGUF，不能把任意聊天模型或 ONNX 权重直接当作 ASR 加载。其它模型可通过本机 OpenAI 兼容服务接入。

## 安装与使用

1. 从 [GitHub Releases](https://github.com/techdou/VoiceHub/releases) 获取已发布的安装包或便携版。主分支的新修复可能尚未包含在旧安装包中，也可以按下文从源码构建。
2. 在 Windows 蓝牙设置中配对遥控器，在“设备连接”页选择设备，语音工具选择“声枢内嵌引擎”并保存。
3. 在“语音引擎”选择本地模式，下载模型或选择已有 GGUF 文件并点击“加载并启用”。
4. 使用第三方或本机服务时，选择云 API 模式，按平台添加服务档案（自部署或豆包等对话端点选「OpenAI 兼容」自填地址），填写模型与密钥。
5. 在设备连接页点击“测试音频链路”，确认端点与识别链路工作正常。
6. 聚焦目标输入框，按住遥控器语音键说话，松开后检查文字输入结果。

### 云识别服务与 OpenAI 兼容通道

在“云 API 模式”新建服务档案。官方供应商（豆包、千问、小米、Groq、OpenAI、Google Gemini、OpenRouter）只需填写 API Key，模型从下拉列表选择；「OpenAI 兼容」通道自填接口地址，面向自部署服务与豆包等对话端点：

| 字段 | 示例 / 要求 |
| --- | --- |
| 接口地址 | `http://127.0.0.1:8000/v1`，也可填写完整的接口 URL |
| 模型名称 | 服务实际支持的模型标识，例如 `whisper-1`；对话端点填写音频模型名 |
| API Key | 服务要求鉴权时填写；无鉴权的本机服务可留空 |

通道会自动探测对方使用转写协议还是对话协议：转写协议下客户端将音频封装为 WAV，通过 multipart `POST` 提交 `file`、`model` 和 `response_format=json`，服务需返回包含 `text` 字段的 JSON，例如：

```json
{"text":"识别出的文字"}
```

对话协议（豆包等 chat 端点）开箱即用，无需手动选择协议。基础地址会自动补齐对应协议的路径，完整接口地址不会重复追加；两种协议都不支持的服务无法通过本通道接入。旧版「自定义 ASR / OpenAI 兼容」配置升级后自动迁移为 OpenAI 兼容档案，地址、模型与密钥原样保留。

内嵌模式不需要配置 SayIt 联动快捷键；外部输入法兼容模式仍使用虚拟声卡和其原有快捷键。

语音配置保存在 `%LOCALAPPDATA%\app.soundbridge.windows\sayit`，原硬件配置路径不变。独立 SayIt 的数据和密钥不会自动复制，可使用设置中的备份导入。自定义模型直接读取原文件，不复制或删除模型权重。

在“按键映射”页配置遥控器动作。关闭“启用按键映射”可以停止声枢执行映射，但不会关闭遥控器使用统计。

关闭窗口会隐藏到托盘。需要完全停止声枢或更换版本时，请从托盘菜单选择退出，再启动新版本。

便携版须保留可执行文件旁的 DLL 与 `resources/`，不要仅复制 EXE。没有遥控器时，可在设置中选择电脑麦克风和录音快捷键。

## 统计范围与设备隔离

- 按键统计基于已识别的遥控器按下事件；一次长按或双击的动作触发数不等于物理按下次数。
- 输入来源必须是当前选中遥控器对应的蓝牙 HID（人机接口设备），通过设备路径和蓝牙地址校验后才进入统计与映射。
- 普通鼠标、键盘和未选中的设备不计入遥控器按键统计。仅厂商品牌相同不构成匹配条件。
- 语音统计记录会话数与时长，不代表识别字数、识别准确率或识别成功次数。
- 旧版误计的数据不会被自动回溯修正，升级保留已有统计和历史。

## 数据与隐私

为兼容已有配置，应用标识仍为 `app.soundbridge.windows`。硬件配置、统计、会话历史和宿主日志保存在本机：

```text
%APPDATA%\app.soundbridge.windows\
  settings.json
  statistics.json
  history.jsonl
  logs\
```

内嵌语音设置、识别历史、录音及默认模型保存在 `%LOCALAPPDATA%\app.soundbridge.windows\sayit\`。API 密钥保存在本机设置中，配置导出或备份可能包含凭据。请妥善保管，不要提交到 Git 或公开分享。

声枢不主动上传这些使用记录。配置和日志可能包含设备标识、前台应用名称等本地信息；提交问题报告前应先脱敏，不要直接上传整个数据目录。云端识别会将录音发往所配置的服务，AI 整理会将文本发往所配置的 AI 服务，启用 WebDAV 备份时会上传所选择的备份数据。

安装虚拟声卡需要下载第三方安装包，语音输入软件也可能联网或向其服务商发送音频与文本。请根据所选工具的设置和隐私政策判断数据去向。

## 从源码构建

准备 Rust stable（MSVC 工具链）、Visual Studio 2022 C++ Build Tools、Windows SDK、Node.js 22+ 和 pnpm。安装 C++ 桌面开发与 CMake 工具组件。首次构建会编译本地推理依赖并下载所需资源。

```powershell
git clone https://github.com/techdou/VoiceHub.git
cd VoiceHub
pnpm install --frozen-lockfile
pnpm build
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/build-native.ps1 -Action build -Standalone
.\target\debug\voicehub-app.exe
```

`-Standalone` 将前端资源嵌入应用，可脱离 Vite 启动。构建脚本负责初始化 MSVC、CMake 与本地推理库的构建环境。

### 开发与验证

前端热更新需要两个终端。第一个运行 `pnpm dev`；第二个执行以下命令，生成使用开发服务器的原生应用：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/build-native.ps1 -Action build
.\target\debug\voicehub-app.exe
```

默认开发地址为 `http://localhost:5173`。网页依赖 Tauri 原生接口，应通过桌面应用验收。

运行测试与前端构建：

```powershell
pnpm test
pnpm build
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/build-native.ps1 -Action test
```

也可执行 `scripts/ci-preflight.ps1`，依次检查依赖安装、前端构建、前端测试、原生测试和独立应用构建。重新编译前先退出正在使用目标目录 DLL 的应用实例。

### 发布构建

```powershell
# NSIS 安装包及便携 ZIP，附 SHA-256 校验文件
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/build-release.ps1

# 只生成便携版
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/build-release.ps1 -SkipInstaller
```

发布构建通过 Tauri CLI 打包前端资源。可执行文件位于 `target/release/`，NSIS 安装包位于 `target/release/bundle/nsis/`。整理后的发行产物位于 `artifacts/`，不纳入源码版本控制。GPU 加速为可选构建能力，需要匹配的工具链、后端与驱动；默认构建支持 CPU 推理。

## 目录结构

```text
.github/         持续集成工作流（前端测试、原生测试与构建）
crates/
  voicehub-core/    协议、音频解码、手势、映射与统计逻辑
  voicehub-windows/ 蓝牙、原始输入、按键注入与 Windows 音频接口
src/             硬件设置的 Vue 页面、共享资源与测试
vendor/sayit/
  frontend/      内嵌语音工作区与前端测试
  native/        识别、模型、文本输入、存储与原生测试
  LICENSE        上游许可证
  UPSTREAM.md    上游版本与修改归属声明
src-tauri/       桌面应用编排、命令、托盘及持久化
public/          应用静态资源
site/            GitHub Pages 落地页与界面截图
scripts/         构建与验证脚本
README.md        公开使用说明
LICENSE          项目许可证
THIRD_PARTY_NOTICES.md  第三方声明
```

开发计划与内部文档放在本地 `docs/`，构建产物放在 `artifacts/`，均不纳入版本控制。依赖目录、编辑器与代理配置、录音、模型、数据库、缓存、密钥和证书由 `.gitignore` 排除。README 和许可 / 上游归属说明是公开保留的例外；运行必需的图标和内置测试音频随源码保留。忽略规则不会移除已经提交到 Git 历史中的内容。

## 已知限制与排查

- 不同遥控器型号、固件和 HID 报文格式存在差异，不能保证所有实体按键均可识别。设备过滤的回归测试不能替代实体遥控器逐键和语音验证。
- 遥控器固件限制单次语音流约 60 秒（实测固件忽略协议级续租命令）。开启"长录音（实验性）"后，超过 60 秒会自动断开并重续蓝牙音频，识别连续不断；若重续失败则在该处正常收尾，松开再按即可继续。
- 按住说话（蓝牙直传）单段录音上限为五分钟。自动化测试不能替代实体遥控器长录音、不同 GPU 或所有云供应商账号的实机验证。
- 文字未填入时，先确认目标输入框已聚焦。管理员权限窗口、安全输入框及特殊编辑器可能限制模拟输入，应结合诊断日志排查。
- 内嵌模式无音频时，先检查遥控器连接状态、电平与所选识别模型。只有外部输入法兼容模式才需要核对 `CABLE Input` / `CABLE Output` 和虚拟声卡占用情况。
- 遇到鼠标操作导致统计增加或额外确认，请先退出旧版声桥并确认运行的是修正版；不要同时运行不同版本。
- `crates/voicehub-windows/examples/check_input_sources.rs` 是只读输入来源诊断工具，可列出设备并显示筛选结果。输出包含设备路径，分享前需要脱敏。

## 许可证与第三方组件

整合后的声枢按 [AGPL-3.0](vendor/sayit/LICENSE) 分发；原声桥硬件模块保留 [GPL-3.0-only](LICENSE) 声明。第三方组件与参考项目见 [第三方声明](THIRD_PARTY_NOTICES.md)。VB-CABLE 为 VB-Audio 的第三方软件，不随本仓库分发。小米遥控器为其所属公司的产品，本项目与小米无隶属关系。
