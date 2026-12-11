# 开发记录

按日期记录引擎侧的修复与优化。路径以当前仓库布局为准；`archive/`、`reports/` 是仅存在于本机的证据目录，
「私有工作台」指不属于公开仓库的分析脚本和报告。

更早的计划与优化文档（E-mote 线程、快进热路径、系统功能崩溃恢复等）同样保存在私有工作台。

- **2026-12-11** CST 历史用分段附件增量追加，保存沿用原字节格式。E-mote 把冷模型和预载接入共享优先级队列，现场索引姿态复用光栅。原生文字与 Movie Plane 复用纹理槽，Android 电影生命周期等待后台回执后恢复。Windows 和 Android 源码类型检查、架构契约及 Android 宿主协议静态校验通过。进度、待做项和先前归档产物的验证范围见 `reports/cs2_full_optimization_followup_20261211.md`。

- **2026-12-11** 溢出画布将连续版本的实际变更范围传给 GPU 图集。Packed raster 将参数、种子和图集上传放入同一 encoder，暂存复用按视口计费且上限为 8 MiB。CSTL 按列和正文片段索引，跳过无消费者的场景 SHA-256。Movie Plane 替换通过真实停机及资源探测回执续跑。封包名称种子按需读取 PE 资源，CST、历史、光标及 E-mote 配置复用路由文件句柄。Windows 和 Android 验证以及逐项余量见本地实施台账。

- **2026-12-11** 接入静止场景与设备帧复用、局部 GPU 回读、HG3 按需与并行解码、E-mote 按姿态解码纹理、VM 参数与资源索引复用，以及 Android 呈现和宿主回执优化。驻留图集页按脏矩形上传，CST 参数与 CSS 读档复用现有缓冲，电影 265、266 和 268 通过真实结果恢复交互脚本。常规图片预取、温帧比对和无消费者诊断已移除 SHA-256。需要识别特定引擎、资源变体或便携存档来源时按需计算并复用结果。逐项状态与真机前后对照见本地 `reports/cs2_full_optimization_followup_20261211.md`。构建产物、隔离回放及原始日志归档于 `archive/2026-12/20261211_cs2_optimization/`。本轮 Cargo target 与 Android staging 共移除 30,309,753,241 字节的逻辑文件大小。

- 2026-12-10：平面场景捕获在深度索引完整后复用注册关系，不再每次构造额外 `BTreeSet`；首次绘制、读档恢复及重新注册仍通过旧集合同步路径重建索引，隐藏、重显和深度排序语义不变。`plane_native::unit_canvas_plane_tests::draw_order_index_matches_legacy_registration_lifecycle` 对拍 80 轮生命周期；显式配对基准在 2048 个平面、200 轮交替调用下，中位数 303.3→197.4 µs、P95 318.1→210.0 µs。条件与结果见私有工作台中的 `plane_order_performance_20261210.json`，微基准不换算为 FPS；完整核心测试为 474 passed／0 failed／52 ignored。

- 2026-12-10：共用 FES 图片在 PL 引用没有对应的已声明平面时继续提交到所属列表；`PRI` 只在整组初始化时按 bank 递增，显式数组项保持脚本给出的值，修复《灰色的果实》CG 大图黑屏及《灰色的迷宫》“游戏开始”被背景覆盖。`scripts/tests/test_gallery_regression.py` 已接入 Windows／Android 构建入口。调查脚本、日志及画面归档于 `archive/2026-12/20261210_grisaia_gallery_repair/`，详细验证和未定位的视频黑屏见私有工作台中的修复记录 `grisaia_gallery_repair_20261210.md`。

- 2026-12-09：Android AAudio 输出遇到 `AAUDIO_ERROR_DISCONNECTED (-899)` 时，由原 PCM 工作线程关闭旧流并重建当前路由，按最后确认的设备帧位置续播有界队列，保留暂停状态和音频时间线。`scripts/tests/test_android_audio_disconnect.py` 与同目录的 Rust 故障注入夹具覆盖播放、部分写入、暂停、启动确认、反复断连、队列上限和停止清理，已接入 Android 正式构建入口。修前源码、测试与构建记录归档到 `archive/2026-12/20261209_aaudio_disconnect/` 及同月日期目录。

- 2026-12-09：共用 FES 控件按绑定 PLANE 的 VRAM 区域提交滑块、滚动条和图像窗口，保留原生显式偏移，并支持运行时重新绑定与第零 bank。已读颜色读取 `startup.xml` 的 `GAME/read/color`、`GAME/read/enable`，旧播放器生成的白色 `MESSAGE/read_color` 不再覆盖游戏定义。专项验证 `scripts/tests/test_text_menu_regression.py` 已接入 Windows／Android 正式构建入口，覆盖像素位置、裁剪、滑动、配置导出和保存重载；调查及平板截图归档于 `archive/2026-12/20261209_text_menu_repair/`。译文和游戏资源未变更。

- 2026-12-08：共用播放器 `transition_native.rs` 补齐类型 29/30/31，`transition_messages.rs` 按已验证的包装器区分 252/263 消息族，`transition_state.rs` 保留 26～31 的工作像素、局部偏移及拥有的命令记录。原版 67 组像素校验值位于仅测试编译的 `transition_reference.rs`；`scripts/tests/test_transition_regression.py` 已加入 Windows／Android 构建前置。原 PE 静态反汇编、72 项隔离函数验证、修前源码与首轮失败日志归入 `archive/2026-12/20261208_transition_repair/`；每次回归另写同月日期目录和 `reports/transition_regression.json`。没有变更译文、游戏资源或存档。
