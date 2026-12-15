# VERA20K Lua 对局脚本

[查询、订阅、批处理和地图](simulation.md)

[目标当前帧缩放和扭曲](model-frame.md) 需要同一模组加载配套的 `ui.wasm`。

把 UTF-8 的 `rules.lua` 放在 `Mods/<模组名>/`，和 `mod.ini` 放在一起。单个 MOD 可提供一个 `rules.lua` 或一个 `rules.wasm`。Lua 源文件上限为 64 KiB。地图作者可以运行 `asset wasm-embed Map.map rules.lua MapWithLua.map`，让地图携带脚本和解释器。

```lua
local elapsed = 0

function on_start(frame)
    vera.log('Lua match started at frame ' .. frame)
end

function on_frame(frame)
    elapsed = elapsed + 1
    if elapsed == 150 then
        vera.log('Lua has run 150 logic frames')
    end
end
```

`on_start(frame)` 在开局运行一次，`on_frame(frame)` 在模拟帧的扩展阶段运行。可调用 `vera.frame()`、`vera.log(text)`、`vera.random(min, max)`、`vera.lookup(kind, name)`、`vera.get(ref, property)`、`vera.set(ref, property, value)`、`vera.var_get(scope, id)`、`vera.var_set(scope, id, value)` 和 `vera.action(kind, target, params)`。`lookup` 支持 `TechnoType`、`Weapon`、`Warhead`、`Projectile`、`Anim`、`VoxelAnim`、`ParticleSystem`、`SuperWeapon`、`Notify`、`String`、`ModuleEvent`、`Country`、`TeamType`、`Variable`、`Property`、`ActionKind`。`action` 的字段为 `id`、`arg`、`arg2`、`value`、`value2`、`cell`、`house`、`other`、`text`。参数含义见[模拟扩展 API](../../docs/zh-CN/rfcs/0001-wasm-extension-modules-api.md)。返回状态的函数以 `0` 表示成功。

Lua 5.4 解释器在模拟沙箱中使用基础库、`table`、`string` 和 `utf8`。可用的随机数来自 `vera.random`。脚本超出运算预算或发生 Lua 错误时，该模块会按现有对局扩展错误处理退出。存档会携带脚本、Lua 状态和随机数状态。联机玩家需要安装同一游戏构建和同一份 MOD、地图，游戏在开始对局时校验加载的规则模块。

## 重建解释器

`rules.wasm` 是游戏编译时携带的 Lua 解释器模板。使用 [Lua 5.4.9 源码](https://www.lua.org/ftp/) 和支持 WASI 的 Clang 或 Zig 0.13.0，在项目根目录运行 `python wasm-ext/lua/build.py <lua-5.4.9目录> <编译器路径>`。编译器仅供重建模板使用。

[Lua 联机同步诊断、首帧差异定位和双客户端压力测试](../../tools/lua_sync/README.md)
