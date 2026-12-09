# 灰色系列鉴赏与标题显示修复（2026-12-10）

本次提交修复两项已定位的共用 FES 行为。《迷宫》《乐园》Android 视频黑屏尚未定位；用户要求在未找到原因时提交已完成的代码并结束调查，故本次不打包 APK。

## 已修复

- 《果实》`cgview.fes` 声明 `PLANE pl[4]`，但把大图 `cg` 绑定到 `pl[5]`。资源本身可以解码。旧的 `driver_media_draw_options` 遇到缺失平面直接返回 `None`，跳过整张图片。现在只在存在平面时应用 VRAM 与裁剪；不存在的引用保留所属列表的图像绘制。专项测试用真实 FES 初始化并检查输出像素。
- 《迷宫》`img_bgi[3] PRI 503` 被错误地再次加上 bank 3，实际绘制优先级成为 526，与 `btn_d[0] PRI 506` 的 526 相同；整屏背景随后覆盖“游戏开始”。原版只有未指定 bank 的整组初始化才按 bank 递增。现在把该条件从初始化目标传给运动属性处理，覆盖 IMAGE、BUTTON、PLANE 以及共用调用方。专项测试同时验证整组递增和显式 bank 不递增。
- 新增 `scripts/analysis/test_gallery_regression.py`，纳入 Windows 和 Android 构建入口，后续构建自动运行两个专项断言。

## 验证范围

- `cargo test --locked -p cs2-player-core --no-default-features --profile playthrough --lib gallery_ -- --nocapture`：6 项通过、0 失败；安装游戏诊断测试默认忽略，使用后已移出正式源文件并归档。
- 对已安装游戏采用独立存档，未修改用户存档或原始游戏封包。CG 缩略图界面已从正常启动路径进入；缺失平面绘制由专项像素断言验证。
- 《迷宫》完整启动探针 1 项通过，截图已目视确认 `はじめから`（游戏开始）正常显示。原始截图为 `archive/2026-12/20261210_grisaia_gallery_repair/full_灰色的迷宫_title.png`。
- 媒体生命周期检查 29 项通过；运动属性检查 3 项通过、3 项依赖安装资源的测试忽略。两个新增测试包含于前述 gallery 和生命周期检查，数量不作去重合计。
- Windows 主入口静态架构检查通过，新增 unwrap/panic 待审核项为 0。Windows／Android 构建脚本和新增回归脚本的 Python AST 语法检查通过；未执行完整 APK 构建，新增 Python 回归入口未单独触发编译，其调用的 Rust 专项测试已直接运行通过。
- 以上日志保存在日期归档目录；本次提交的源码需后续重新构建后才能用于实际播放器。

## 视频黑屏仍未定位

Windows 的正常脚本播放路径中，《迷宫》《乐园》的影片可以显示。在 Windows 编译与 Android 相同的 `cs2_media.c`，使用固定 FFmpeg 8.0.2，通过回调直接读取、解密原始 `movie.int`，不提取整部影片。三作分别以 video-only 和 audio-only 方式解码，均得到有效 RGBA、单调视频 PTS 和 PCM 音频；《迷宫》《乐园》的最初黑帧之后有正常画面。

本机夹具只验证适配代码和媒体数据，不代表 Android ARM64 实机、AAudio、GPU 或画面提交已通过。当前无已连接 Android 设备，无法确认设备端实际症状；因此没有为视频问题加入推测性修改，也不将其报告为修复。

## 分类与清理

一次性 Rust 探针从正式源文件移出；资源调查和原生解码探针移到 `archive/2026-12/20261210_grisaia_gallery_repair/`，探针文件名前加日期。正式回归脚本位于 `scripts/analysis/`。本次没有更改译文，没有创建游戏备份。

已删除 `simulator/target`、`simulator/crates/player/target`、项目内 Gradle／Kotlin／Android build 目录、分析和构建脚本的 Python 缓存，以及本次使用的 `D:/cs2-gallery-repair-20261209`、`D:/cs2-native-media-20261210` 临时构建目录。合计删除逻辑文件大小 **49,574,039,944 字节，约 49.57 GB（46.17 GiB）**；这是文件大小统计，不等于磁盘实际回收空间。清理前确认没有相关编译进程，逐个验证路径及重解析点，清理后所有指定目录均不存在。原有归档安装包、诊断日志与截图保留。

清理回执为 `archive/2026-12/20261210_grisaia_gallery_repair/20261210_cleanup.json`，清理脚本也直接归档于同目录；没有在根目录遗留临时脚本。
