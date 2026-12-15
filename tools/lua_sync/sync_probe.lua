-- Exercise synchronized queries, events, random draws, temporary modifiers
-- and player-specific rendering in the same match.
local v = vera
local humans, total = {}, 0
function on_start()
    local rc, more
    humans, more, rc = v.humans()
    assert(rc == 0 and #humans == 2)
    table.sort(humans)
    for _, interval in ipairs({3, 5, 7, 11}) do
        local _, status = v.on("Timer", function(e)
            total = (total + e.frame + interval) % 1000000007
        end, {interval=interval})
        assert(status == 0)
    end
    v.log("SyncProbe started")
end

function on_frame(f)
    for _=1,12 do
        local value, rc = v.random(1, 65535)
        assert(rc == 0)
        total = (total * 31 + value) % 1000000007
    end
    if f % 20 == 1 then
        for _, owner in ipairs(humans) do
            local found, _, rc = v.find{owner=owner, limit=16, where={{"Health",">",0}}}
            assert(rc == 0 and #found > 0)
            table.sort(found)
            local unit = found[total % #found + 1]
            local _, status = v.modify(unit, "SpeedMultiplier", "multiply", 49152 + total % 16384, 12)
            assert(status == 0)
            local _, visual = v.model_rotate(owner,unit,total % 90 - 45,12,0)
            assert(visual == 0)
        end
    end
    if f % 100 == 1 then v.log("SyncProbe frame "..f.." value "..total) end
end
