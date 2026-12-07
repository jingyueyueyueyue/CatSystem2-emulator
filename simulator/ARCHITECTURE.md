# 播放器架构与维护契约

Windows、Android 与 CLI 共用 `cs2-player-core`。`crates/desktop` 负责窗口、原生菜单、输入适配与呈现；`crates/android` 负责有界 C ABI 和 JNI 会话。核心不依赖 winit。宿主通过 `HeadlessPlayer`、`HostPresentationFrame` 和公开的宿主请求接口交换数据。

CLI 默认启用 `desktop-host`，保留窗口入口和诊断能力。`cs2-cli --no-default-features` 直接依赖 `cs2-player-core` 且关闭其核心默认特性，desktop 是可选依赖；此配置只提供无窗口命令，窗口入口返回明确错误。CLI 无窗口命令和 `story_replay` 使用 16 MiB 工作线程容纳深层脚本/渲染调用栈；`select`、`window` 及无参数目录窗口启动仍保留 desktop 主线程。

## 逻辑与渲染

`player_tick.rs` 推进 VM、任务、音视频与逻辑时钟；`scene_render_jobs.rs` 冻结已解析的绘制描述。渲染工作线程只接收不可变像素、几何、投影以及 Arc 资源租约，不访问活动 VM 或资源索引。

`renderer/src/scene.rs` 是中性 Scene IR：`WipeStep`、`SceneImage`、`SceneDrawable`、`ScenePlane` 和 `SceneOverflowSnapshot` 只含绘制值或 Arc 像素租约，`SceneAtlas` 是只读 tile 适配接口。`VramOverflow` 的可变状态仍由 Native 像素域拥有，GPU 通过该接口读取，不再引用 `canvas_native::VramOverflow` 或 `native_tasks::WipeStep`。renderer 不因此反向依赖 player 或 runtime；ScenePlane 的捕获和实际绘制算法仍留在 player。

交互预览最多保留一个待执行、一个执行中和一个已完成帧。新预览可以替换待执行帧；代际编号阻止读档前的旧帧重新发布。离线回放保留同步路径，使用相同的绘制描述作为像素对照。

Android 呈现邮箱默认使用 `Latest`；`debug.cs2.present_fifo=1` 显式选择最多一个未获取前驱的 `BoundedFifo1`，快进仍使用 `Latest`。尺寸、设备/内容修订、输入或呈现确认屏障会清空前驱，电影与精确回执不合并。Choreographer 以 60 Hz 目标跟踪高刷新率面板，并在初始、恢复和 Surface 重建时重新锚定相位；静止场景仍按变化提交。

后处理的反馈槽和完成状态属于事务。工作线程成功完成后才提交；下一次相关逻辑访问前使用精确屏障。截图和读取前一逻辑帧像素同样等待确定的帧。普通预览轮询不等待。电影的合成凭据与实际显示确认分开，丢弃预览不会确认其视频帧已经显示。

`LoggingHost` 只借用七个领域：观测、执行、存储、场景、媒体、资源索引和有类型的数据服务。新增 Native 应进入所属子系统，避免把字段与分发代码重新堆回核心入口。

## GPU 与像素所有权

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

List 的真实 CPU 像素消费者使用 `DirtyReadback` 局部协议：完整 CPU 快照与设备代际/GPU revision 绑定，只在单批、无重叠且精确覆盖 dirty regions 时下载局部像素。全画布、halo、16 位、sparse overflow、force、alias、clip、设备恢复和无法证明覆盖的情况保留通用路径。全部区域和行范围先校验，提交前再次检查 CPU 快照；失败不发布部分帧。16 位量化及 VRAM/overflow 写入仍由原 List 提交路径执行。

宿主公开的 rgba、frame snapshot 和 report 接口返回 Result。renderer 为现有纯 CPU 调用保留不可失败的像素接口；其设备读回前提必须由调用者保证，新设备路径应使用 try 接口。这些兼容包装不把设备错误转换为空白成功帧。

## 能力、补丁与兼容策略

`CapabilityResolver` 统一记录四级证据：已验证的 PE/RTTI/包装函数与伴随程序结构、脚本调用观测、已验证 ABI 族、精确身份的声明式例外。调用参数宽度和文件名只能作为观测，不能据此授权未知指针布局或粒子算法。

Strict 与 Tolerant 都保护 VM、输入、任务生命周期、共享槽和存档不变量。Tolerant 可跳过已经审查为可选的宿主动作、纯缓存预取或精确声明的像素装饰；结构化诊断保留完整次数，并限制重复事件输出。未知操作不会自动伪造成成功值。

游戏根的 `cs2-compatibility.json` 使用 schema 1，最大 64 KiB，必须注明 `id`、`source`、`evidence`，并绑定精确 PE 或完整选中脚本 SHA-256。它只能选择已有语义；静态结构矛盾优先拒绝。规则、原始来源及实际选择会进入能力报告和存档兼容身份。

`cs2-patches.json` 使用 schema 1，兼容旧 `cs2-localization.json`。它可声明外挂 INT、编码、字体、资源路由和已实现的 FES 修正规则。FES 规则必须同时匹配封包、成员、长度和 SHA-256。旧清单先加载，新清单后加载；路径受游戏根约束，缓存只在内存中保存。

对象图快照记录组件 schema、引擎布局、脚本和资源路由身份。跨 PE 恢复只允许已验证布局一致且变化限于非执行元数据的情况；旧快照仍可解码，但不获得新 schema 的兼容证明。读档先验证与准备，再原子提交。

## 观测与跨语言契约

生产正文、换页和布局规则位于 `story_semantics.rs`。`diagnostics` 特性才编译剧情观察模块；开关日志不改变正文和任务执行语义。

Android 的 `host_wire_schema.json`、Rust 导出声明与共享结构共同生成 C/Java/Rust 契约。JNI 启动校验布局、导出签名与 wire 签名；布尔值、UTF-8、数量、种类、截断和尾随字节均作有界检查。修改协议或 `source_bindings` 登记的宿主源码后运行：

```powershell
python -B -X utf8 scripts/build/generate_android_host_contract.py --write
python -B -X utf8 scripts/build/generate_android_host_contract.py --check
python -B -X utf8 scripts/analysis/test_android_host_contract.py
```

构建主流程在创建 Cargo/Gradle 编译目录前检查架构及 Android 契约。性能比较使用固定优化配置，分别报告微基准时间、分配量、结构性传输量与设备实测数据，不能把微基准倍数换算成游戏 FPS。

可选 profile 记录 Canvas 比较输入长度、显式复制和分配、GPU binding／encoder／submit／上传字节／按需 pack，以及源逻辑帧的 worker 排队和编码时间。比较输入长度不是实际 memcmp 读取量，Canvas 分配也不是全进程 allocator 统计。异步 pose 携带 profile 租约；已经输出的日志行不会追写之后才发生的未消费预热事件。队列时间、逻辑时间与编码时间会重叠，不能简单相加。
