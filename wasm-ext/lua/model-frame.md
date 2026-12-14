# Lua 读取目标当前模型帧并变形

`vera.model_frame(target)` 返回一组实时绘制引用。传单个对象 ID 可以处理一个目标，传数组可以批量处理最多 256 个目标。它会复制列表，之后可以复用原列表。画面由客户端在绘制当帧从对象自己的图集中取样，包括当时的朝向、动画帧、阵营色和部件位置。引用跟随目标变化。保留副本请用下方的 capture_model，模拟脚本无法读取屏幕 RGBA。这样各玩家不同的画面不会改变联机模拟。

`vera.draw_model_frame(viewer, image, options)` 请求指定玩家的客户端在原物体绘制位置显示变形后的本体。`viewer` 是该玩家的 House 引用，返回 0 表示通知已提交。需要让多名玩家看到时，对每个玩家分别调用。无需提前隐藏目标。另一个节点的 `HideAnchor` 仍然可以隐藏本体。

```lua
-- viewer 是 House 引用，unit 是已经获得的对象引用。
local image = vera.model_frame(unit)
local rc = vera.draw_model_frame(viewer, image, {
    frames = 32, scale = 155, to = 35,
    wave = 6, period = 32, speed = 24
})
if rc ~= 0 then vera.log("model frame status " .. rc) end
```

| Lua 参数 | 默认 | 单位和范围 |
| --- | --- | --- |
| `frames` | 1 | 1 至 3600 个逻辑帧，结束后恢复正常绘制 |
| `scale` | 100 | 起始百分比，1 至 400 |
| `x`、`y` | 继承 scale | 水平、垂直起始百分比，分别覆盖 scale |
| `to` | 保持 | 结束百分比，1 至 400，按逻辑帧线性插值 |
| `to_x`、`to_y` | 继承 to 或各自起点 | 水平、垂直结束百分比 |
| `wave` | 0 | 水平正弦位移，-64 至 64 个世界画面像素 |
| `period` | 32 | 纵向波长，4 至 512 像素 |
| `phase` | 0 | 初始相位，-3600 至 3600 度 |
| `speed` | 0 | 每逻辑帧相位增量，-360 至 360 度 |

全部参数使用整数。水平拉伸可设 `{frames=60, x=180, y=80}`，单纯缩小可设 `{frames=20, scale=100, to=10}`，持续扭曲可设 `{frames=120, wave=8, period=40, speed=18}`。使用 draw_model_frame 时，同一目标的新请求替换上一条同类请求。示例客户端同时维护 256 个对象。满额时跳过新目标，仍会更新已有目标。通知每包最多 22 个目标，批次中途失败时已提交的包仍有效。

## 接入

1. 使用含此接口的 Oreo 引擎。普通模组用 `rules.lua`，并把 [ui.wasm](ui.wasm) 放到同一模组的根目录。已有 `rules.wasm` 时先确认模组实际选用的入口。旧版预编译 Lua 模块不会自动获得新函数。
2. 已有 `ui.wasm` 的模组应把 [model_frame_ui.c](model_frame_ui.c) 的处理逻辑合入自己的 `client_on_start`、`client_on_events` 和 `client_on_render`。保留原有事件处理，避免覆盖模块或占用其交付缓冲区。这里的配套模块处理模组发出的通知。
3. 使用自定义 Lua 解释器时，在规则桥注册 [model_frame.h](model_frame.h) 的两个函数，并在 `vera.notify` 中声明 `OreoFrame`。可参考 [rules.c](rules.c) 和 [build.py](build.py)。用 `python build_frame_ui.py <clang> <wasm-ld> ui.wasm` 重编客户端模块。在此目录运行 `node model_frame_test.cjs` 可验证两个 Wasm 模块之间的完整消息格式。

## 客户端接口

在 `Decoration` 上指定 `Anchor` 为对象引用并设置 `AnchorFrame=1`。用 `FrameScaleX`、`FrameScaleY`、`FrameWave`、`FramePeriod`、`FramePhase` 设置实时值，支持 `client_get` 与 `client_set`。新版还支持 FrameOffsetX、FrameOffsetY、FrameAlpha、FrameLayers 和 FrameCapture。时间插值由配套 UI 模块处理。移除节点即可恢复。与着色和隐藏相同，地图来源只有 `MapUI=full` 才能修改物体外观。

变形作用于已通过可见性和绘制判定的单位本体、建筑主体和建筑附属动画。传入建筑引用后，主体、内嵌部件和已挂接的建筑动画层使用同一建筑锚点，图层尺寸和相对偏移同步变化，保留原有绘制顺序。默认所有图层共用这组参数。下方的 transform_layer 可只修改掩码选中的图层。血条、选择框和独立特效保持原状。不会改变碰撞、移动、选取和受击判定。开启波纹时每个绘制部件最多拆成 64 条，超大图像会出现分段。大量目标建议先用纯缩放。建筑的原有深度遮罩有固定尺寸，大幅放大时仍可能出现边缘裁切。

## 可取消的模型效果

配套新版 `ui.wasm` 与 Oreo 引擎一起使用。以下函数返回效果句柄和通知状态。通知提交成功不代表本地一定可见。每名观察者单独调用，单独取消。

```lua
local v=vera
local layers=v.model_layers("body",3)
local fx,rc=v.transform_layer(viewer,building,layers,{
    frames=45,scale=100,to=65,dx=0,to_dx=16,dy=0,to_dy=-20,
    alpha=100,to_alpha=25
})
-- 在需要提前结束的回调中执行
-- if fx then v.release_effect(viewer,fx) end
```

| 接口 | 行为 |
| --- | --- |
| `transform(viewer,target,options)` | 叠加原有缩放和扭曲参数，支持位移和透明度。target 可传单个对象或引用数组 |
| `model_offset(viewer,target,x,y,frames)` | 直接位移，横向向右为正，纵向向下为正 |
| `model_alpha(viewer,target,alpha,frames)` | 按百分比乘以原有透明度，0 跳过该部件绘制 |
| `model_layers("body",0,3)` | 构造建筑图层位掩码，主体编号 21，挂接槽编号 0 至 20。只处理建筑当前实际绘制的槽位 |
| `transform_layer(viewer,building,mask,options)` | 选中的建筑图层围绕建筑原锚点变换。移动单位使用整个本体 |
| `hide(viewer,target,frames)` | 暂时隐藏本体。多个隐藏独立计时，全部结束才显示 |
| `release_effect(viewer,handle)` | 请求提前移除这个句柄对应的全部节点，返回通知状态 |

位移 dx、dy、to_dx、to_dy 使用世界画面像素，范围 ±2048。alpha、to_alpha 使用 0 至 100。结束值默认继承初值。所有参数均为整数。每个客户端有 256 个并发效果槽，一条新版消息最多 13 个引用，超过时自动分包。满槽时跳过新增节点，按累计丢弃次数的 2 的幂在本地日志提示。一个物体同时存在多个变换时遵循客户端装饰节点次序，后处理的变换生效。要同时位移、缩放、淡出请合写到一次 transform 中。隐藏与变换分开处理。旧版 draw_model_frame 消息保持原格式。

画面仍引用当帧可见的模型。效果不会改变逻辑位置、碰撞或视野，也不会在目标销毁后保留图像。

## 保留当帧与残影

`local token,rc=vera.capture_model(viewer,unit,{frames=30,dx=20,alpha=70,to_alpha=0})` 会在客户端首次取得可绘制部件时复制一份图集引用、位置、朝向、阵营色和绘制参数。原物体继续活动，副本留在原地直到计时结束或调用 `vera.release_effect(viewer,token)`。需要残影时可用 `vera.model_afterimage(viewer,unit,frames,alpha)`，初始透明度默认 65%，逐帧淡出。连续残影需要按间隔请求多次。

仅支持普通 SHP 和稳定单位图集的已绘制部件。建筑复合图层、动态图集姿态、屏幕绘制操作和超过 128 个部件的对象不会被复制。请在对象可见时提前请求，若首次渲染前对象已被删除，客户端没有可复制的部件。临时副本属于本地画面，不能向 Lua 返回像素数据。

每个规则模块每个模拟帧最多发送 256 条通知，所有观察者与其他通知共用这个额度。分包中途失败时，脚本会尝试撤销已发送的效果。若当帧额度已用完，撤销消息也会被拒绝，部分效果可能保留到自然到期。大批量效果宜分帧发送并设置短时长。显式调用 release_effect 若返回 3，可保留句柄在下一帧重试。

## 模型任意角度旋转

给使用此功能的 Mod 同步更新 Oreo 引擎、随引擎打包的 Lua 规则模板和客户端的 `ui.wasm`。模型围绕绘制锚点在屏幕平面旋转，正值顺时针，负值逆时针。游戏内的逻辑朝向、炮塔瞄准、占地和碰撞保持原状。

```lua
local handle, rc = vera.model_rotate(viewer, unit, -37, 31, 323)
-- 旋转指定建筑层，主体与挂接动画使用同一中心。
local mask = vera.model_layers("body", 3)
local effect, status = vera.transform_layer(viewer, building, mask, {
    angle=0, to_angle=45, frames=20, scale=100, to=80
})
```

- `model_rotate(viewer, target, angle, frames, to_angle)` 支持单一对象或引用列表。省略结束角度时保持初始角度。返回句柄和状态，可用 `release_effect` 提前结束。
- `transform`、`transform_layer` 和 `capture_model` 也接受 `angle` 与 `to_angle`。单位为整数度，范围为 −36000 到 36000。插值保留圈数，例如 0 到 720 是顺时针两圈。平移会一起移动旋转中心。
- 带旋转的消息每包最多 11 个目标，SDK 自动拆包。没有旋转时沿用原消息格式。本接口支持模型画面的平面旋转。它不能改变三维观察角，也不会显示原来背向镜头的面。

## VXL 载具死亡破碎

引擎按致死一击的溢出比例分级。默认低于 25% 时无额外破碎，达到 25% 时按完整 Section 拆分，仅弹飞炮塔组件，达到 75% 时执行混合破碎。阈值与步兵动画见[溢出伤害规则](../../docs/zh-CN/overkill.md)。无须订阅 Lua 事件或安装 UI 模块。该效果与原有死亡动画同时播放，仅作用于本地画面。普通移除不会产生碎片，步兵、建筑、GLB 替换模型和独立飞行器不走这条路径。

1. 车型及其当前炮塔配置首次进入画面后，桌面客户端将预切任务交给后台线程。按车身、炮塔、炮管和各自的 VXL 节段分别处理。每段不超过 1500 个体素时整段保留，否则在该段内做三维 Voronoi 切割，目标约每 1000 个体素一块，每段最多 12 块。
2. 同型车共享切好的体素、调色板索引和法线。死亡时仅复制部件引用，应用最近可见姿态、HVA 和阵营色。混合档每块独立翻滚、抛飞、反弹一次，最后四分之一时间淡出。整个过程持续 36 个逻辑帧。同一逻辑帧的多次绘制复用已生成的像素。
3. 分块缓存按对局清空。死亡时没有近期可见姿态、素材异常、预切未及时完成或超过资源预算时，可能只显示原有死亡效果。缓存最多容纳 200 万个体素，单车型上限 16 万体素和 128 块，同时最多保留 64 组死亡效果，每个绘制帧最多处理 32 万体素。碎片不参与伤害、碰撞、寻路或联机校验。

默认开启。在 `config.toml` 的 `[graphics]` 下设置 `vxl_breakup = false`，重启后停用自动预切和破碎，保留原有死亡动画。
