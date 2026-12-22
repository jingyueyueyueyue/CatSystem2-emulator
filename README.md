# CatSystem2 Emulator

用 Rust 实现的 **CatSystem2** 视觉小说引擎，支持 Windows 和 Android。可以独立运行，也可以在 [Shiori](https://github.com/jingyueyueyueyue/Shiori) 书架中与 Majiro、EntisGLS 游戏一起管理。

只需要自备游戏本体目录，播放器即可直接读取游戏内的脚本、图片、音视频与 `.int` 封包文件并运行。**本仓库与安装包均不内置任何游戏资源。**

## 致谢

感谢 [Boa](https://github.com/boa-dev/boa) 提供 JavaScript 运行环境，[wgpu](https://github.com/gfx-rs/wgpu) 提供图形后端，[fontdue](https://github.com/mooman219/fontdue) 和 [ttf-parser](https://github.com/harfbuzz/ttf-parser) 支持文字绘制，[Lewton](https://github.com/RustAudio/lewton) 与 [FFmpeg](https://github.com/FFmpeg/FFmpeg) 支持音视频播放。

感谢 [KatzeSystem2](https://github.com/Alphaly2K/KatzeSystem2)、[TriggersTools.CatSystem2](https://github.com/trigger-segfault/TriggersTools.CatSystem2) 和 [catsystem-py](https://github.com/trigger-segfault/catsystem-py) 分享的格式资料。这些项目用于研究参考，未链接进播放器。详见[第三方项目与许可](simulator/THIRD_PARTY.md)。

## 主要特性

- **原版引擎还原**：支持常见的 CatSystem2 剧本（`.cst` / `.fes` / `.kcs`）、图像与动画（HG3、ANM、粒子特效、E-mote 动态立绘）、音频与视频播放（Android 端集成 FFmpeg 解码），以及游戏内设置、历史记录、鉴赏和存读档功能。
- **灵活的汉化与语言切换**：
  - 在游戏根目录放入 `cs2-localization.json`，即可按顺序优先加载外挂汉化封包（支持 `cp932` / `gbk` / `utf8` 编码），无需替换原版游戏文件。
  - Android 端在游戏库长按游戏即可切换语种：**自动**、**日语原文** 或 **本地汉化**。
  - 各游戏的汉化封包转换工具属于对应的汉化工程，不在本仓库中；封包编码、字体和加载顺序见下方「外挂汉化配置」。
- **移动端操作与调试工具**：
  - Android 端支持按原比例显示画面、触摸操作、外接键鼠与软键盘，并可通过侧边「游戏控制」面板快速执行右键返回、Esc、Enter、长按 Ctrl 快进、Page Up / Down 翻页及打开游戏内菜单。
  - 支持开启实时性能监控浮窗（显示 FPS、GPU、CPU、内存与功耗）。

## 如何使用

### Android
1. 安装 APK 后，在游戏库中选择存放本地游戏的文件夹（需授予文件访问权限）。
2. 点击游戏封面或卡片即可开始游玩；长按条目可切换「自动 / 日语原文 / 本地汉化」语种模式。
3. 游玩时按 Android 返回键打开「游戏控制」。选择「沉浸全屏」可隐藏状态栏和导航栏，也可在窗口模式下单独切换「隐藏状态栏」。

### Windows
- **直接游玩**：使用构建好的 `cs2-player.exe` 打开游戏目录：
  ```powershell
  cs2-player.exe window "游戏目录路径"
  ```
  游玩时按 F11 切换无边框全屏。
- **手动构建**：
  - 静态维护门禁：`python -B -X utf8 scripts/build/cs2_workspace.py check`。检查共享核心的物理归属、Android 依赖、七领域借用、中性 Scene IR、会话配额、CLI 可选 desktop、诊断隔离及身份登记，生成 `reports/architecture_contract.json`；不启动 Cargo、游戏或设备。Windows／Android 构建和静态快照会自动执行同一门禁。
  - Windows：`python -B scripts/build/cs2_workspace.py build --integration`
  - Android：`python -B scripts/build/android_workspace.py build --integration`
  - 节省硬盘空间：两端构建均可加 `--no-build-cache`，禁用 Cargo 增量编译，使用独立的临时编译目录，并在成功或失败后清理本次目录；Android 同时清理本次 Gradle 暂存目录。产物、日志和 `build.json` 归档保留，已有编译目录、Cargo 下载缓存与经校验的 FFmpeg 缓存保留。下次构建会重新编译。
  - 性能验证使用优化构建：Windows 可运行 `python -B scripts/build/cs2_workspace.py build --integration --release --no-build-cache`；Android 可运行 `python -B scripts/build/android_workspace.py build --integration --profile release --no-build-cache`。Android 默认的 `android-integration` 使用 `opt-level=1`，适合开发迭代；性能对比请选择 `release`，或在前后两次都固定使用 `perf`。
  - 无窗口 CLI 可在 `simulator/` 下运行 `cargo build -p cs2-cli --no-default-features`，直接依赖 CPU 核心，不引入 desktop、winit 或默认 GPU。默认 `desktop-host` 特性保留窗口命令和既有诊断行为；精简构建调用窗口入口会明确提示所需特性。
  - 性能基准入口见 `scripts/tools/benchmark_hotpath_optimizations.py` 和 `scripts/tools/benchmark_render_regressions.py`。真实游戏采样需要本机提供对应资源。
  - 在 `simulator/` 运行 `cargo test --locked --profile perf -p cs2-player-core --features diagnostics,perf-allocations --lib --no-run` 可生成带分配计数的测试程序。两版使用相同测试夹具，在仓库根运行 `python -B -X utf8 scripts/analysis/compare_resource_paths.py --before <旧测试程序> --after <新测试程序> --game <游戏目录> --output <新归档路径>`。可重复指定 `--game` 交替顺序，比较会话初始化、兼容报告、重复 FES 预读和离线宿主封包，自动核对签名和报告各字段。对同一测试程序运行 `scripts/tools/benchmark_render_regressions.py --gpu-player <测试程序> --label <标签> --output-root <归档路径>` 可测同槽重复帧、局部变化、素材重载等七项 DX12 负载。
  - 正式交互宿主默认在当前帧完成场景绘制后发布画面；可用 `CS2_ASYNC_RENDER_THREAD=1` 显式选择渲染工作线程，该模式也在返回完成前安装本帧。混有 CSS／MDL／Effekseer 的场景自动使用现有精确 GPU 计算格式，常规 Plane、文字与 E-mote 随同一格式绘制。
  - Android 配对性能构建使用 `scripts/build/build_android_render_regression.py`。通过 `--before-source`／`--after-source` 指定源码，`--media-apk` 复用同一份 FFmpeg 库，`--output` 指定日期归档，`--cache` 指定 ASCII 暂存目录，`--cargo-target` 可复用指定目标目录。各版以 `release` 编译 Rust，并打包各自协议签名匹配的 Java／JNI 宿主。`scripts/tools/sample_android_render_regression.py` 使用独立存档采样。`scripts/tools/compare_android_render_regression.py` 合并呈现帧和未换画面的逻辑 tick，按共有逻辑帧比较，分别报告主线程和后台 worker 耗时。
  - Android 剧情性能复跑使用 `scripts/tools/sample_android_render_regression.py` 的 `--game-dir` 和 `--checkpoint`，用 `--checkpoint-seconds <标签> 605` 测量持续十分钟的窗口。`compare_android_render_regression.py --checkpoint <标签>` 对比实际呈现时间戳、逻辑步进和 GPU 工作量。更换 Java／JNI 时，分别打包各自配套的宿主和 ARM64 核心。
- **构建门禁回归**：Windows／Android 构建入口会自动运行 `scripts/tests/` 下的回归（共用转场、FES 图片、存档存储、文字菜单和 Android 音频断连），单项也可以直接运行，例如：
  ```powershell
  python -B -X utf8 scripts/tests/test_transition_regression.py
  ```
  这些回归需要本机的 Cargo 工具链；需要 `games/`、`archive/` 等本机数据的 PC 批量回放和系统功能回归工具不在本仓库中。

### 回放与存档测试

运行 `cs2-player preflight "游戏目录路径"` 可在开局前离线检查 KCS 调用。JSON 中的 `high_risk` 给出脚本、偏移、原生编号、参数字节和判定依据，`review_only` 包含动态调用和宿主表待核项目。先检查 `failed`、`unavailable_archives` 和 `errors` 确认扫描范围。预检结果反映静态候选，实际分支可达性需要回放确认。

`image_import_bindings` 列出已识别的图像导入调用。游戏调用 `ImgImport.kcs` 时可选择 BMP、PNG 或 JPG。默认图片库位于本游戏存档目录的 `imglib` 下，同名文件在确认后替换。取消选择或拒绝覆盖会结束本次导入。Windows 使用文件对话框，Android 使用系统文档选择器。

在 `simulator/` 下执行 `cargo test --locked -p cs2-desktop --no-default-features --features diagnostics --example story_replay`，验证按键、窗口、点击位置和路线终点。测试使用示例旁的最小夹具及基准工具共用的启动输入。

`scripts/tests/test_save_storage_regression.py` 覆盖通用存档压缩、旧格式迁移与冷启动恢复。只读目录中保留旧档，后续有写权限时重试迁移。

## 外挂汉化配置（`cs2-localization.json`）

如需在不覆盖原版资源的前提下加载汉化补丁，可在游戏根目录创建 UTF-8 编码的 `cs2-localization.json`：

```json
{
  "patches": [
    { "archive": "translation.int", "scene_encoding": "gbk" }
  ]
}
```

自动模式优先读取清单内的封包，缺项时继续读取已安装的游戏资源和 `UPDATE` 封包。补丁可用 `font_family` 指定封包内的字族。若安装目录提供 UIF 替字字体及 `uif_config.json`，模拟器也可按其中的字族设置显示游戏自带的汉化。

新的 `cs2-patches.json` 可声明编码、字体、资源路由及绑定精确资源内容的 FES 修正规则；`cs2-compatibility.json` 可声明绑定精确引擎／脚本身份的已实现兼容能力。字段、限制、加载顺序和示例见 [补丁与兼容清单](simulator/COMPATIBILITY.md)，维护边界见 [架构说明](simulator/ARCHITECTURE.md)。

## 目录说明

| 目录 | 说明 |
| --- | --- |
| `simulator/crates/` | Rust 引擎核心（格式解析、脚本虚拟机、运行时、渲染器、桌面与 Android 桥接） |
| `simulator/crates/player/` | Windows、Android 与 CLI 共用的播放器核心、子系统及逻辑／渲染线程边界；维护契约见 [架构说明](simulator/ARCHITECTURE.md) |
| `simulator/crates/desktop/examples/story_route/fixtures/` | 回放控制器单测所需的路线输入 |
| `simulator/android/` | Android 应用界面、游戏库与播放宿主 |
| `simulator/vendor/` | 锁定版本的第三方 Rust 依赖源（fontdue、lewton、ttf-parser、wgpu-hal），说明见 [第三方边界](simulator/THIRD_PARTY.md) |
| `scripts/build/` | Windows 与 Android 的构建、依赖准备和宿主 ABI 生成入口 |
| `archive/2026-12/20261212_cs2_perf/` | 本地性能基线、回放隔离目录、硬件采样与测试日志 |
| `archive/2026-12/20261212_cs2_continuation/` | 本地追加的资源复用、架构重构、事件对齐与全量回归证据 |
| `archive/2026-12/20261212_cs2_review/` | 本地架构复审、同步和异步场景对照、CPU 与 DX12 像素回归、ARM64 库构建日志 |
| `archive/2026-12/20261212_cs2_image_import/` | ImgImport 兼容性修复的隔离存档、预检、原脚本回放与跨平台回归证据 |
| `scripts/analysis/` | Android 输入呈现延迟分析和 `compare_resource_paths.py` 的会话、素材与离线宿主请求对照 |
| `scripts/tests/` | 构建门禁调用的回归测试、静态架构检查和实现清点 |
| `scripts/tools/` | 性能基准、最小采样输入和 Android 采样工具 |
| `docs/` | 开发记录（[CHANGELOG](docs/CHANGELOG.md)） |

`games/`（游戏样本）、`archive/`（日期证据）、`reports/`（报告与收据）、`resources/`（参考资料）和 `localization/`（各游戏汉化封包）只存在于本机，不进入仓库。

## 测试过的游戏

以下为目前已测试的 **20 款游戏**（当前主要通过 Windows 端批量回放与实机验证，其中 **19 款已完整跑通至少一条结局并完成系统存档冷读验证**，1 款推进测试中；Android 真机适配正在持续推进）：

1. ネコぱら vol.3（NEKOPARA Vol.3 Steam 版）
2. Happiness！2 樱花盛典
3. ISLAND（含 Android 真机序章与续读测试）
4. Yukikoi Melt
5. うたてめぐり
6. ここから夏のイノセンス！
7. カミカゼ☆エクスプローラー!
8. ツナバン らぶみくす
9. 尚有佳蜜伴恋心（恋ニ、甘味ヲソエテ）
10. 戦国天使ジブリール
11. 未来ラジオと人工鳩
12. 果つることなき未来より
13. 灰色的乐园 v1（グリザイアの楽園）
14. 灰色的果实（グリザイアの果実）
15. 灰色的迷宫（グリザイアの迷宮）
16. 牛顿与苹果树
17. 白昼夢の青写真
18. 祝福のカンパネラ（已测试章节剧情、战斗、鉴赏与自动存档，结局推进中）
19. 突然之间发现我已恋上你
20. 秘密游戏：反叛（汉化版 A 线）

> 另包含 CatSystem2 官方引擎示例 `cs2_full_v401`（用于启动、基础存读档与设置项回归测试）。
