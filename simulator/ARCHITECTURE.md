# 播放器架构与维护契约

## 代码导航

下图箭头指向依赖。宿主和核心之间的调用约定见 [portable_host.rs](crates/player/src/portable_host.rs)，补丁与游戏身份的声明格式见 [COMPATIBILITY.md](COMPATIBILITY.md)。

```mermaid
flowchart LR
    desktop[desktop] --> player[cs2-player-core]
    android[android] --> player
    cli[cli] --> player
    cli -. desktop-host .-> desktop
    player --> runtime
    player --> script
    player --> renderer
    player --> formats
    runtime --> script
    runtime --> formats
    script --> formats
    renderer --> formats
    desktop --> runtime
    desktop --> renderer
    android --> runtime
    cli --> runtime
    cli --> script
    cli --> formats
```

| 从问题出发 | 代码入口 | 结果归属与验证 |
| --- | --- | --- |
| 启动慢、入口脚本或槽位错误 | [会话构造](crates/player/src/player_session.rs)、[原生表选择](crates/runtime/src/native_table.rs) | `GameScan` 和启动配置提供只读证据，播放器完成服务安装。核对会话打开耗时、引擎身份和报告字段 |
| 语言、资源替换或同名包优先级 | [资源索引](crates/runtime/src/resource.rs)、[预载](crates/player/src/resource_preload.rs)、[CST 读取](crates/player/src/cst_context_native.rs) | 运行时确定源，显式读取绑定由调用者持有。覆盖 434、435、436 和自动回退 |
| 素材解码重复、队列饥饿 | [调度](crates/player/src/resource_workers.rs)、[图片任务](crates/player/src/image_material_async.rs)、[模型任务](crates/player/src/emote_load_async.rs) | 工作线程只交付准备结果，逻辑线程校验并发布。覆盖任务撤销、失败重试和过期结果 |
| 逻辑帧或预览停顿 | [帧阶段](crates/player/src/player_tick.rs)、[同步绘制](crates/player/src/player_scene.rs)、[渲染线程](crates/player/src/scene_render_jobs.rs) | 用 `replay_tick` 检查整帧等待，`scene_render` 区分排队与执行。精确反馈必须取得指定帧 |
| 画面错误、重传或读回 | [场景描述](crates/renderer/src/scene.rs)、[画布](crates/renderer/src/lib.rs)、[GPU 源纹理](crates/player/src/gpu_raster.rs)、[下载池](crates/player/src/gpu_raster_readback.rs) | 核对像素、旧帧租约、代际、上传量、设备内复制、提交和回读 |
| 内存压力与后台恢复 | [缓存策略](crates/player/src/resource_memory.rs)、[GPU 预算](crates/player/src/gpu_raster_memory.rs) | 降低可复用缓存准入，已发布帧和持有者各自保留租约。核对首次重绘和退后台期间的预算 |
| 可选宿主操作和媒体附件 | [策略](crates/runtime/src/compatibility_policy.rs)、[诊断](crates/player/src/compatibility_policy.rs)、[宿主回执](crates/player/src/tweet_host.rs)、[封包](crates/player/src/tweet_worker.rs) | 保留确认、顺序、失败与取消语义。离线回执覆盖消息格式和内存开销 |

## 宿主与核心

Windows、Android 与 CLI 共用 `cs2-player-core`。`crates/desktop` 负责窗口、原生菜单、输入适配与呈现；`crates/android` 负责有界 C ABI 和 JNI 会话。核心不依赖 winit。宿主通过 `HeadlessPlayer`、`HostPresentationFrame` 和公开的宿主请求接口交换数据。

CLI 默认启用 `desktop-host`，保留窗口入口和诊断能力。`cs2-cli --no-default-features` 直接依赖 `cs2-player-core` 且关闭其核心默认特性，desktop 是可选依赖；此配置只提供无窗口命令，窗口入口返回明确错误。CLI 无窗口命令和 `story_replay` 使用 16 MiB 工作线程容纳深层脚本/渲染调用栈；`select`、`window` 及无参数目录窗口启动仍保留 desktop 主线程。

## 逻辑与渲染

`player_tick.rs` 推进 VM、任务、音视频与逻辑时钟；`scene_render_jobs.rs` 冻结已解析的绘制描述。渲染工作线程只接收不可变像素、几何、投影以及 Arc 资源租约，不访问活动 VM 或资源索引。

`renderer/src/scene.rs` 是中性 Scene IR：`WipeStep`、`SceneImage`、`SceneDrawable`、`ScenePlane` 和 `SceneOverflowSnapshot` 只含绘制值或 Arc 像素租约，`SceneAtlas` 是只读 tile 适配接口。`VramOverflow` 的可变状态仍由 Native 像素域拥有，GPU 通过该接口读取，不再引用 `canvas_native::VramOverflow` 或 `native_tasks::WipeStep`。renderer 不因此反向依赖 player 或 runtime；ScenePlane 的捕获和实际绘制算法仍留在 player。

交互预览最多保留一个待执行、一个执行中和一个已完成帧。新预览可以替换待执行帧；代际编号阻止读档前的旧帧重新发布。离线回放保留同步路径，使用相同的绘制描述作为像素对照。

`SceneCompositor::take_graphics_snapshot` 按尺寸与 `content_revision` 取出当前逻辑 VRAM 快照。第一次读取把 `Canvas` 的像素共享给 `RgbaFrame`，后续写入通过写时复制与在途帧隔离。同一轮合成的所有深度范围使用同一份快照。`SceneFrameSnapshot::capture` 在逻辑线程完成宿主对象解析，将文字移入有序命令，释放遍历用的绘制列表。工作线程接收 `LegacyLayers` 和命令，取走前缀进行合成，回执仍引用本次任务的绘制顺序。

Android 呈现邮箱默认使用 `Latest`；`debug.cs2.present_fifo=1` 显式选择最多一个未获取前驱的 `BoundedFifo1`，快进仍使用 `Latest`。尺寸、设备/内容修订、输入或呈现确认屏障会清空前驱，电影与精确回执不合并。Choreographer 以 60 Hz 目标跟踪高刷新率面板，并在初始、恢复和 Surface 重建时重新锚定相位；静止场景仍按变化提交。

后处理的反馈槽和完成状态属于事务。工作线程成功完成后才提交；下一次相关逻辑访问前使用精确屏障。截图和读取前一逻辑帧像素同样等待确定的帧。普通预览轮询不等待。电影的合成凭据与实际显示确认分开，丢弃预览不会确认其视频帧已经显示。

`LoggingHost` 只借用七个领域：观测、执行、存储、场景、媒体、资源索引和有类型的数据服务。新增 Native 应进入所属子系统，避免把字段与分发代码重新堆回核心入口。

## GPU 与像素所有权

原生纹理与 packed 路径共用 `CachedTexture` 的上传决策，各自持有设备资源。先查不可变像素身份和明确的补丁前驱。同一生产槽缺少补丁信息时，最多对照两个版本，传输覆盖所有变化通道的矩形。不同素材名复用前验证全部 RGBA 字节。两条路径各自最多保留 12 MiB 且不超过来源缓存预算四分之一的像素快照，内存压力下回收。原生层租约和 packed 提交顺序分别决定是否能原位写入。

## 资源版本与工作线程

会话构造与逐帧任务有不同的完成条件。Windows 窗口和 Android 可由 `open_with_device` 在会话创建期间准备设备，返回前会合。启动阶段可以与只读能力解析重叠。VM、音频宿主、回执及可变服务由其所属线程安装。进入游戏后，`resource_workers` 复用 1–2 个准备线程，队列最多 16 项。`Demand` 优先，`Explicit`、`Ahead`、`Prefetch` 各最多排队 4 项，同时只执行一个推测任务。请求升为必需时可提升排队优先级。入队失败时请求所有者保留数据，按各自的重试或回退路径推进。

`cs2_runtime::ResourceStamp` 表示当前文件版本及实际封包范围，兼容旧名 `emote::EmoteArchiveVersion`。`ResourceIndex::shared_snapshot` 按索引和路由代际共享只读快照。图片、图鉴、FES 脚本与声音队列从 `DataServices` 取得会话快照。旧任务保有原索引，重新扫描或切换挂载后的请求使用当前索引。

显式读取、FES 预加载和脚本预读使用同一会话的 `PreloadReader`。弱引用只用于查找仍有预算持有者的字节，使用前验证当前路由、文件版本及请求上限。素材工作线程可接手尚未开始的 HG-3 预解码，遇到正在执行的解码可走普通路径。前台读取已经发布的结果。

已完成的 435/436 显式请求在 434 清空或文件失效前绑定源。图片和自动场景按本次打开的实际候选、元数据复核投机预读。MDL 纹理复用只在同一准备批次及采样策略内有效，每个别名仍独立计入原配额。

普通 338 的 FES 脚本准备在 [fes_load.rs](crates/player/src/fes_load.rs) 按 `ResourceStamp` 合并。会话保存最多 8 项可复用结果和 8 个在途弱引用。每个调用方持有自己的请求名、等待起点和结果订阅。工作线程只发布一次解析结果。逻辑线程用 `OnceLock::get` 查询，按任务构造独立解释器并记录本任务的错误。取消最后一个订阅会释放结果，失败后允许新请求立即重试。完成旧请求时按回复对象身份清理，避免误撤销同一版本的新请求。

渲染邮箱在锁内替换请求或结果，释放锁后再销毁旧对象。重度压力通过唤醒信号通知工作线程回收私有画布，待处理请求、已发布画面及精确回执保留独立所有权。全屏复制只有在能证明与底图无关时省去底图比较，局部绘制保留原有依赖。

## 设备表面与回读

GPU 状态归属会话实例；线程局部变量只选择当前实例。作用域恢复自己进入时的实例状态，允许逻辑、渲染、呈现线程及多个会话并存。冷创建的设备验证作用域成对串行，普通编码与提交不依赖这把冷路径锁。

E-mote 的输入、索引几何和显示像素配额由每个 `PoseScheduler` 持有，不再使用进程级 `INPUT_USED/GEOMETRY_USED/DISPLAY_USED`。跨 worker 的 `Reservation` 持有所属计数器的 Arc，迟到结果和会话关闭只归还旧会话预算。worker 池可以共享执行资源，但不能共享会话准入计数。

原本按位比较的渲染状态快照使用 Arc 地址快路径，不同分配仍逐位比较。引用路径通过 `push/pop` 和 `push/truncate` 复用缓冲，只有新建 owner 才分配完整路径键；`has_tick` 保持普通浮点值比较，不与渲染位语义混用。

Mesh 提交将回执接收和设备 poll 移出 pending 队列锁；单一 poll owner 防止并发设备等待，其他调用走非阻塞结果。真实 fence 与上传槽位保留到完成，普通交互拥塞不再先等待一个呈现窗口，精确捕获仍保留必要等待。

Windows 的场景与交换链使用同一设备。原生纹理帧直接呈现；只有需要兼容旧打包缓冲区的消费者才物化该缓冲区。`RenderSurface` 让后处理与反馈槽保留不可变 Canvas；CPU 帧在实际 CPU 消费时按需生成并共享。

连续原生绘制组使用同一待提交 encoder 和 1 MiB StagingBelt，最多 128 组；场景结束、实例切换或真实消费者构成提交边界。参数更新以 encoder 内有序复制表达，避免复用参数缓冲时覆盖先前绘制。资源租约保持到提交，目标池只复用没有外部引用的纹理。回收只执行非阻塞 poll。特殊 E-mote mesh 的覆盖与上传 fence 保留各自必要边界，不能将这类帧的提交数笼统记作一次。

Effekseer 的覆盖、采样、深度和五种混合在有序 tile compute 中执行，同一任务的纹理组共享一次提交；诊断 fragment 数以异步 8 字节凭据结算。CSS 与 MDL 共用模型 GPU 后端，各批次延续同一深度表面。CSS 保留原 f64 运算分组，通过 u32 双字的 IEEE-754 binary64 算法实现，不要求 Android shader-f64。MDL 保留 f32 方程，数值域和设备不满足时使用原 CPU 参考路径。原生表面与 packed 表面之间的续绘转换在 GPU 执行。Retained 模糊／马赛克缩放也直接采样设备表面，保持历史 fixed-point、两种 box receiver 和特殊 block 写序。

Effekseer 的 fragment 计数先在 8×8 工作组内合并，再更新全局 64 位计数，每组最多减少 64 倍热点全局原子更新；越界 lane 也参与组屏障。该优化不改变 fragment 数和提交顺序。

整数采样、覆盖与混合是兼容性契约。硬件光栅化只接收已证明精度一致的几何族；其他几何沿精确 GPU 路径执行。E-mote 自定义 stencil 的 serial、任意字节运算与 UV 覆盖信息不能用普通八位硬件 stencil 等价代替。

设备读回使用 `try_pixels`、`try_into_frame` 等可失败接口。失败保留源帧和已完成画面；未完成的写入不发布。上传槽必须等真实 fence 才能复用，设备错误走冷却、限额重试和恢复。Android VMA 采样在独立线程执行，陈旧或失败样本不能当作低压恢复依据。

普通粒子、CSS 和 MDL 可直接消费同代设备画布。软件回退在实际读取前检查像素可用性。原生 RGBA8 行宽符合复制对齐且尚无 packed 表示时，读回先提交排队绘制，再直接复制到下载缓冲。其他情况使用 packed 表示。Windows 同步校验只回收独占且容量与像素长度相等的已完成读回存储，最多一份。仍被 `Canvas` 或 `RgbaFrame` 持有的像素继续归旧帧所有。重压回收释放空闲存储。

List 的真实 CPU 像素消费者使用 `DirtyReadback` 局部协议：完整 CPU 快照与设备代际/GPU revision 绑定，只在单批、无重叠且精确覆盖 dirty regions 时下载局部像素。全画布、halo、16 位、sparse overflow、force、alias、clip、设备恢复和无法证明覆盖的情况保留通用路径。全部区域和行范围先校验，提交前再次检查 CPU 快照；失败不发布部分帧。16 位量化及 VRAM/overflow 写入仍由原 List 提交路径执行。

宿主公开的 rgba、frame snapshot 和 report 接口返回 Result。renderer 为现有纯 CPU 调用保留不可失败的像素接口；其设备读回前提必须由调用者保证，新设备路径应使用 try 接口。这些兼容包装不把设备错误转换为空白成功帧。

## 能力、补丁与兼容策略

`runtime::native_table::StartupBindings` 统一选择主程序、平坦伴随表和受限启动伴随能力。多核机器可让一个作用域线程解析只读证据，与声音配置、字体发现并行。创建失败时同步解析。播放器在安装任务服务前合并结果，用户配置的共享槽位数优先。兼容报告只聚合扩展名，诊断文字在策略确定保留该事件后生成。

`StartupFiles` 的生命周期限于一次 `open_internal`。按需访问 `config/startup.xml`、`startup.xml`、`system/config/startup.xml`、`system/startup.xml`，每个路径的成功、缺失或解析失败结果各保留一次。脚本、堆、共享槽位和自动选择分别取首个有效值。屏幕取第一份可解析文档的设置，声音仅在前两条启动路径查找。重新打开会话和运行期脚本兼容判定都会重新发现文件。

## 图片导入

`CapabilityResolver::has_image_import()` 检查活动普通表或启动伴随表中的成对包装器。预检与实际分发共用该判定。`1007`、`1008` 各接收一个任务号，分别向存活的 60 类任务发送 577 和 578。完成标记表示本次处理已经终止，具体结果记录在 `image-import` 事件。任务取消或导入失败也能让脚本结束等待。

核心在 [image_import.rs](crates/player/src/image_import.rs) 管理选择、确认覆盖、复制、结束四个阶段。同一会话一次只派发一个交互请求，进入复制后允许下一个交互。Windows 在对话框线程取得路径，Android 经现有窗口消息槽 8、9 发出请求，按会话与请求号接收结果。在 JNI 返回前复制只读文件描述符，文件名校验和复制由核心统一处理。文档提供者的路径不写入用户目录偏好。

复制任务按 64 KiB 分块写到图片库临时文件，逻辑线程复核任务及已有目标的版本再发布。新文件不得覆盖后来出现的同名文件。Android 使用 `renameat2(RENAME_NOREPLACE)` 兼容禁止硬链接的外部存储，仅在旧内核或文件系统缺少该操作时尝试硬链接。删除任务、关闭会话或失败时释放临时文件。`FOLDER/imglib` 受存档根路径约束，缺省为 `imglib`。无选图宿主时记录失败并结束本次轮询。

`CapabilityResolver` 统一记录四级证据：已验证的 PE/RTTI/包装函数与伴随程序结构、脚本调用观测、已验证 ABI 族、精确身份的声明式例外。调用参数宽度和文件名只能作为观测，不能据此授权未知指针布局或粒子算法。

Strict 与 Tolerant 都保护 VM、输入、任务生命周期、共享槽和存档不变量。Tolerant 可跳过已经审查为可选的宿主动作、纯缓存预取或精确声明的像素装饰；结构化诊断保留完整次数，并限制重复事件输出。未知操作不会自动伪造成成功值。

`preflight` 是 CLI 单独调用的静态检查。它复用播放资源扫描、启动能力选择和 KCS 解析，逐个处理候选脚本，保留解析失败。运动、粒子与普通 KCS 的同号调用必须按各自接收器解释。运行阶段仍由 `LoggingHost` 依据当前原生表、任务和参数分派。`UnimplementedNativeCall` 按脚本错误向上传递。Windows 窗口入口在事件循环退出后呈现错误，命令行保留失败退出码。Android 桥将步进失败和诊断交给宿主关闭对应会话。发布配置使用 `panic = "abort"`，因此越界等问题需要在访问前检查。

Windows 的 `cs2-player` 和 `story_replay` 都要链接 `crates/cli/windows.manifest`，以便使用 Common Controls v6。直接 Cargo 构建通过 crate 的构建脚本嵌入。`scripts/build/cs2_workspace.py` 对显式链接资源的回放构建设置 `CS2_REPLAY_EXTERNAL_MANIFEST=1`，每个可执行文件只引入一份清单。

游戏根的 `cs2-compatibility.json` 使用 schema 1，最大 64 KiB，必须注明 `id`、`source`、`evidence`，并绑定精确 PE 或完整选中脚本 SHA-256。它只能选择已有语义；静态结构矛盾优先拒绝。规则、原始来源及实际选择会进入能力报告和存档兼容身份。

`cs2-patches.json` 使用 schema 1，兼容旧 `cs2-localization.json`。它可声明外挂 INT、编码、字体、资源路由和已实现的 FES 修正规则。FES 规则必须同时匹配封包、成员、长度和 SHA-256。旧清单先加载，新清单后加载；路径受游戏根约束，缓存只在内存中保存。

对象图快照记录组件 schema、引擎布局、脚本和资源路由身份。跨 PE 恢复只允许已验证布局一致且变化限于非执行元数据的情况；旧快照仍可解码，但不获得新 schema 的兼容证明。读档先验证与准备，再原子提交。

## 观测与跨语言契约

项目根的 `scripts/analysis/compare_resource_paths.py` 比对两个带 `diagnostics,perf-allocations` 的核心测试程序，检查引擎签名和兼容报告。`scripts/tools/benchmark_render_regressions.py` 用独立配置运行真实回放和 GPU 专项。对照中两边使用相同的 `--scene-thread`，同时观察 `replay_tick.ready_us`、`gpu_commands` 和 `gpu_output`。异步工作线程的耗时可能与逻辑线程重叠。做过渡动画回归时同时保留固定帧和相同媒体指令相对帧的 RGBA 对照。

生产正文、换页和布局规则位于 `story_semantics.rs`。`diagnostics` 特性才编译剧情观察模块；开关日志不改变正文和任务执行语义。

Android 的 `host_wire_schema.json`、Rust 导出声明与共享结构共同生成 C/Java/Rust 契约。JNI 启动校验布局、导出签名与 wire 签名；布尔值、UTF-8、数量、种类、截断和尾随字节均作有界检查。修改协议或 `source_bindings` 登记的宿主源码后运行：

```powershell
python -B -X utf8 scripts/build/generate_android_host_contract.py --write
python -B -X utf8 scripts/build/generate_android_host_contract.py --check
python -B -X utf8 scripts/tests/test_android_host_contract.py
```

构建主流程在创建 Cargo/Gradle 编译目录前检查架构及 Android 契约。性能比较使用固定优化配置，分别报告微基准时间、分配量、结构性传输量与设备实测数据，不能把微基准倍数换算成游戏 FPS。

可选 profile 记录 Canvas 比较输入长度、显式复制和分配、GPU binding／encoder／submit／上传字节／按需 pack，以及源逻辑帧的 worker 排队和编码时间。比较输入长度不是实际 memcmp 读取量，Canvas 分配也不是全进程 allocator 统计。异步 pose 携带 profile 租约；已经输出的日志行不会追写之后才发生的未消费预热事件。队列时间、逻辑时间与编码时间会重叠，不能简单相加。
