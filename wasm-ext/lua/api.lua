-- Shared by ordinary rules.lua files. All retained state lives in the saved Lua VM.
local v = vera
local query, has, subscribe, unsubscribe = v._query, v._has, v._on, v._off
v._query, v._has, v._on, v._off = nil, nil, nil, nil
local events = {
    TakeDamage=1000, AttackedBy=1002, FatalDamage=1003, Killed=1004, Fire=1005,
    TargetChanged=1008, Detonated=1010, Birth=1011, TransportEntered=1012,
    TransportExited=1013, PassengerAdded=1014, PassengerRemoved=1015,
    Commanded=1016, Crushed=1017, HouseTransferred=1019, ModifierStart=1020,
    ModifierExpire=1021, ModifierStacks=1022, Timer=1023, SuperWeaponLaunched=1024,
    OrderRefused=1043, Deployed=1051, Promoted=1052, ExperienceGained=1053,
    Cloaked=1054, Decloaked=1055
}
local global = {Timer=true, SuperWeaponLaunched=true, OrderRefused=true}
local scopes = {objects=0, houses=1, cells=2, types=3, modifiers=7, supers=8}
function v.supports(kind, name)
    if name == nil then return type(v[kind]) == "function" end
    if kind == "Event" then return events[name] ~= nil and has(0,events[name]) end
    if kind == "Scope" then return scopes[name] ~= nil and has(4,scopes[name]) end
    local id = v.try_lookup(kind, name)
    if not id then return false end
    if kind == "ActionKind" then return has(1,id) end
    if kind == "Property" then return has(2,id) end
    return true
end

function v.type_ref(name)
    local id, rc = v.try_lookup("TechnoType",name)
    if not id then return nil,rc end
    return (1<<48) | id,0
end
local tag = 2<<48
function v.cell(x,y)
    if x<0 or y<0 or x>65535 or y>65535 then return nil,3 end
    return tag | (x<<16) | y,0
end
function v.cell_xy(c)
    if c>>32 ~= tag>>32 then return nil,nil end
    return (c>>16)&65535,c&65535
end
function v.offset_cell(c,dx,dy)
    local x,y = v.cell_xy(c)
    if not x then return nil,3 end
    return v.cell(x+dx,y+dy)
end
function v.distance(a,b)
    local ax,ay = v.cell_xy(a)
    local bx,by = v.cell_xy(b)
    if not ax or not bx then return nil,3 end
    local dx,dy = (ax-bx)*256,(ay-by)*256
    local s = dx*dx + dy*dy
    local lo,hi = 0,1<<25
    while hi-lo>1 do
        local mid = (lo+hi)//2
        if mid*mid<=s then lo=mid else hi=mid end
    end
    return lo,0
end
function v.lerp(a,b,t,d)
    assert(d>0 and d<=0x7fffffff and a>=-0x80000000 and a<=0x7fffffff and b>=-0x80000000 and b<=0x7fffffff)
    if t<=0 then return a end
    if t>=d then return b end
    return a+(b-a)*t//d
end

function v.find(o)
    o = o or {}
    local s = scopes[o.scope or "objects"]
    if not s then return {},0,4 end
    local ref = o.type or 0
    if type(ref)=="string" then
        local id,rc = v.try_lookup(s==8 and "SuperWeapon" or "TechnoType",ref)
        if not id then return {},0,rc end
        ref = (1<<48) | ((s==8 and 7 or 0)<<32) | id
    elseif s==3 and ref==0 then
        ref = (1<<48) | 0xffffffff
    end
    if ref~=0 then
        local kind=(ref>>32)&0xffff
        if ref>>48~=1 or (s==8 and kind~=7) or
            ((s==0 or s==2) and kind~=0) or (s~=3 and (ref&0xffffffff)==0xffffffff) then
            return {},0,3
        end
    end
    if o.owner and o.owner~=0 and o.owner>>47~=1 then return {},0,3 end
    local a = o.width and 2 or (o.radius and 1 or 0)
    if (a~=0 and (not o.cell or not v.cell_xy(o.cell))) or
       ((o.width~=nil)~=(o.height~=nil)) or (o.width and o.radius) or (a==0 and o.cell) then return {},0,3 end
    return query(s,a,o.cell or 0,o.width or o.radius or 0,o.height or 0,ref,
        o.owner or 0,o.viewpoint or 0,o.after or 0,o.limit or 96,o.where or {})
end
function v.humans()
    return v.find{scope="houses", where={{"IsHuman","==",1}},limit=256}
end
function v.apply_many(refs,action,options)
    assert(#refs<=256)
    local ok,rows = 0,{}
    for i=1,#refs do
        local value,rc = v.action(action,refs[i],options)
        if rc==0 then ok=ok+1 end
        rows[i]={ref=refs[i],value=value,status=rc}
    end
    return ok,rows
end

function v.waypoint(n)
    if n<0 or n>0x7fffffff then return nil,3 end
    return (3<<48)|n,0
end
function v.terrain(cell,speed)
    local prop="Passable."..(speed or "Foot")
    if not v.try_lookup("Property",prop) then return nil,4 end
    local rows,rc=v.get_many({cell},{"Height","LandType","Overlay","Ore",prop,"Obstructed"})
    if rc~=0 then return nil,rc end
    local r=rows[1]
    return {height=r[1],land=r[2],overlay=r[3],ore=r[4],passable=r[5]~=0,obstructed=r[6]~=0},0
end
function v.overlay(cell)
    local ref,rc=v.get(cell,"Overlay")
    if not ref or ref==0 then return nil,rc end
    return ref & 0xffffffff,0
end
function v.walls(cell,token,radius,scale)
    if not v.supports("ActionKind","VioletWalls") then return nil,4 end
    if radius<0 or radius>1869 or scale<0 or scale>100 then return nil,3 end
    return v.action("VioletWalls",cell,{value=token,arg=radius,arg2=scale})
end
local function effect(kind,name,action,target,frames,owner)
    local id,rc=v.try_lookup(kind,name)
    if not id then return nil,rc end
    if not v.supports("ActionKind",action) then return nil,4 end
    return v.action(action,target,{id=id,value2=frames,house=owner})
end
function v.spawn_anim(cell,name,owner)
    return effect("Anim",name,"SpawnAnim",cell,0,owner)
end
function v.attach_anim(obj,name,frames)
    return effect("Anim",name,"AttachAnim",obj,frames or 0)
end
function v.detach_anim(obj,name)
    return effect("Anim",name,"DetachAnim",obj,0)
end
function v.particles(point,name)
    return effect("ParticleSystem",name,"CreateParticleSystem",point,0)
end
function v.voxel_anim(point,name)
    return effect("VoxelAnim",name,"PlayVoxelAnimAt",point,0)
end
function v.light(point,size)
    local names={small="LightFlashSmall",medium="LightFlashMedium",large="LightFlashLarge"}
    local action=names[size or "small"]
    if not action then return nil,3 end
    return v.action(action,point)
end
function v.reduce_ore(point)
    return v.action("ReduceOre",point)
end

-- Tokens live in the simulation VM. Expiry and rendering stay local.
local nextEffect=0
local function transform(viewer,target,o,hide,capture)
    if nextEffect==0x7fffffff then return nil,3 end
    nextEffect=nextEffect+1
    local image=v.model_frame(target)
    if #image==0 then return nil,3 end
    local rc=v.draw_model_frame(viewer,image,o,nextEffect,hide,capture)
    if rc~=0 then
        v.release_effect(viewer,nextEffect)
        return nil,rc
    end
    return nextEffect,0
end
function v.transform(viewer,target,opt)
    return transform(viewer,target,opt,false)
end
function v.model_rotate(viewer,target,angle,frames,to_angle)
    return v.transform(viewer,target,{angle=angle,frames=frames,to_angle=to_angle})
end
function v.capture_model(viewer,target,options)
    return transform(viewer,target,options,false,true)
end
function v.model_afterimage(viewer,target,frames,alpha)
    return v.capture_model(viewer,target,{frames=frames,alpha=alpha or 65,to_alpha=0})
end
function v.hide(viewer,target,frames)
    return transform(viewer,target,{frames=frames},true)
end
function v.model_offset(viewer,target,x,y,frames)
    return v.transform(viewer,target,{dx=x,dy=y,frames=frames})
end
function v.model_alpha(viewer,target,alpha,frames)
    return v.transform(viewer,target,{alpha=alpha,frames=frames})
end
function v.model_layers(...)
    local mask=0
    for i=1,select("#",...) do
        local n=select(i,...)
        if n=="body" then n=21 end
        assert(n>=0 and n<=21,"expected building slot 0..20 or body")
        mask=mask|(1<<n)
    end
    return mask
end
function v.transform_layer(viewer,target,mask,options)
    local o={layers=mask}
    for k,val in pairs(options) do if k~="layers" then o[k]=val end end
    return v.transform(viewer,target,o)
end

-- Sample a bounded region. Never infer exits from an incomplete page.
local watches,nextWatch = {},0
function v.watch_area(options,fn,interval,frames)
    if not options.cell or options.after or options.limit or options.scope and options.scope~="objects"
        or (not options.radius and not options.width) or type(fn)~="function"
        or (interval or 1)<1 or (frames or 1)<1 or #watches>=16 then return nil,3 end
    local o = {limit=256}
    for k,val in pairs(options) do o[k]=val end
    nextWatch=nextWatch+1
    local now=v.frame()
    watches[#watches+1]={id=-nextWatch,options=o,fn=fn,at=now,interval=interval or 1,
        finish=frames and now+frames,refs={},seen={}}
    return -nextWatch,0
end
local function sample(now)
    local keep={}
    for i=1,#watches do
        local w=watches[i]
        if not w.cancel and w.finish and now>=w.finish then
            w.cancel=true
            w.fn{name="AreaExpired",trigger=w.id,frame=now}
        end
        if not w.cancel and now>=w.at then
            w.at=now+w.interval
            local refs,more,rc=v.find(w.options)
            if rc~=0 or more~=0 then
                w.fn{name="AreaIncomplete",trigger=w.id,status=rc~=0 and rc or 3,frame=now}
            else
                local seen={}
                for _,id in ipairs(refs) do
                    seen[id]=true
                    if not w.cancel and not w.seen[id] then
                        w.fn{name="AreaEnter",subject=id,trigger=w.id,frame=now}
                    end
                end
                for _,id in ipairs(w.refs) do
                    if not w.cancel and not seen[id] then
                        w.fn{name="AreaLeave",subject=id,trigger=w.id,frame=now}
                    end
                end
                w.refs,w.seen=refs,seen
            end
        end
    end
    for _,w in ipairs(watches) do if not w.cancel then keep[#keep+1]=w end end
    watches=keep
end

local listeners = {}
function v.on(name,fn,opt)
    opt = opt or {}
    if not events[name] then return nil,4 end
    local target = opt.target or 0
    if opt.type then
        if opt.target then return nil,3 end
        local ref,rc = v.type_ref(opt.type)
        if not ref then return nil,rc end
        target = ref
    end
    if type(fn)~="function" or (target==0)~=(global[name]==true) or
        (name=="Timer" and (opt.interval or 0)<1) then return nil,3 end
    local h,rc = subscribe(events[name],target,opt.interval or 0)
    if h then listeners[h]={fn=fn,name=name} end
    return h,rc
end
function v.off(h)
    for _,w in ipairs(watches) do
        if w.id==h and not w.cancel then w.cancel=true return 0 end
    end
    if not listeners[h] then return 1 end
    local rc = unsubscribe(h)
    if rc==0 or rc==1 then listeners[h]=nil end
    return rc
end
return function(frame) if #watches>0 then sample(frame) end end, function(e)
    local handler = listeners[e.trigger]
    if handler and events[handler.name]==e.kind then
        e.name=handler.name
        handler.fn(e)
    end
end
