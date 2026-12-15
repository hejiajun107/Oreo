---
layout: default
title: Kratos WASM 效果器
lang: zh-CN
---

# Kratos WASM 效果器

Oreo 在一个内置的 `kratos.wasm` 中实现了 [KratosPP 注册表](https://github.com/ra2diy/KratosPP/blob/38e072636b3bc58cd8755f758606a127e54b873e/src/Ext/EffectType/AttachEffectData.h) 的 44 类效果器。前 26 类用于附加效果（AE），后 18 类也可以直接写在引擎登记过的单位或抛射体类型上。一个 AE 可以组合多种效果器。下表列出本次接入的行为和主要标签，旧 MOD 应按实际用到的字段逐项核对。

## 先试一个看得见的效果

需要包含本次宿主接口的 Oreo。新建对局时，默认不开启这组效果。把下方键合并到 MOD 的 `rulesmd.ini`。已有 `[General]` 和 `[HTNK]` 时请在原段内追加，已有 `AttachEffectTypes` 时用逗号把新名字加到列表末尾。

```ini
[General]
KratosWasm=yes

[HTNK]
AttachEffectTypes=OreoKDemo

[OreoKDemo]
Duration=150
AttachOnceInTechnoType=yes
Paintball.Color=36,194,255
Paintball.BrightMultiplier=1.25
Springy.ScaleX=1.35
Springy.ScaleY=1.35
Springy.ScaleZ=1.35
Springy.TransitionFrames=10
Info.Health.Mode=TEXT
Info.Rate=5
Mark.Names=OreoDemoActive
```

新生成的犀牛坦克会用 10 个逻辑帧放大到 135%，变为亮青色并在己方视角显示血量。150 帧后效果结束，`AttachOnceInTechnoType=yes` 防止它立即自动重挂。移除 `KratosWasm` 或设为 `no`，再开一局即可关闭整组扩展。游戏主程序会启用常规 Kratos 功能，单独关闭这组 AE 不会关闭原有的卧倒射击点等功能。使用自动判断 Kratos 的嵌入宿主时，仍要满足总开关。

有完整原版 `rulesmd.ini` 时也可以在仓库根目录运行下列命令。把两个路径换成自己的文件和**尚不存在**的 MOD 目录。脚本保留原文件的字节编码和注释，遇到已有冲突键、重复段或已有输出目录会报错。

```powershell
python -B wasm-ext/kratos/demo.py "D:/Rules/rulesmd.ini" "D:/Oreo/Game/Mods/KratosDemo"
```

在 MOD 选择器中选 `KratosDemo`，或在游戏目录运行 `.\Oreo.exe --mod KratosDemo`。正常解析时日志会列出 `Kratos WASM` 后的定义数和效果器数。示例本身有 1 个定义、4 个效果器。`fixtures/catalog.ini` 是覆盖 44 类的解析测试，里面同时存在冻结、自毁等冲突效果，不宜作为试玩规则。

## 怎样挂载

| 配置位置 | 触发行为 |
| --- | --- |
| 单位、建筑、抛射体类型 | `AttachEffectTypes=A,B` 绑定定义，可用 `AttachEffectChances=100%,25%` 按位置设置机会。要让普通 AE 附着到抛射体，在 AE 段加 `AffectBullet=yes`。 |
| 弹头段 | 受击结算时 `AttachEffectTypes` 给接收者，`AttachToSource=yes` 改给来源。`GetEffectTypes` 给来源。`Teleporter=yes` 在引爆时记录落点，供发射者身上的传送效果使用，命中空地同样有效。 |
| 武器段或发射者类型 | 实际开火后用 `Feedback0.AttachEffects`、`Feedback0.AttachChances` 或 `AttachFire.AttachEffects`、`AttachFire.AttachChances`。 |
| 部署和收起前的类型 | `DeployToAttachEffects`、`UndeployToAttachEffects` 将效果交给转换后的新对象。 |
| 其它 AE | `Next`、广播、复制、追踪、计数和伤害反应可以继续引用定义。无需建立同名的 Phobos 注册表。 |

AE 是普通 INI 段，名字应当唯一。只解析绑定能到达的定义，忽略无效引用并对空定义记日志。直接写在类型上的状态不读取该类型自身的 `Duration` 等通用 AE 参数。需要持续时间、组别或叠层时请单独定义 AE。

- 时间以逻辑帧为单位。`Duration=-1` 持续存在，`Duration=0` 忽略该定义。`InitialDelay`、`InitialRandomDelay` 控制首次启动，`Delay`、`RandomDelay` 控制结束后再次挂载的间隔。`HoldDuration=yes` 保持效果。
- 叠层用 `Cumulative=yes`、`ATTACKER` 或 `HOUSE`，配合 `MaxStack`、`ResetDurationOnReapply`。组内替换用 `Group` 和 `OverrideSameGroup`，冲突列表用 `AttachWithOutTypes`。
- 常用条件有 `Powered`、`StartAfterBuildup`、`ActiveWhenHealthPercent`、`DeactiveWhenHealthPercent`、`ReceiverNeedMoney`、`AttachNeedMoney`、`PenetratesIronCurtain`。`ReceiverOwn` 将来源按接收者处理。
- 可用 `AffectTypes`、`NotAffectTypes`、`OnlyAffectMarks`、`NotAffectMarks`、`AffectUnit`、`AffectInfantry`、`AffectBuilding`、`AffectAircraft`、`AffectInAir` 以及 `AffectsOwner/Allies/Enemies/Civilian` 过滤。范围写格数，坐标偏移用 lepton，每格 256。
- `DiscardOnEntry`、`DiscardOnSelling`、`DiscardOnTransform` 与 `Inheritable` 控制移除。每个定义内按效果器的 `Priority` 从大到小执行，同优先级使用注册顺序。多个定义按挂载顺序执行。持续属性在每帧重新合成，离开后恢复。刷新持续时间时，原有的周期、变形状态和已选中的替换项保持不变。

## 26 类附加效果

| # | 注册名 | 用法与生效点 |
| --- | --- | --- |
| 1 | Animation | `Anim.Active.Type`、`Anim.Idle.Type`、`Anim.Hit.Type`、`Anim.Done.Type` 分别对应启动、附着循环、受击和结束。兼容 `ActiveAnim`、`Animation`、`HitAnim`、`DoneAnim`。 |
| 2 | AttackBeacon | `AttackBeacon.Types`、`RangeMin`、`RangeMax`、`Count`、`Rate`、`Force` 控制哪些单位转向攻击信标。 |
| 3 | AutoWeapon | `AutoWeapon.Types` 或 `WeaponIndex` 选择发射内容，`FireToTarget`、`FireOnce`、`ROF` 控制目标和频率。 |
| 4 | Broadcast | `Broadcast.Types` 向范围内的对象挂载 AE，`GetTypes` 给自身。支持 `AttachChances`、`MaxAttachTechno`、`MaxAttachBullet`。 |
| 5 | CrateBuff | 主前缀 `Status.`，也接受 `CrateBuff.`。支持火力、装甲、速度、射速、射程倍率，`RangeCell`、`Cloakable`、`ForceDecloak`、`CrushLevel` 和 `CrushableLevel`。 |
| 6 | Counter | `Counter.Mark` 确定计数器，`Num`、`Action`、`Min`、`Max` 修改数值。`Reaction=SHIELD` 消耗余额吸收伤害，`HITPOINT` 只扣计数。支持 `Reaction.Limit`、`Reaction.Protect` 和 `Reaction.Percent`。 |
| 7 | CountTrigger | `CountTrigger.Watch` 观察计数，`Range` 命中后执行 `Action`、`Num` 并触发 `AttachEffects` 或 `RemoveEffects`。 |
| 8 | Ammo | `Ammo.Action`、`Ammo.Num` 调整弹药，受实际弹仓容量约束。 |
| 9 | AmmoTrigger | `AmmoTrigger.Range` 监测余弹，执行数值调整和效果链。 |
| 10 | DamageSelf | `DamageSelf.Damage`、`ROF`、`Warhead` 周期扣血，负数治疗。支持 `Peaceful`、`IgnoreArmor`、`Decloak`、`FirepowerMultiplier`。 |
| 11 | ExtraFire | `ExtraFire.Primary` 和 `Secondary` 在对应槽实际开火后追加发射，兼容 `Weapon0`、`Weapon1`。 |
| 12 | FireSuper | `FireSuperWeapon.Types` 选择超武，`Weapon`、`ToTarget`、`InitDelay`、`Delay`、`LaunchCount` 控制触发。`RealLaunch=yes` 要求真实可用，默认临时施放。也接受 `FireSuper.`。 |
| 13 | Host | `Host.Types`、`Nums`、`Chances`、`Delay`、`RandomDelay` 持续生成单位。建议显式写 `TriggeredTimes` 或间隔。 |
| 14 | Immune | `Immune.AntiWarheads`、`AcceptWarheads` 过滤弹头。也接入 `Psionics`、`PsionicWeapons`、`Radiation`、`Poison`、`EMP`、`Parasite`、`Temporal`、`IsLocomotor` 对应判定。 |
| 15 | Info | `Info.Health.Mode=TEXT` 等在己方对象上显示一个数值。按 Health、Ammo、Counter、Stack、Duration、Money 顺序取第一个启用项。`Rate` 控制刷新间隔。 |
| 16 | Mark | `Mark.Names` 添加供其它条件查询的标记，到期自动撤销。 |
| 17 | Revenge | `Revenge.DamageSelfPercent`、`DamageEnemyPercent`、`DamageSourcePercent` 分摊或返还伤害。可追加 `Types` 或 `WeaponIndex`。 |
| 18 | Stack | `Stack.Watch`、`Level`、`Condition` 按叠层比较。多目标条件支持 `ActionMode=AND` 或 `OR`。 |
| 19 | Stand | `Stand.Type` 创建引擎对象，按 `Offset` 跟随。支持 `SameTarget`、`SameAmmo`、`LockDirection`，结束回收。 |
| 20 | Vector | `Vector.MoveTo`、`GrowRate`、`LinearSpeed`、`Acceleration`、`ReachTarget` 控制直线位移，`Freeze` 控制停顿。 |
| 21 | TurretSpin | `TurretSpin.Speed` 和 `SweepPeriod` 改变炮塔朝向。 |
| 22 | BodySpin | `BodySpin.Speed` 和 `SweepPeriod` 改变车体朝向。 |
| 23 | Vampire | `Vampire.Percent` 按目标实际损失的生命回复，最高为自身最大生命。 |
| 24 | Copy | `Copy.From`、`AttachTo`、`Watch` 选取来源和目标。默认 `From=TARGET` 读取携带该效果的对象，`AttachTo=SOURCE` 交给效果来源。`Cut=yes` 在成功转移后移除原效果。没有符合条件的效果时保留次数。 |
| 25 | Trace | `Trace.From`、`Watch` 持续观察，`AttachTo` 和 `AttachEffects` 控制后续挂载。`RemoveEffectsTarget` 作用于携带该效果的对象。 |
| 26 | DamageControl | `DamageControl.Mode` 支持 EVASION、REDUCE、FORTITUDE、PREVENT。`Value` 指定闪避概率、固定减伤或阈值。 |

表中同一行省略前缀的标签都沿用该行的前缀。例如第 10 行的 `ROF` 要写成 `DamageSelf.ROF`。计数和弹药四类也可使用 `Counter0.`、`CountTrigger1.` 等带 0 至 127 编号的前缀。

## 18 类状态效果

以下状态也能放进 AE 段。生效需要对应的对象能力，例如替换发射槽需要宿主有可用的武器槽。

| # | 注册名 | 用法与生效点 |
| --- | --- | --- |
| 27 | AntiBullet | `AntiMissile.Enable=yes`、`Range`、`ScanAll`、`Rate` 让单位对范围内的抛射体执行拦截。也接受 `AntiBullet.`。 |
| 28 | BlackHole | `BlackHole.Range`、`CaptureSpeed` 吸引目标，支持 `Damage`、`Damage.Delay`、`Damage.Warhead`、`ClearTarget`。 |
| 29 | DamageReaction | `DamageReaction.Mode` 支持闪避、比例减伤、封顶、免死。显式设置 `Chance`，用 `ReducePercent`、`FortitudeMax`、`TriggeredTimes`、`TriggeredAttachEffects` 设置结果。两类伤害反应的 `PREVENT` 都在护甲、距离和脚本结算之后判断是否致命。 |
| 30 | Deselect | `Select.Disable=yes` 取消选择并阻止再选择，`Select.Disappear=yes` 同时跳过鼠标命中。 |
| 31 | DestroyAnim | `DestroyAnim.Types` 在死亡位置播放动画，支持 `Random=yes`。 |
| 32 | DestroySelf | `DestroySelf.Delay` 或 `DestroySelf` 指定倒计时。`yes` 或 `0` 立即触发，`no`、负数、空值或无效值关闭。`DestroySelf.Peaceful=yes` 静默移除。 |
| 33 | DisableWeapon | `Weapon.Disable=yes` 禁用发射，`Weapon.DisableWithTarget=yes` 限于已有目标时。 |
| 34 | ECM | `ECM.Chance`、`Rate`、`TriggeredTimes` 控制干扰，`Feedback` 让抛射体折返，`LockDuration` 限制连续改向。空扫描只进入下次扫描间隔。成功改向才消耗次数。 |
| 35 | Freeze | `Freeze.Enable=yes` 暂停单位自主移动、炮塔转动、索敌及开火。 |
| 36 | GiftBox | `GiftBox.Types`、`Nums` 决定内容，`RandomType` 和 `RandomWeights` 支持加权抽取。可设置 `OpenWhenDestroyed`、`OpenWhenHealthPercent`、`RandomDelay`、`RandomRange`、`RandomToEmptyCell`、`Remove` 及 `AttachEffects`。 |
| 37 | NoMoneyNoTalk | `NoMoneyNoTalk=2500` 或 `NoMoneyNoTalk.Money=2500` 设置开火资金条件。在实际开火时复核资金，武器自身的非零门槛优先。`DontNeedMoney=yes` 跳过资金检查。 |
| 38 | OverrideWeapon | `OverrideWeapon.Types`、`Index`、`Weights`、`Chance` 指定替换候选。一次挂载稳定选用一个候选。 |
| 39 | Paintball | `Paintball.Color=R,G,B`、`IsHouseColor`、`BrightMultiplier` 控制染色和亮度。所属色默认取 AE 来源阵营，设置 `ReceiverOwn=yes` 后取接收者。 |
| 40 | Pump | `Pump.Range`、`Gravity`、`PowerBySelf` 驱动地面载具或步兵抛起和回落。 |
| 41 | Scatter | `Scatter.Enable=yes` 触发疏散，`MoveToFLH` 指定偏移，未指定时确定性选择方向。 |
| 42 | Springy | `Springy.ScaleX`、`ScaleY`、`ScaleZ`、`TransitionFrames` 控制大小。`Mode=WAVE` 配合 `Rate`、`WidthMin/Max` 和 `HeightMin/Max` 做周期伸缩。 |
| 43 | Teleport | `Teleport.Mode=MOVE/WARHEAD/BOTH` 选择触发方式，`MoveTo`、`Offset`、`RangeMin`、`RangeMax`、`Distance` 和 `ClearTarget` 控制目的地。`WARHEAD` 只消费发射者自己的弹头落点，`BOTH` 有落点时优先使用。 |
| 44 | Transform | `Transform.Type` 调用单位类型转换。多层变形按实际生效顺序还原。底层先结束时，最上层仍然有效，全部结束后回到初始类型。若中途发生外部类型替换，不强制覆盖新类型。 |

## 兼容边界

- 按上表对接 44 类的主要行为。仅有旧版扩展 DLL 或未列出的私有标签无法自动迁移。`[AttachEffectTypes]` 下的 Phobos 注册项和 Kratos 的 `AttachEffectTypes=` 属于两套独立机制。`Bounce` 等独立的抛射体扩展不在这份 44 类注册表内。
- `Stand` 与礼盒创建真实游戏对象，受地形、占位和阵营规则影响。`RandomToEmptyCell=yes` 在 `RandomRange` 方形范围内查找可走空格，找不到时退回原位置。若原生占位检查拒绝生成，礼盒和刷兵会尝试一次邻近空格。没有逐项复现原扩展的乘客继承、精英分支和所有父子联动。
- `Springy` 在现有模型画面上合并横向两轴并保留独立纵向比例，不更改碰撞体。未实现原扩展的剪切变形。`Info` 显示单项数字，不复制原扩展的整套 HUD。`Select.Disappear` 只影响选择和鼠标命中。
- 抛射体挂载支持 `Paintball` 的 SHP 和体素本体着色、定时移除、`GiftBox.Remove` 和 `GiftBox.OpenWhenDestroyed`。抛射体主动移除时取消其原生伤害，保留移除事件。需要单位特有状态、乘员或可选中对象的效果仅在相应对象上生效。
- `Vector` 支持直线和高度调整，未实现完整的圆周和曲线轨迹。`AntiBullet` 通过引擎直接移除拦截到的抛射体，不模拟所有乘员发射策略。`ECM` 使用现有目标和速度更新路径，部分特殊弹道仍以引擎能力为准。
- 区域查询采用水平距离，按距离和对象 ID 排序。地图外、无效类型、无效槽位和已删除对象上的动作可能被拒绝。用 `TriggeredTimes`、`Rate` 和 `Duration` 约束高频及递归组合。
- 每局最多载入 4,096 个定义，每对象最多 64 个挂载，每定义最多 64 个效果器。每阶段执行至多 4,096 个动作，普通队列上限 16,384，已取得资源的清理优先执行。生成链深度最多 8，每阶段至多生成 128 个对象，同时追踪至多 4,096 个生成对象。

## 联机与开发

`kratos.wasm` 随引擎构建嵌入，参与联机版本识别。它使用独立的受限决策接口，不占用 MOD 和地图的脚本槽。已有 `rules.lua`、`rules.wasm` 或 `ui.wasm` 请保留原名。不要把这个文件改名成 `rules.wasm`，也不要只拷贝到旧版客户端。联机双方应使用同一引擎构建和相同的规则、地图与脚本。

WASM 只接收整数数据包并返回动作或属性，倍率以 10,000 表示 100%。引擎持有对象引用、计时器、叠层、来源、延迟动作与随机序号，负责存档、同步校验、原生规则判定和画面提交。相同的常驻属性输入可以复用一次 WASM 的结果。没有来自系统时钟、文件或网络的 WASM 导入。

[效果器源码与构建说明](https://github.com/ppap11404/Oreo/tree/main/wasm-ext/kratos) · [Oreo 中的其它 Kratos 功能](kratos.md)
