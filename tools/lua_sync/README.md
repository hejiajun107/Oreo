# Oreo Lua 联机同步诊断

## 日常联机

每位玩家使用相同的引擎、模组和地图。加载 rules.lua 时，引擎在 ra2.log 中标出前 8 处需要检查的 pairs 或 next，带源码行号。注释、字符串和 ipairs 会跳过。提示只表明遍历顺序没有保证，收集键后排序的代码也可能被提醒。别名、动态调用以及已经打包的 WASM 不做静态分析。警告不改变脚本执行结果。

遍历结果会影响随机数调用、目标选择或状态修改时，先按稳定的数字 ID 排序。例如：

```lua
local ids = {}
for id in pairs(targets) do ids[#ids+1] = id end
table.sort(ids)
for _, id in ipairs(ids) do apply(id, targets[id]) end
```

## 收集一次对局

诊断仅在桌面客户端显式开启，平时不生成日志。每个进程设置环境变量 `OREO_LUA_SYNC_LOG` 为独立的新文件路径，父目录需存在。已存在的文件不会覆盖。每次采集使用新进程和新文件。以 PowerShell 为例，在用于启动客户端的终端中执行

```powershell
$env:OREO_LUA_SYNC_LOG = "$env:TEMP\Oreo-$([guid]::NewGuid()).jsonl"
$env:OREO_LUA_SYNC_LOG
```

随后从同一终端启动游戏或大厅，完成一场联机。采集后可关闭该终端。单机没有联机校验帧。日志逐帧读取模块的所有 64 KiB 内存页并写入摘要，有额外的 CPU 和磁盘开销。原联机校验、消息格式、随机数流均保持原样。文件只保留摘要、计数及事件标识，不写出 Lua 源码或原始内存。

## 比对

使用 Python 3.10 或更高版本，无需额外依赖。

```powershell
python tools/lua_sync/lua_sync.py compare host.jsonl guest.jsonl
```

对比同一场对局，报告第一个观测到差异的校验帧。Mod 是模组，Map 是地图。若同一帧有多项差异，报告其中一项作为排查起点。帧末摘要不能证明具体哪条语句是根因。

| 字段 | 含义 |
| --- | --- |
| module_identity | 加载顺序或模块 SHA-256 不同 |
| event、events、event_order | 事件数、内容或投递顺序。每帧每模块记录前 16 条的类型、键、主体、产生帧和摘要，完整序列另计摘要 |
| draws、random_order、rng | 抽取次数、随机调用范围与结果的顺序摘要、模块随机流状态摘要 |
| globals、memory.page | WASM 全局变量摘要或第一个不一致的内存页，页号从 0 开始 |
| ops、budget、disabled | 当前帧计费操作数、帧预算和是否停用 |
| before | 加入扩展模块摘要前的对局校验值，包含脚本对世界状态的影响 |
| digests、checksum | 扩展模块及共享状态的轮换校验摘要、完整对局校验值 |

退出码 0 表示本次检查通过。差异、模块停用或运行未完成返回非零。两端都提前截断到同一帧的文件仅能验证已有区间。

## 自动双开

在仓库根目录执行以下命令。将路径换成对应的引擎、已有游戏数据目录、支持两个出生点的多人地图文件和输出目录。测试包中的引擎位于 Game，示例使用解压后的目录结构。保留 Oreo 的运行库，可将更新包的 Game/Oreo.exe 放入已有的测试客户端。

```powershell
python tools/lua_sync/lua_sync.py stress --exe Game/Oreo.exe --data D:/GameData --map D:/Maps/spawnmap.ini --out runs --frames 1800 --seed 1215
```

测试需要 Windows、Vulkan、两个可用的本机 UDP 端口和足够的显存。每次新建独立目录，放入静音配置、临时 SyncProbe 模组和地图副本。两个隐藏进程在本机直连，分开保存配置、日志和结果。仅限测试的进程用目录锁隔离，普通启动保留原单实例限制。可用 --ui 指定配套 ui.wasm。

- 房主与客机分处不同出生点，分别请求 1024×768 和 1280×720、1 和 4 个 Rayon 线程、不同的刷新、VXL 破碎和光照选项。实际 FPS 受驱动和隐藏窗口影响。
- 脚本每帧从引擎取 12 个整数，交错订阅 4 个定时器，每隔 20 帧查询两方单位，应用限时速度修正并发送分玩家旋转通知。
- --frames 是开始发出离开指令的逻辑帧。客户端可能继续运行若干帧，工具比较直至最后一条记录。双方正常退出、达到目标、确有随机调用和事件且记录相同才通过。可用 --timeout 调节进程总超时秒数。
- 加上 --mismatch 时，仅客机的脚本多一行注释。此负向测试要求零帧、未生成联机帧日志且启动结果明确出现英文规则差异信息。若本地化文本不同，请检查 spawn_result.json，工具不会仅凭超时或一般失败判定通过。
- 每一轮结果在 runs 下的独立目录，report.json 汇总结果。host 和 guest 中的 sync.jsonl 可再次用 compare 比对。测试目录还含地图副本和本机日志，分享时只取所需诊断文件。

不需要联网服务器或旧存档。回环直连不覆盖跨机器、互联网延迟、丢包和真实隧道。
