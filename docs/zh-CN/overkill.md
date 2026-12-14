# Oreo 溢出伤害与死亡动画

在 Mod 的 `rulesmd.ini` 现有 `[General]` 小节中添加以下标签。以下为内置默认值。新开局生效。

```ini
[General]
; Whole percentages, measured against maximum strength.
Overkill.VXL.Section=25%
Overkill.VXL.Hybrid=75%
Overkill.Infantry.Enabled=yes
Overkill.Infantry.Medium=25%
Overkill.Infantry.High=75%
Overkill.Infantry.Deaths=1,2,3
```

## 计算方式

致死一击的溢出百分比 = (最终伤害 − 受击前剩余生命) × 100 ÷ 最大生命。最终伤害包含护甲、伤害修正和 TakeDamage 决策，取自实际扣血上限截断之前。内部用 64 位整数计算，百分数向下取整。非致死攻击、治疗、已经死亡的目标和直接移除不会触发新的一轮破碎。

阈值使用非负整数，可带百分号，允许超过 100%。同一组的高阈值必须大于低阈值，顺序无效时该组回退至 25% 和 75%。刚好达到阈值即进入对应档位。例如 300 满血、剩余 100 的载具受到 175 伤害时进入 Section 档，受到 325 伤害时进入混合档。

## VXL 载具

| 溢出比例 | 默认表现 |
| --- | --- |
| 低于 25% | 保留既有死亡动画及原有碎片，不额外生成车体破碎 |
| 25% 至不足 75% | 按完整 VXL Section 拆分。车身留在原处逐渐淡出，炮塔和附属炮管共用一个旋转中心与飞行轨迹 |
| 75% 及以上 | 保留独立部件，将大于 1500 个体素的 Section 按三维 Voronoi 预切结果分裂，每块独立抛飞、翻滚、反弹、淡出 |

炮塔和炮管优先按引擎的独立模型槽位识别。车身文件内的节段名包含 TURRET、BARREL 或以 TUR、BARL 结尾时也归为炮塔组件，不区分大小写。无独立炮塔的模型在中档只有原地残骸，不会把车身当炮塔弹飞。

每个节段只保留一份体素数据。完整节段与 Voronoi 子块共用缓存，载具死亡时采用最近可见姿态。超出本地预算、不可见或没有就绪模型时可能只显示原有死亡效果。仅需关闭本地新增的载具效果时，可将 `config.toml` 的 `[graphics]` 下的 `vxl_breakup` 设为 `false` 并重启。

## 步兵

`Overkill.Infantry.Deaths` 是低、中、高三档的 InfDeath 编号列表，默认依次为 Die1、Die2 和 InfantryExplode。填写三个 0 至 10 的整数，0 表示不选择死亡表动画。特殊编号沿用原版对应逻辑，可能有动画以外的行为。设置 `Overkill.Infantry.Enabled=no` 可关闭分级回退。

引擎仅在弹头没有明确指定死亡动画时使用分级。已有 `InfDeath=`（包括 0）或生效的 Ares `InfDeathAnim=` 继续优先。想让某个已有弹头使用分级，需要移除它原先指定的死亡动画。分级选到 Die1 或 Die2 但单位缺少对应动作帧时，沿用原有清理流程，避免单位恢复到 1 点生命。死亡决策脚本、单位自带 DeathAnims、落水等特殊分支仍走现有流程。

联机各方应使用同一版本的引擎和规则文件，尤其是步兵动画配置。
