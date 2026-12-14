# Oreo Lua 查询、事件与地图接口

使用普通 `rules.lua` 即可。需要用更新后的引擎重新打包内嵌地图脚本。已编译的第三方 `rules.wasm` 保留自己的接口。

## 在指定区域限时减速

```lua
local v = vera
local held = {}
function on_start()
    local zone = {cell=v.cell(181,151), radius=6*256, where={{"Health",">",0}}}
    local watch,rc = v.watch_area(zone,function(e)
        local obj = e.subject
        if e.name=="AreaEnter" then
            held[obj] = v.modify(obj,"SpeedMultiplier","multiply",32768,90)
        elseif e.name=="AreaLeave" and held[obj] then
            v.unmodify(held[obj])
            held[obj]=nil
        elseif e.name=="AreaExpired" then
            local ids={}
            for id in pairs(held) do ids[#ids+1]=id end
            table.sort(ids)
            for _,id in ipairs(ids) do v.unmodify(held[id]) end
            held={}
        elseif e.name=="AreaIncomplete" then
            v.log("区域过大，缩小半径或增加筛选条件")
        end
    end,3,90)
    if rc~=0 then v.log("watch failed "..rc) end
end
```

返回状态沿用引擎约定，0 成功，1 引用失效，2 找不到，3 拒绝，4 不支持。调用约定错误、越权的引用种类、无效的底层参数或超出沙箱预算仍会停止脚本。

## 查询

- `try_lookup(kind,name)` 返回 ID 和状态，找不到时 ID 为 nil。严格版 `lookup` 仍会报错。新增 Projectile、Anim、VoxelAnim、ParticleSystem、SuperWeapon、Notify、ModuleEvent 和 String。用 `name_of(kind,id)` 反查有效 ID，返回名称和状态。只传引擎返回的有效 ID。
- `supports("find")` 查询函数，`supports("ActionKind","VioletWalls")`、`supports("Event","Killed")`、`supports("Property","Health")`、`supports("Scope","cells")` 查询具体能力。资源可用性用 `try_lookup`。
- `find(options)` 返回引用数组、下一页游标和状态。首次 after 为 0，下一次把游标原样传给 after，返回 0 才结束。空页也可能有下一页。limit 默认 96，最大 256。scope 可选 objects（默认）、houses、cells、types、modifiers、supers。遵循宿主各作用域的筛选限制。
- 全图不传位置。圆形传 cell 和 radius（每格 256 单位），矩形传左上角 cell 和 width、height（格）。owner 是玩家引用，viewpoint 是玩家或对象引用。types 默认枚举全部单位类型，supers 的 type 按 SuperWeapon 名称查询，objects 和 cells 的 type 可传单位类型名或类型引用，`type_ref("GAPOWR")` 返回引用和状态。where 最多 16 项，按且关系组合，比较符为 ==、!=、<、<=、>、>=。例如 `v.find{type="GAPOWR",where={{"Health",">",0}}}`。
- `humans()` 与 find 返回相同格式，筛选 IsHuman。取第一位可写 `local players=v.humans() local viewer=players[1]`。
- `get_many(refs,{"Health","Cell"})` 返回按输入次序排列的二维整数数组和首个非零状态，最多 256 行、16 列。检查状态后再使用行值。
- `apply_many(refs,action,params)` 按输入顺序执行同一动作，返回成功数和逐项的 ref、value、status。最多 256 项，逐项执行，不自动回滚。
- `modify(ref,property,op,value,frames,source,group)` 返回句柄和状态。op 可用 add、multiply、override。属性值按引擎约定编码。负帧数持续到撤销。source 默认 0，group 默认 0 允许独立叠加。同来源、同目标、同非零组会替换原修改。`unmodify(handle)` 只撤销对应句柄，返回状态。

## 订阅

```lua
local timer
function on_start()
    timer=vera.on("Timer",function(e)
        vera.log("frame "..e.frame)
        vera.off(e.trigger)
    end,{interval=15})
    vera.on("Killed",function(e)
        vera.log("lost "..e.subject)
    end,{type="GAPOWR"})
end
```

`on(name,fn,opts)` 返回句柄和状态，`off(handle)` 取消订阅。Timer 要求正整数 interval。Timer、SuperWeaponLaunched 和 OrderRefused 为全局事件。其他事件必须给 target 对象引用或 type 单位类型名。Birth 应按类型订阅。

支持 TakeDamage、AttackedBy、FatalDamage、Killed、Fire、TargetChanged、Detonated、Birth、TransportEntered、TransportExited、PassengerAdded、PassengerRemoved、Commanded、Crushed、HouseTransferred、ModifierStart、ModifierExpire、ModifierStacks、Deployed、Promoted、ExperienceGained、Cloaked 和 Decloaked。事件表含 name、kind、trigger、holder、subject、other、house、projectile、modifier、cell、value、value2、id、frame、x、y、z、args、target。字段含义由事件决定，已移除的对象请直接用事件携带的数据。命中后的伤害可监听 TakeDamage，当前无独立 HitTarget 投递。

`watch_area(options,fn,interval,frames)` 只对 objects 圆形或矩形查询采样，返回可用 off 取消的负句柄和状态。每个逻辑帧先处理区域再调用 on_frame。首次采样把已有对象算作进入，之后比较引用集合。两次采样间短暂经过的对象可能漏掉。interval 默认 1，frames 省略时持续到取消。最多 16 个监视区。单次查询还有下一页或非零状态时，报告 AreaIncomplete 并保留上次完整集合。取消不会回调，计时结束只发 AreaExpired。

## 格子与效果

- `cell(x,y)`、`offset_cell(cell,dx,dy)` 返回格子引用和状态，仅检查坐标编码范围。`cell_xy(cell)` 解出坐标。`distance(a,b)` 返回两格中心的平面距离向下取整和状态，每格 256 单位。`lerp(a,b,t,duration)` 用有符号 32 位端点和正时长计算整数插值，向下取整，超界时停在端点。
- `terrain(cell,"Foot")` 返回 height、land、overlay、ore、passable、obstructed 和状态。passable 取地表通行性，obstructed 另查阻挡，均不承诺整条路径可达。`overlay(cell)` 返回覆盖物数值 ID 和状态，空格返回 nil,0。
- `walls(cell,token,radius,scale)` 直接调用 VioletWalls，返回墙数和状态。唯一 token 在 scale=100、半径 1 至 1869 时收集墙。之后传相同 token、半径 0 和缩放百分比更新。**比例 0 会真正删除已收集的墙**。多个效果重叠时先认领者控制该墙。
- `spawn_anim(cell,name,owner)` 在格子播放动画，owner 可省略。`attach_anim(obj,name,frames)` 在对象上播放，负时长持续至 `detach_anim(obj,name)`，后者解除同来源、同类型的挂接动画。
- `waypoint(n)` 返回地图路径点引用和状态。原版动作 `particles(point,name)`、`voxel_anim(point,name)`、`light(point,size)`、`reduce_ore(point)` 使用路径点引用，普通格子不支持。light 为原版 small、medium、large 闪光。各动作返回结果和状态。

在本目录运行 `node simulation_test.cjs` 和 `node model_frame_test.cjs` 可验证解释器与配套 UI 消息。测试使用模拟宿主。
