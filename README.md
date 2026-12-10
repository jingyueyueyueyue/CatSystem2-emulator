# CatSystem2 Emulator

基于 Rust 重新实现的开源 **CatSystem2** 视觉小说引擎，支持 **Windows** 与 **Android** 平台。

只需要自备游戏本体目录，播放器即可直接读取游戏内的脚本、图片、音视频与 `.int` 封包文件并运行。**本仓库与安装包均不内置任何游戏资源。**

## 主要特性

- **原版引擎还原**：支持常见的 CatSystem2 剧本（`.cst` / `.fes` / `.kcs`）、图像与动画（HG3、ANM、粒子特效、E-mote 动态立绘）、音频与视频播放（Android 端集成 FFmpeg 解码），以及游戏内设置、历史记录、鉴赏和存读档功能。
- **灵活的汉化与语言切换**：
  - 在游戏根目录放入 `cs2-localization.json`，即可按顺序优先加载外挂汉化封包（支持 `cp932` / `gbk` / `utf8` 编码），无需替换原版游戏文件。
  - Android 端在游戏库长按游戏即可切换语种：**自动**、**日语原文** 或 **本地汉化**。
  - 内置《尚有佳蜜伴恋心》与《ツナバン らぶみくす》等作品的汉化包转换工具（位于 `scripts/convert/`）。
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
  - 热路径对比可运行 `python -B -X utf8 scripts/analysis/benchmark_hotpath_optimizations.py`；脚本归档样本并自动删除本次编译目录。2026-12-03 的前后数据保存在本地报告 `reports/hotpath_optimization_20261203.md`。
  - GPU 与真实游戏帧对比：`python -B -X utf8 scripts/analysis/benchmark_render_regressions.py --label after --scene-thread 0`。使用相同 `perf` 优化配置构建，测量前检查没有编译进程；游戏样本与有 GPU 完成栅栏的专项压测分别记录，日志、隔离存档及截图归档至 `archive/2026-12/20261203_render_regression_benchmark/`。实测数据保存在本地报告 `reports/render_regression_optimization_20261203.md`。
  - 正式交互宿主默认在当前帧完成场景绘制后发布画面；可用 `CS2_ASYNC_RENDER_THREAD=1` 显式选择渲染工作线程，该模式也在返回完成前安装本帧。混有 CSS／MDL／Effekseer 的场景自动使用现有精确 GPU 计算格式，常规 Plane、文字与 E-mote 随同一格式绘制。
  - Android 配对性能构建使用 `scripts/build/build_android_render_regression.py`：通过 `--before-source`／`--after-source` 指定两份 Rust 源码，`--media-apk` 指定可复用的媒体库 APK，`--output` 指向日期归档目录，`--cache` 指向 ASCII 编译目录。两版使用同一 Java／JNI 宿主和 FFmpeg 库，以 `release` 编译 Rust；设备采样入口为 `scripts/analysis/sample_android_render_regression.py`，测试使用独立存档。用 `scripts/analysis/compare_android_render_regression.py` 合并已呈现帧与未换画面的逻辑 tick，并按双方共有的逻辑帧比较；主线程与后台 worker 耗时分别报告，避免旧画布呈现掩盖后台开销。
  - Android 剧情性能复跑使用 `scripts/analysis/sample_android_render_regression.py` 的 `--game-dir` 和 `--checkpoint`，用 `--checkpoint-seconds <标签> 605` 测量持续十分钟的窗口。`compare_android_render_regression.py --checkpoint <标签>` 对比实际呈现时间戳、逻辑步进和 GPU 工作量。更换 Java／JNI 时，分别打包各自配套的宿主和 ARM64 核心。结果保存在本地报告 `reports/all_scene_60fps_20261203.md`。
- **后台系统功能回归**：复用带 `build.json` 的 perf 集成回放器，交互和存档测试使用独立的回放档案。
  ```powershell
  python -B -X utf8 scripts/analysis/run_pc_system_features.py --player <story_replay.exe 的绝对路径> --jobs 2
  ```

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

## 项目目录

- 2026-12-10：平面场景捕获在深度索引完整后复用注册关系，不再每次构造额外 `BTreeSet`；首次绘制、读档恢复及重新注册仍通过旧集合同步路径重建索引，隐藏、重显和深度排序语义不变。`plane_native::unit_canvas_plane_tests::draw_order_index_matches_legacy_registration_lifecycle` 对拍 80 轮生命周期；显式配对基准在 2048 个平面、200 轮交替调用下，中位数 303.3→197.4 µs、P95 318.1→210.0 µs。条件与结果见 `reports/plane_order_performance_20261210.json`，微基准不换算为 FPS；完整核心测试为 474 passed／0 failed／52 ignored。

- 2026-12-10：共用 FES 图片在 PL 引用没有对应的已声明平面时继续提交到所属列表；`PRI` 只在整组初始化时按 bank 递增，显式数组项保持脚本给出的值，修复《灰色的果实》CG 大图黑屏及《灰色的迷宫》“游戏开始”被背景覆盖。`scripts/analysis/test_gallery_regression.py` 已接入 Windows／Android 构建入口。调查脚本、日志及画面归档于 `archive/2026-12/20261210_grisaia_gallery_repair/`，详细验证和未定位的视频黑屏见 [修复记录](reports/grisaia_gallery_repair_20261210.md)。

- 2026-12-09：Android AAudio 输出遇到 `AAUDIO_ERROR_DISCONNECTED (-899)` 时，由原 PCM 工作线程关闭旧流并重建当前路由，按最后确认的设备帧位置续播有界队列，保留暂停状态和音频时间线。`scripts/analysis/test_android_audio_disconnect.py` 与同目录的 Rust 故障注入夹具覆盖播放、部分写入、暂停、启动确认、反复断连、队列上限和停止清理，已接入 Android 正式构建入口。修前源码、测试与构建记录归档到 `archive/2026-12/20261209_aaudio_disconnect/` 及同月日期目录。

- 2026-12-09：共用 FES 控件按绑定 PLANE 的 VRAM 区域提交滑块、滚动条和图像窗口，保留原生显式偏移，并支持运行时重新绑定与第零 bank。已读颜色读取 `startup.xml` 的 `GAME/read/color`、`GAME/read/enable`，旧播放器生成的白色 `MESSAGE/read_color` 不再覆盖游戏定义。专项验证 `scripts/analysis/test_text_menu_regression.py` 已接入 Windows／Android 正式构建入口，覆盖像素位置、裁剪、滑动、配置导出和保存重载；调查及平板截图归档于 `archive/2026-12/20261209_text_menu_repair/`。译文和游戏资源未变更。

- 2026-12-08：共用播放器 `transition_native.rs` 补齐类型 29/30/31，`transition_messages.rs` 按已验证的包装器区分 252/263 消息族，`transition_state.rs` 保留 26～31 的工作像素、局部偏移及拥有的命令记录。原版 67 组像素校验值位于仅测试编译的 `transition_reference.rs`；`scripts/analysis/test_transition_regression.py` 已加入 Windows／Android 构建前置。原 PE 静态反汇编、72 项隔离函数验证、修前源码与首轮失败日志归入 `archive/2026-12/20261208_transition_repair/`；每次回归另写同月日期目录和 `reports/transition_regression.json`。没有变更译文、游戏资源或存档。

| 目录 | 说明 |
| --- | --- |
| `simulator/crates/` | Rust 引擎核心（格式解析、脚本虚拟机、运行时、渲染器、桌面与 Android 桥接） |
| `simulator/crates/player/` | Windows、Android 与 CLI 共用的播放器核心、子系统及逻辑／渲染线程边界；维护契约见 [架构说明](simulator/ARCHITECTURE.md) |
| `simulator/android/` | Android 应用界面、游戏库与播放宿主 |
| `scripts/build/` | Windows 与 Android 构建脚本 |
| `scripts/convert/` | 游戏资源与汉化补丁转换脚本 |
| `scripts/analysis/` | PC 自动化回放测试、Android 性能分析与静态检查脚本 |
| `reports/` | 架构维护说明、优化决策、实测数据对比与回归结果 |
| `archive/` | 按月与日期归档的临时检查产物、字体来源、构建和采样日志及已停用编译缓存。60 FPS 同设备数据位于 `archive/2026-12/20261203_all_scene_60fps/` |
| `localization/sengokux/` | 《战国恋姬 X》的模拟器汉化封包和加载清单 |
| `localization/sengokuex1/` | 《战国恋姬 EX 壹 ～奥州的独眼龙篇～》的模拟器汉化封包、加载清单和分享压缩包 |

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

## Save storage validation (2026-12-09)

- `scripts/analysis/test_save_storage_regression.py`: compact runtime saves, atomic legacy migration on read/list, native CSS and portable object graph cold recovery; required by Windows and Android build workflows. Read-only directories retain the legacy file and retry migration on a later read.
- Evidence and source snapshots: `archive/2026-12/*_save_storage_regression/`; no game copies are produced.
