# Lua 读取目标当前模型帧并变形

`vera.model_frame(target)` 返回一组实时绘制引用。传单个对象 ID 可以处理一个目标，传数组可以批量处理最多 256 个目标。它会复制列表，之后可以复用原列表。画面由客户端在绘制当帧从对象自己的图集中取样，包括当时的朝向、动画帧、阵营色和部件位置。引用跟随目标变化，不能用它冻结旧帧或向模拟脚本读取屏幕 RGBA。这样各玩家不同的画面不会改变联机模拟。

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

全部参数使用整数。水平拉伸可设 `{frames=60, x=180, y=80}`，单纯缩小可设 `{frames=20, scale=100, to=10}`，持续扭曲可设 `{frames=120, wave=8, period=40, speed=18}`。同一目标的新请求替换上一条请求。示例客户端同时维护 256 个对象。满额时跳过新目标，仍会更新已有目标。通知每包最多 22 个目标，批次中途失败时已提交的包仍有效。

## 接入

1. 使用含此接口的 Oreo 引擎。普通模组用 `rules.lua`，并把 [ui.wasm](ui.wasm) 放到同一模组的根目录。已有 `rules.wasm` 时先确认模组实际选用的入口。旧版预编译 Lua 模块不会自动获得新函数。
2. 已有 `ui.wasm` 的模组应把 [model_frame_ui.c](model_frame_ui.c) 的处理逻辑合入自己的 `client_on_start`、`client_on_events` 和 `client_on_render`。保留原有事件处理，避免覆盖模块或占用其交付缓冲区。这里的配套模块处理模组发出的通知。
3. 使用自定义 Lua 解释器时，在规则桥注册 [model_frame.h](model_frame.h) 的两个函数，并在 `vera.notify` 中声明 `OreoFrame`。可参考 [rules.c](rules.c) 和 [build.py](build.py)。用 `python build_frame_ui.py <clang> <wasm-ld> ui.wasm` 重编客户端模块。在此目录运行 `node model_frame_test.cjs` 可验证两个 Wasm 模块之间的完整消息格式。

## 客户端接口

在 `Decoration` 上指定 `Anchor` 为对象引用并设置 `AnchorFrame=1`。用 `FrameScaleX`、`FrameScaleY`、`FrameWave`、`FramePeriod`、`FramePhase` 设置实时值，支持 `client_get` 与 `client_set`。时间插值由配套 UI 模块处理。移除节点即可恢复。与着色和隐藏相同，地图来源只有 `MapUI=full` 才能修改物体外观。

变形作用于已通过可见性和绘制判定的单位本体、建筑主体和建筑附属动画。传入建筑引用后，主体、内嵌部件和已挂接的建筑动画层使用同一建筑锚点，图层尺寸和相对偏移同步变化，保留原有绘制顺序。所有图层共用这组参数，不能按槽位单独指定比例。血条、选择框和独立特效保持原状。不会改变碰撞、移动、选取和受击判定。开启波纹时每个绘制部件最多拆成 64 条，超大图像会出现分段。大量目标建议先用纯缩放。建筑的原有深度遮罩有固定尺寸，大幅放大时仍可能出现边缘裁切。
