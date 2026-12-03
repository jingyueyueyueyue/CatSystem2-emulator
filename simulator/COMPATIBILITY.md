# 补丁与兼容清单

清单放在游戏根目录，使用 UTF-8 JSON，单个文件最大 64 KiB。播放器在资源扫描和会话初始化时校验声明；未知字段、无效版本及超限数据会报错。此文档描述正式运行入口，未改动任何已安装游戏或译文。

## 外挂补丁：cs2-patches.json

此入口由 `crates/runtime/src/game_patch_manifest.rs` 实现，兼容旧的 `cs2-localization.json`。旧清单先加载，新清单后加载；`schema_version` 缺省为 1。各清单的原始 SHA-256、来源、`id` 和 `evidence` 会记录到资源路由身份，用于报告和存档兼容判断。

```json
{
  "schema_version": 1,
  "id": "translation-v1",
  "evidence": "本地补丁版本及来源说明",
  "patches": [
    { "archive": "translation.int", "scene_encoding": "gbk" }
  ],
  "font_family": "补丁字体字族",
  "font_files": ["fonts/translation.ttf"]
}
```

`patches` 按声明顺序优先读取，缺项继续查找原资源。`scene_encoding` 接受 `cp932`、`gbk` 或 `utf8`；补丁也可单独指定 `font_family`。`ignore_empty_entries` 是应继续回退的空成员名列表，最多 256 项。`font_files` 只登记已安装字体的相对路径并验证存在性；字体实际选择由 `font_family` 决定。

`routes` 可将已经注册的资源槽映射到另一封包。每项必须且只能选择 `prefix` 或 `replace_archive` 之一，例如：

```json
{
  "schema_version": 1,
  "id": "scene-route-v1",
  "routes": [
    { "archive": "translation.int", "replace_archive": "scene.int", "scene_encoding": "gbk" }
  ]
}
```

`fes_rules` 每项字段为 `archive`、`member`、`bytes`、`sha256`、`rule`。只有封包、成员、长度和全部资源字节的 SHA-256 同时匹配，才应用已经实现的规则。`rule` 接受 `island_gbk_source`、`rebellions_message`、`bounded_message`、`neko_message`、`newton_message`、`sudden_message`；这些名字选择已实现的修正规则，具体来源和适用数据仍需审查。散列不匹配时不修正资源。

封包名必须是游戏根内的 `.int` 文件名，不能含目录、盘符或 NUL。资源／字体相对路径不能含空段、`.`、`..`、盘符或 NUL。清单最多含 128 个补丁、256 条路由、256 条 FES 规则、64 个字体文件；FES 源长度须在 1 至 64 MiB 之间。`id` 最长 128 字节，`evidence` 最长 4096 字节。

自动／本地汉化模式使用声明的翻译路由；日语原文模式保留原路由。强制本地汉化模式下，声明但无法读取的补丁／路由封包会报错。

## 声明式兼容：cs2-compatibility.json

此入口由 `crates/player/src/declared_compatibility.rs` 加载，schema 由 `crates/runtime/src/engine_declared_quirks.rs` 校验。必须提供 `schema_version: 1`、非空 `id`、`source`、`evidence`，以及 `pe_sha256` 和／或 `script_sha256`。两种身份同时提供时必须全部匹配。脚本身份是正常资源路由后选中的完整 `sscript.kcs` 字节的 SHA-256。

`id` 最长 64 字节，`source` 最长 512 字节，`evidence` 最长 4096 字节。身份必须为 64 位十六进制 SHA-256。文件至少声明下面一种能力：

| 字段 | 允许的声明 |
| --- | --- |
| `sound_registry_abi` | `unavailable`、`narrow`、`wide_character_count` |
| `feature_constants` | 最多 64 项；每项有已审查功能槽 `slot` 与 `result`，结果为 `{"status":"continue"}` 或 `{"status":"value","value":0}` 等 u32 常量 |
| `fes_commands` | `commands` 恰有 12 或 14 个已审查操作编号；另有 `system`；所有编号在 1–65535 内且无重复 |
| `optional_fes_commands` | 最多 64 项，每项为 `kind` 与 `command`，只允许已审查的纯像素装饰 |

`fes_commands.commands` 的顺序对应标准操作 337、338、339、340、341、342、346、347、348、349、350、353、358、357；旧族允许省略最后两项。`optional_fes_commands.kind` 只接受 IMAGE、CIMAGE、DIFIMAGE、PLANE、CPLANE；`command` 只接受 blur、glow、outline、shadow、bloom、distortion、noise、grayscale、saturation、hue、vignette，大小写会归一化。重复项会报错。

能力解析优先采用已验证的注册表、完整包装函数、工厂、RTTI 与伴随程序结构，随后记录脚本调用观测、已验证 ABI 族和精确身份例外。已有静态结构矛盾会否决回退。声明只能选择已实现语义，参数宽度、文件名、年代或未审查槽位不能授权未知接收器。最终采用的能力及声明来源会进入兼容报告与存档身份。

## 维护检查

```powershell
python -B -X utf8 scripts/build/cs2_workspace.py check
python -B -X utf8 scripts/build/generate_android_host_contract.py --check
```

这些静态检查验证源码归属、身份登记和跨语言契约，不证明游戏流程、画面或性能等价。架构和线程事务约束见 [架构说明](ARCHITECTURE.md)。
